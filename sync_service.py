"""
Service de synchronisation, de cache intelligent et de conversion Notein -> PDF.

Responsabilités :
  - Maintenir un cache d'index local (`cache/drive_index.json`) indexé par
    `(drive_id, modified_time)` afin de ne lire par HTTP Range que les fichiers
    nouveaux ou modifiés sur Google Drive.
  - Reconstruire l'arborescence complète Dossiers -> Sous-dossiers -> Notes
    (avec couleurs réelles `coverColor`, filtrage corbeille, gestion des orphelins
    et protection anti-cycles).
  - Gérer le cache des PDF générés (`cache/pdf_cache.json`) à plat dans `output/`
    pour un accès instantané lorsqu'une note n'a pas changé sur la tablette.
"""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass
from datetime import datetime, timezone
import json
import logging
import os
from pathlib import Path
import tempfile
import threading
import time
from typing import Any, Dict, List, Optional, Set, Tuple

from drive_client import (
    BaseNoteinDriveClient,
    DriveRemoteFile,
    parse_drive_properties,
)
from extract_pdf import NoteinParser, PdfBuilder, sanitize_filename


LOGGER = logging.getLogger("notein_sync")
INDEX_SCHEMA_VERSION = 2


def _normalize_parent_id(raw: Any) -> Optional[str]:
    if raw in (None, "", "null"):
        return None
    val = str(raw).strip()
    return None if val in ("", "null") else val


def _item_freshness_key(item: Dict[str, Any]) -> Tuple[int, str, int]:
    """Clé de tri pour départager d'éventuels doublons de synchronisation d'un même UUID."""
    meta = item.get("meta") or {}
    try:
        lmt = int(meta.get("lastModificationTime") or 0)
    except (TypeError, ValueError):
        lmt = 0
    mod = str(item.get("modified_time") or "")
    try:
        ver = int(item.get("version") or 0)
    except (TypeError, ValueError):
        ver = 0
    return (lmt, mod, ver)


@dataclass(frozen=True)
class ConversionResult:
    """Résultat d'une demande de conversion ou de récupération depuis le cache."""

    drive_id: str
    pdf_path: Path
    filename: str
    from_cache: bool
    mode_description: str
    duration_ms: int


def _atomic_write_json(path: Path, payload: Dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(json.dumps(payload, ensure_ascii=False, indent=2), encoding="utf-8")
    os.replace(tmp, path)


def _read_json_or_default(path: Path, default: Dict[str, Any]) -> Dict[str, Any]:
    if not path.is_file():
        return default
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
        return data if isinstance(data, dict) else default
    except Exception as exc:
        LOGGER.warning("Cache JSON illisible (%s), réinitialisation : %s", path.name, exc)
        return default


def _argb_int_to_hex(color_int: Any, default: str = "#64748b") -> str:
    """Convertit un entier Android ARGB 32 bits signé en chaîne hexadécimale #RRGGBB."""
    try:
        val = int(color_int)
    except (TypeError, ValueError):
        return default
    return f"#{(val & 0xFFFFFF):06x}"


class NoteinSyncService:
    """Orchestre la synchronisation Drive, l'arbre de dossiers et la conversion PDF."""

    def __init__(
        self,
        drive_client: BaseNoteinDriveClient,
        base_dir: Path,
        output_dir: Optional[Path] = None,
        cache_dir: Optional[Path] = None,
        max_workers: int = 8,
    ) -> None:
        self.drive = drive_client
        self.base_dir = base_dir
        self.output_dir = output_dir or (base_dir / "output")
        self.cache_dir = cache_dir or (base_dir / "cache")
        self.max_workers = max_workers

        prefix = "mock_" if drive_client.is_mock else ""
        self.index_path = self.cache_dir / f"{prefix}drive_index.json"
        self.pdf_cache_path = self.cache_dir / f"{prefix}pdf_cache.json"

        self._sync_lock = threading.Lock()
        self._cache_lock = threading.Lock()
        self._note_locks_guard = threading.Lock()
        self._note_locks: Dict[str, threading.Lock] = {}

        self._has_synced_once = False
        self._last_sync_bytes = 0
        self._index: Dict[str, Any] = _read_json_or_default(
            self.index_path,
            {"folder_id": None, "synced_at": None, "items": {}},
        )
        self._pdf_cache: Dict[str, Dict[str, Any]] = _read_json_or_default(
            self.pdf_cache_path, {}
        )

    def _get_note_lock(self, drive_id: str) -> threading.Lock:
        with self._note_locks_guard:
            lock = self._note_locks.get(drive_id)
            if lock is None:
                lock = threading.Lock()
                self._note_locks[drive_id] = lock
            return lock

    def reset_session_state(self) -> None:
        """Appelé lors d'une déconnexion ou d'un changement de compte Google."""
        with self._sync_lock:
            self._has_synced_once = False
            self._last_sync_bytes = 0
            self._index = {"folder_id": None, "synced_at": None, "items": {}}

    # -------------------------------------------------------------------------
    # Synchronisation Drive -> Cache d'index (0 téléchargement complet de .dbfile)
    # -------------------------------------------------------------------------

    def sync_and_get_tree(self, force_refresh: bool = False) -> Dict[str, Any]:
        """
        Synchronise la liste des fichiers avec Drive (si nécessaire ou demandé)
        et retourne l'arborescence structurée prête pour l'interface Web.
        """
        with self._sync_lock:
            if force_refresh or not self._has_synced_once:
                self._perform_incremental_sync()
                self._has_synced_once = True
            return self._build_tree_payload()

    def _perform_incremental_sync(self) -> None:
        t0 = time.perf_counter()
        folder_id = self._index.get("folder_id")
        if not folder_id:
            folder_id = self.drive.find_sync_folder_id()
        else:
            # Vérifie que le dossier existe toujours (au cas où il aurait changé)
            try:
                remote_files = self.drive.list_sync_files(folder_id)
            except Exception:
                folder_id = self.drive.find_sync_folder_id()
                remote_files = self.drive.list_sync_files(folder_id)
            else:
                self._reconcile_remote_files(folder_id, remote_files, t0)
                return

        remote_files = self.drive.list_sync_files(folder_id)
        self._reconcile_remote_files(folder_id, remote_files, t0)

    @staticmethod
    def _merge_drive_properties(
        rf: DriveRemoteFile,
        base_kind: str,
        base_meta: Dict[str, Any],
        entry_name: Optional[str],
    ) -> Dict[str, Any]:
        """
        Fusionne les métadonnées du ZIP avec les `properties` live Google Drive.
        Les `properties` Google Drive font toujours autorité (déplacements de dossiers,
        renommages, mise à la corbeille effectués sans ré-upload du ZIP).
        """
        prop_kind, prop_meta = parse_drive_properties(rf)
        final_kind = prop_kind or base_kind
        merged_meta = dict(base_meta)
        merged_meta.update(prop_meta)
        if "parentId" in merged_meta:
            merged_meta["parentId"] = _normalize_parent_id(merged_meta["parentId"])
        return {
            "drive_id": rf.drive_id,
            "drive_name": rf.name,
            "mime_type": rf.mime_type,
            "size": rf.size,
            "modified_time": rf.modified_time,
            "version": rf.version,
            "kind": final_kind,
            "entry_name": entry_name,
            "meta": merged_meta,
        }

    def _reconcile_remote_files(
        self, folder_id: str, remote_files: List[DriveRemoteFile], t0: float
    ) -> None:
        old_items: Dict[str, Dict[str, Any]] = self._index.get("items") or {}
        new_items: Dict[str, Dict[str, Any]] = {}
        to_inspect: List[DriveRemoteFile] = []

        for rf in remote_files:
            cached = old_items.get(rf.drive_id)
            if (
                cached is not None
                and cached.get("modified_time") == rf.modified_time
                and cached.get("size") == rf.size
                and cached.get("kind") in ("note", "folder")
            ):
                # Contenu ZIP inchangé : on conserve coverColor/totalPagesCount/pdfInfo
                # et on réapplique systématiquement les `properties` live de Google Drive (0 octet).
                new_items[rf.drive_id] = self._merge_drive_properties(
                    rf=rf,
                    base_kind=str(cached.get("kind") or "unknown"),
                    base_meta=dict(cached.get("meta") or {}),
                    entry_name=cached.get("entry_name"),
                )
            else:
                to_inspect.append(rf)

        total_bytes = 0
        if to_inspect:
            LOGGER.info(
                "Sync Drive : %d fichier(s) total, %d en cache, %d à inspecter par Range...",
                len(remote_files),
                len(new_items),
                len(to_inspect),
            )
            workers = min(self.max_workers, max(1, len(to_inspect)))
            with ThreadPoolExecutor(max_workers=workers) as pool:
                future_map = {
                    pool.submit(self.drive.inspect_remote_archive, rf): rf
                    for rf in to_inspect
                }
                for fut in as_completed(future_map):
                    rf = future_map[fut]
                    try:
                        arch = fut.result()
                        total_bytes += arch.bytes_transferred
                        new_items[rf.drive_id] = self._merge_drive_properties(
                            rf=rf,
                            base_kind=arch.kind,
                            base_meta=arch.meta,
                            entry_name=arch.entry_name,
                        )
                    except Exception as exc:
                        LOGGER.warning(
                            "Inspection ZIP échouée pour '%s' (%s) : %s",
                            rf.name,
                            rf.drive_id,
                            exc,
                        )
                        prop_kind, _ = parse_drive_properties(rf)
                        if prop_kind in ("note", "folder"):
                            # Repli propre sur les properties Google Drive seules
                            new_items[rf.drive_id] = self._merge_drive_properties(
                                rf=rf,
                                base_kind=prop_kind,
                                base_meta={},
                                entry_name=None,
                            )
                        elif rf.drive_id in old_items:
                            new_items[rf.drive_id] = old_items[rf.drive_id]

        self._last_sync_bytes = total_bytes
        self._index = {
            "schema_version": INDEX_SCHEMA_VERSION,
            "folder_id": folder_id,
            "synced_at": datetime.now(timezone.utc).isoformat(),
            "items": new_items,
        }
        _atomic_write_json(self.index_path, self._index)

        elapsed_ms = int((time.perf_counter() - t0) * 1000)
        LOGGER.info(
            "Sync Drive terminée en %d ms (%d éléments indexés, %.1f Ko transférés).",
            elapsed_ms,
            len(new_items),
            total_bytes / 1024.0,
        )

    # -------------------------------------------------------------------------
    # Reconstruction de l'arborescence Dossiers / Sous-dossiers / Notes
    # -------------------------------------------------------------------------

    def _is_pdf_cached_and_fresh(self, drive_id: str, modified_time: str) -> Tuple[bool, Optional[str]]:
        with self._cache_lock:
            entry = self._pdf_cache.get(drive_id)
        if not entry:
            return False, None
        filename = entry.get("pdf_filename")
        if not filename or entry.get("modified_time") != modified_time:
            return False, None
        if not (self.output_dir / filename).is_file():
            return False, None
        return True, str(filename)

    def _build_tree_payload(self) -> Dict[str, Any]:
        items: Dict[str, Dict[str, Any]] = self._index.get("items") or {}

        # Étape 0 : Déduplication par UUID Notein (conserve la copie la plus récente
        # si la sync Android a laissé un ancien fichier avant renommage/déplacement)
        latest_folders_by_uuid: Dict[str, Dict[str, Any]] = {}
        latest_notes_by_uuid: Dict[str, Dict[str, Any]] = {}

        for item in items.values():
            kind = item.get("kind")
            meta = item.get("meta") or {}
            uid = str(meta.get("id") or "") or item["drive_id"]
            if kind == "folder":
                prev = latest_folders_by_uuid.get(uid)
                if prev is None or _item_freshness_key(item) > _item_freshness_key(prev):
                    latest_folders_by_uuid[uid] = item
            elif kind == "note":
                prev = latest_notes_by_uuid.get(uid)
                if prev is None or _item_freshness_key(item) > _item_freshness_key(prev):
                    latest_notes_by_uuid[uid] = item

        # Étape 1 : Collecte des dossiers et détection de la corbeille
        raw_folders: Dict[str, Dict[str, Any]] = {}
        trashed_folder_ids: Set[str] = set()

        for fid, item in latest_folders_by_uuid.items():
            meta = item.get("meta") or {}
            if meta.get("inTrashBin"):
                trashed_folder_ids.add(fid)
                continue
            raw_folders[fid] = {
                "id": fid,
                "drive_id": item["drive_id"],
                "title": str(meta.get("title") or item.get("drive_name") or "Dossier"),
                "color_hex": _argb_int_to_hex(meta.get("coverColor"), "#64748b"),
                "parent_id": _normalize_parent_id(meta.get("parentId")),
                "favorite": bool(meta.get("favorite", False)),
                "last_modification_ms": int(meta.get("lastModificationTime") or 0),
                "subfolders": [],
                "notes": [],
                "note_count": 0,
            }

        # Propage la corbeille aux sous-dossiers dont un ancêtre est dans la corbeille
        def _has_trashed_ancestor(parent_id: Optional[str]) -> bool:
            seen: Set[str] = set()
            cur = parent_id
            while cur and cur not in seen:
                if cur in trashed_folder_ids:
                    return True
                seen.add(cur)
                parent_node = raw_folders.get(cur)
                cur = parent_node["parent_id"] if parent_node else None
            return False

        active_folders: Dict[str, Dict[str, Any]] = {}
        for fid, fnode in raw_folders.items():
            if _has_trashed_ancestor(fnode["parent_id"]):
                trashed_folder_ids.add(fid)
            else:
                active_folders[fid] = fnode

        # Étape 2 : Chaînage des dossiers avec protection anti-cycles et orphelins -> racine
        def _would_create_cycle(child_id: str, candidate_parent: str) -> bool:
            cur: Optional[str] = candidate_parent
            seen: Set[str] = {child_id}
            while cur:
                if cur in seen:
                    return True
                seen.add(cur)
                pnode = active_folders.get(cur)
                cur = pnode["parent_id"] if pnode else None
            return False

        root_folders: List[Dict[str, Any]] = []
        for fid, fnode in active_folders.items():
            pid = fnode["parent_id"]
            if pid and pid in active_folders and not _would_create_cycle(fid, pid):
                active_folders[pid]["subfolders"].append(fnode)
            else:
                root_folders.append(fnode)

        # Étape 3 : Rattachement des notes (en excluant la corbeille)
        root_notes: List[Dict[str, Any]] = []
        total_notes = 0
        cached_pdfs = 0

        for item in latest_notes_by_uuid.values():
            meta = item.get("meta") or {}
            if meta.get("inTrashBin"):
                continue
            pid = _normalize_parent_id(meta.get("parentId"))
            if pid and pid in trashed_folder_ids:
                continue

            is_cached, cached_filename = self._is_pdf_cached_and_fresh(
                item["drive_id"], item.get("modified_time") or ""
            )
            if is_cached:
                cached_pdfs += 1

            note_node = {
                "drive_id": item["drive_id"],
                "note_id": str(meta.get("id") or ""),
                "title": str(meta.get("title") or item.get("drive_name") or "Sans titre"),
                "parent_id": pid,
                "total_pages": int(meta.get("totalPagesCount") or 0),
                "has_embedded_pdf": bool(meta.get("pdfInfo")),
                "favorite": bool(meta.get("favorite", False)),
                "size_bytes": int(item.get("size") or 0),
                "modified_time": item.get("modified_time") or "",
                "last_modification_ms": int(meta.get("lastModificationTime") or 0),
                "is_cached_pdf": is_cached,
                "cached_filename": cached_filename,
            }
            total_notes += 1

            if pid and pid in active_folders:
                active_folders[pid]["notes"].append(note_node)
            else:
                root_notes.append(note_node)

        # Étape 4 : Tri récursif (favoris puis alphabétique) et comptage récursif
        def _sort_and_count(folder_node: Dict[str, Any]) -> int:
            folder_node["subfolders"].sort(key=lambda f: f["title"].casefold())
            folder_node["notes"].sort(key=lambda n: n["title"].casefold())
            count = len(folder_node["notes"])
            for sub in folder_node["subfolders"]:
                count += _sort_and_count(sub)
            folder_node["note_count"] = count
            return count

        root_folders.sort(key=lambda f: f["title"].casefold())
        root_notes.sort(key=lambda n: n["title"].casefold())
        for rf in root_folders:
            _sort_and_count(rf)

        return {
            "root_folders": root_folders,
            "root_notes": root_notes,
            "stats": {
                "total_folders": len(active_folders),
                "total_notes": total_notes,
                "cached_pdfs": cached_pdfs,
                "synced_at": self._index.get("synced_at"),
                "last_sync_bytes": self._last_sync_bytes,
                "output_dir": str(self.output_dir),
            },
        }

    # -------------------------------------------------------------------------
    # Conversion PDF à la demande + Cache intelligent à plat dans output/
    # -------------------------------------------------------------------------

    def _lookup_note_item(self, drive_id: str) -> Dict[str, Any]:
        item = (self._index.get("items") or {}).get(drive_id)
        if item is None:
            # Tente une synchronisation fraîche si l'index n'était pas encore chargé
            self.sync_and_get_tree(force_refresh=True)
            item = (self._index.get("items") or {}).get(drive_id)
        if item is None or item.get("kind") != "note":
            raise KeyError(f"Note introuvable dans l'index Drive : {drive_id}")
        return item

    def _resolve_flat_output_filename(
        self, drive_id: str, title: str, note_id: str
    ) -> str:
        """
        Détermine un nom .pdf unique à plat dans output/.
        Réutilise le nom précédent si cette note a déjà été convertie afin d'écraser
        proprement son ancienne version lors d'une mise à jour sur tablette.
        """
        with self._cache_lock:
            existing = self._pdf_cache.get(drive_id)
            if existing and existing.get("pdf_filename"):
                return str(existing["pdf_filename"])
            taken_by_others = {
                str(v.get("pdf_filename", "")).casefold()
                for k, v in self._pdf_cache.items()
                if k != drive_id and v.get("pdf_filename")
            }

        base = sanitize_filename(title, fallback="notein_document")
        candidate = f"{base}.pdf"
        if candidate.casefold() not in taken_by_others:
            return candidate

        short_id = (note_id or drive_id)[:8]
        candidate = f"{base}_{short_id}.pdf"
        counter = 2
        while candidate.casefold() in taken_by_others:
            candidate = f"{base}_{short_id}_{counter}.pdf"
            counter += 1
        return candidate

    def ensure_pdf(self, drive_id: str) -> ConversionResult:
        """
        Retourne le PDF converti dans output/ (à plat).
        Utilise le cache si la note n'a pas changé sur Drive, sinon télécharge
        le .dbfile en temporaire, le convertit via extract_pdf.py et met à jour le cache.
        """
        t0 = time.perf_counter()
        item = self._lookup_note_item(drive_id)
        meta = item.get("meta") or {}
        modified_time = str(item.get("modified_time") or "")
        title = str(meta.get("title") or item.get("drive_name") or "Sans titre")
        note_id = str(meta.get("id") or "")

        note_lock = self._get_note_lock(drive_id)
        with note_lock:
            # Vérification cache HIT sous verrou
            is_cached, cached_filename = self._is_pdf_cached_and_fresh(drive_id, modified_time)
            if is_cached and cached_filename:
                pdf_path = self.output_dir / cached_filename
                duration_ms = int((time.perf_counter() - t0) * 1000)
                LOGGER.info("Cache HIT pour '%s' -> %s (%d ms)", title, pdf_path.name, duration_ms)
                return ConversionResult(
                    drive_id=drive_id,
                    pdf_path=pdf_path,
                    filename=pdf_path.name,
                    from_cache=True,
                    mode_description="chargé depuis le cache local",
                    duration_ms=duration_ms,
                )

            # Cache MISS : téléchargement complet du .dbfile en temporaire + conversion
            self.output_dir.mkdir(parents=True, exist_ok=True)
            filename = self._resolve_flat_output_filename(drive_id, title, note_id)
            target_path = self.output_dir / filename

            with tempfile.TemporaryDirectory(prefix="notein_dl_") as tmpdir:
                tmp_db = Path(tmpdir) / f"{sanitize_filename(title)}.dbfile"
                tmp_pdf = Path(tmpdir) / filename

                LOGGER.info("Téléchargement Drive de '%s' (%d Ko)...", title, int(item.get("size") or 0) // 1024)
                self.drive.download_file_to_path(drive_id, tmp_db)

                LOGGER.info("Conversion PDF de '%s'...", title)
                doc = NoteinParser().parse(tmp_db)
                doc.title = title
                mode_desc = PdfBuilder(raw_only=False, render_background=True).build(doc, tmp_pdf)

                # Remplacement atomique dans output/ (via fichier temporaire dans le même répertoire)
                staging_path = self.output_dir / f".{filename}.tmp"
                staging_path.write_bytes(tmp_pdf.read_bytes())
                os.replace(staging_path, target_path)

            with self._cache_lock:
                self._pdf_cache[drive_id] = {
                    "modified_time": modified_time,
                    "pdf_filename": filename,
                    "title": title,
                    "converted_at": datetime.now(timezone.utc).isoformat(),
                }
                _atomic_write_json(self.pdf_cache_path, self._pdf_cache)

            duration_ms = int((time.perf_counter() - t0) * 1000)
            LOGGER.info(
                "Conversion terminée pour '%s' -> %s (%d ms | %s)",
                title,
                target_path.name,
                duration_ms,
                mode_desc,
            )
            return ConversionResult(
                drive_id=drive_id,
                pdf_path=target_path,
                filename=filename,
                from_cache=False,
                mode_description=mode_desc,
                duration_ms=duration_ms,
            )

    def get_ready_pdf_path(self, drive_id: str) -> Path:
        """Retourne le PDF prêt à servir (déclenche ensure_pdf si besoin)."""
        return self.ensure_pdf(drive_id).pdf_path
