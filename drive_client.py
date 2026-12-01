"""
Client Google Drive pour Notein (OAuth 2.0 lecture seule + lecture ZIP HTTP Range).

Ce module gère :
  - L'authentification OAuth 2.0 Desktop (credentials.json -> token.json) avec le scope
    strictement en lecture seule `drive.readonly`.
  - La découverte du dossier `NoteInDataSync` et le listing paginé des fichiers à plat.
  - L'extraction des métadonnées JSON (`note_meta.json` pour les `.dbfile`,
    `folder_<Titre>` pour les `.folders`) SANS télécharger les `.dbfile` complets,
    via des requêtes HTTP `Range` ciblant le Central Directory ZIP puis l'entrée JSON.
  - Le téléchargement complet en streaming à la demande lors de la conversion PDF.
  - Un client local de simulation (`LocalDirectoryMockClient`) pour les tests hors-ligne.
"""

from __future__ import annotations

from dataclasses import dataclass, field
from datetime import datetime, timezone
import io
import json
import logging
from pathlib import Path
import struct
import threading
import time
from typing import Any, Callable, Dict, List, Optional, Tuple
import zipfile
import zlib

import requests
from requests.adapters import HTTPAdapter

try:
    from google.auth.transport.requests import Request as GoogleAuthRequest
    from google.oauth2.credentials import Credentials
    from google_auth_oauthlib.flow import InstalledAppFlow
    from googleapiclient.discovery import build as build_google_service
except ImportError:
    GoogleAuthRequest = None  # type: ignore[assignment]
    Credentials = None  # type: ignore[assignment]
    InstalledAppFlow = None  # type: ignore[assignment]
    build_google_service = None  # type: ignore[assignment]


LOGGER = logging.getLogger("notein_drive")

SCOPES = ["https://www.googleapis.com/auth/drive.readonly"]
DEFAULT_SYNC_FOLDER_NAME = "NoteInDataSync"
DRIVE_MEDIA_URL = "https://www.googleapis.com/drive/v3/files/{file_id}?alt=media"

# Seuil en dessous duquel on lit le ZIP complet en 1 seule requête (typiquement les .folders)
SMALL_ARCHIVE_THRESHOLD = 40960  # 40 Ko
TAIL_FETCH_SIZE = 8192  # 8 Ko pour EOCD + Central Directory ZIP


# =============================================================================
# Exceptions et structures de données
# =============================================================================


class DriveClientError(Exception):
    """Erreur métier lors d'un appel Google Drive ou de l'authentification."""


class CredentialsMissingError(DriveClientError):
    """Le fichier credentials.json est absent du dossier gemini/."""


class NotAuthenticatedError(DriveClientError):
    """L'utilisateur n'est pas encore connecté à Google Drive."""


class SyncFolderNotFoundError(DriveClientError):
    """Le dossier NoteInDataSync n'a pas été trouvé sur Google Drive."""


@dataclass(frozen=True)
class DriveRemoteFile:
    """Représentation légère d'un fichier listé dans NoteInDataSync (sans contenu)."""

    drive_id: str
    name: str
    mime_type: str
    size: int
    modified_time: str
    version: str = ""
    properties: Dict[str, str] = field(default_factory=dict)


NOTEIN_MIME_NOTE = "application/vnd.notein-apps.dbfile"
NOTEIN_MIME_FOLDER = "application/vnd.notein-apps.folders"


def parse_drive_properties(rf: DriveRemoteFile) -> Tuple[Optional[str], Dict[str, Any]]:
    """
    Extrait les métadonnées live faisant autorité depuis les `properties` Google Drive.

    Notein met à jour ces propriétés via `files.update` lors des déplacements de dossiers,
    renommages et mises à la corbeille SANS ré-uploader le fichier ZIP `.dbfile`.
    Elles doivent donc toujours prévaloir sur le JSON interne du ZIP.
    """
    props = rf.properties or {}
    mime = rf.mime_type or props.get("mimeType") or ""

    kind: Optional[str] = None
    if mime == NOTEIN_MIME_FOLDER or "folderId" in props:
        kind = "folder"
    elif mime == NOTEIN_MIME_NOTE or "noteId" in props:
        kind = "note"

    if not props:
        return kind, {}

    meta: Dict[str, Any] = {}
    uid = props.get("folderId") if kind == "folder" else props.get("noteId")
    if uid and uid != "null":
        meta["id"] = str(uid)

    title = props.get("title")
    if title is not None and title != "null":
        meta["title"] = str(title)

    if "parentId" in props:
        raw_parent = props.get("parentId")
        meta["parentId"] = None if raw_parent in (None, "", "null") else str(raw_parent)

    if "inTrashBin" in props:
        meta["inTrashBin"] = str(props["inTrashBin"]).strip().lower() == "true"

    if "favorite" in props:
        meta["favorite"] = str(props["favorite"]).strip().lower() == "true"

    if "lastModificationTime" in props:
        try:
            meta["lastModificationTime"] = int(props["lastModificationTime"])
        except (TypeError, ValueError):
            pass

    if "sort" in props:
        try:
            meta["sortKey"] = int(props["sort"])
        except (TypeError, ValueError):
            pass

    return kind, meta


@dataclass(frozen=True)
class ArchiveMeta:
    """Métadonnées JSON extraites d'une archive Notein (.dbfile ou .folders)."""

    kind: str  # "note" | "folder" | "unknown"
    entry_name: Optional[str]
    meta: Dict[str, Any]
    bytes_transferred: int = 0


# =============================================================================
# Lecture distante de métadonnées ZIP via HTTP Range (sans télécharger le .dbfile)
# =============================================================================


def _is_folder_meta_entry(entry_name: str, is_known_folder_zip: bool = False) -> bool:
    """
    Identifie l'entrée JSON de métadonnées d'un fichier .folders Notein.

    Cas particulier validé sur "Exam/homework" : lorsque le titre du dossier contient
    un slash `/`, Android tronque le préfixe `folder_Exam/` et nomme l'entrée ZIP
    uniquement `homework`. En présence de `folder_labels.json` / `folder_tn_*`
    (ou du MIME `.folders`), toute entrée non-label et non-thumbnail est donc candidate.
    """
    if entry_name == "folder_labels.json" or entry_name.startswith("folder_tn_"):
        return False
    if entry_name.startswith("folder_"):
        return True
    if is_known_folder_zip and not entry_name.endswith(".json") and not entry_name.endswith(".png"):
        return True
    return False


def _classify_and_parse_small_zip(raw_bytes: bytes, mime_type: str = "") -> ArchiveMeta:
    """Analyse complète en mémoire d'une petite archive ZIP (<= 40 Ko, ex. .folders)."""
    if len(raw_bytes) < 22 or raw_bytes[:4] != b"PK\x03\x04":
        return ArchiveMeta(kind="unknown", entry_name=None, meta={}, bytes_transferred=len(raw_bytes))

    try:
        with zipfile.ZipFile(io.BytesIO(raw_bytes), "r") as zf:
            names = zf.namelist()
            if "note_meta.json" in names:
                data = json.loads(zf.read("note_meta.json").decode("utf-8"))
                if isinstance(data, dict):
                    return ArchiveMeta(
                        kind="note",
                        entry_name="note_meta.json",
                        meta=data,
                        bytes_transferred=len(raw_bytes),
                    )
            is_folder_zip = (
                mime_type == NOTEIN_MIME_FOLDER
                or "folder_labels.json" in names
                or any(n.startswith("folder_tn_") for n in names)
            )
            # Priorité aux entrées `folder_*`, puis repli pour titres contenant `/` (ex. `homework`)
            ordered = sorted(names, key=lambda n: (0 if n.startswith("folder_") else 1, n))
            for name in ordered:
                if not _is_folder_meta_entry(name, is_known_folder_zip=is_folder_zip):
                    continue
                try:
                    raw_entry = zf.read(name)
                    if len(raw_entry) > 16384 or raw_entry.startswith(b"\x89PNG"):
                        continue
                    data = json.loads(raw_entry.decode("utf-8"))
                    if isinstance(data, dict) and ("id" in data or "title" in data):
                        return ArchiveMeta(
                            kind="folder",
                            entry_name=name,
                            meta=data,
                            bytes_transferred=len(raw_bytes),
                        )
                except (UnicodeDecodeError, json.JSONDecodeError, zlib.error):
                    continue
    except (zipfile.BadZipFile, UnicodeDecodeError, json.JSONDecodeError, KeyError, zlib.error):
        pass

    return ArchiveMeta(kind="unknown", entry_name=None, meta={}, bytes_transferred=len(raw_bytes))


def extract_archive_meta_from_ranges(
    total_size: int,
    fetch_range_fn: Callable[[int, int], bytes],
    mime_type: str = "",
) -> ArchiveMeta:
    """
    Extrait `note_meta.json` ou `folder_<Titre>` d'une archive ZIP distante
    en transférant < 10 Ko grâce aux requêtes HTTP `Range`.

    Pourquoi passer par le Central Directory (PK\\x01\\x02) :
      Notein utilise `java.util.zip.ZipOutputStream` avec Data Descriptor (flag 0x0808).
      L'en-tête local (PK\\x03\\x04) contient donc compressed_size = 0, tandis que le
      Central Directory en fin de fichier contient les vrais `comp_size` et `local_hdr_off`.
    """
    if total_size < 22:
        return ArchiveMeta(kind="unknown", entry_name=None, meta={}, bytes_transferred=0)

    # Cas 1 : Petite archive (ex. .folders ~20-35 Ko) -> 1 seule requête suffit
    if total_size <= SMALL_ARCHIVE_THRESHOLD:
        raw = fetch_range_fn(0, total_size - 1)
        return _classify_and_parse_small_zip(raw, mime_type=mime_type)

    bytes_transferred = 0

    # Requête 1 : 8 derniers Ko pour End of Central Directory + Central Directory
    tail_len = min(TAIL_FETCH_SIZE, total_size)
    tail_start = total_size - tail_len
    tail = fetch_range_fn(tail_start, total_size - 1)
    bytes_transferred += len(tail)

    eocd_pos = tail.rfind(b"PK\x05\x06")
    if eocd_pos == -1 or eocd_pos + 22 > len(tail):
        return ArchiveMeta(kind="unknown", entry_name=None, meta={}, bytes_transferred=bytes_transferred)

    cd_size, cd_offset = struct.unpack_from("<II", tail, eocd_pos + 12)
    if cd_size == 0 or cd_offset == 0xFFFFFFFF or cd_size == 0xFFFFFFFF:
        return ArchiveMeta(kind="unknown", entry_name=None, meta={}, bytes_transferred=bytes_transferred)

    if cd_offset >= tail_start and (cd_offset - tail_start + cd_size) <= len(tail):
        cd_buf = tail[cd_offset - tail_start : cd_offset - tail_start + cd_size]
    else:
        # Repli rare si le Central Directory dépasse 8 Ko
        cd_end = min(total_size - 1, cd_offset + cd_size - 1)
        cd_buf = fetch_range_fn(cd_offset, cd_end)
        bytes_transferred += len(cd_buf)

    # Collecte toutes les entrées du Central Directory pour détecter aussi les dossiers avec `/`
    cd_entries: List[Tuple[str, int, int, int, int]] = []
    pos = 0
    cd_len = len(cd_buf)
    while pos + 46 <= cd_len:
        if cd_buf[pos : pos + 4] != b"PK\x01\x02":
            break
        (
            comp_method,
            _mod_t,
            _mod_d,
            _crc,
            comp_size,
            _uncomp_size,
            fname_len,
            extra_len,
            comment_len,
            _disk_start,
            _int_attr,
            _ext_attr,
            local_hdr_off,
        ) = struct.unpack_from("<HHHIIIHHHHHII", cd_buf, pos + 10)

        name_end = pos + 46 + fname_len
        if name_end > cd_len:
            break
        fname = cd_buf[pos + 46 : name_end].decode("utf-8", errors="replace")
        pos = name_end + extra_len + comment_len
        cd_entries.append((fname, comp_method, comp_size, fname_len, local_hdr_off))

    is_folder_zip = (
        mime_type == NOTEIN_MIME_FOLDER
        or any(e[0] == "folder_labels.json" or e[0].startswith("folder_tn_") for e in cd_entries)
    )

    target: Optional[Tuple[str, str, int, int, int, int]] = None
    for fname, comp_method, comp_size, fname_len, local_hdr_off in cd_entries:
        if fname == "note_meta.json":
            target = ("note", fname, comp_method, comp_size, fname_len, local_hdr_off)
            break
        if _is_folder_meta_entry(fname, is_known_folder_zip=is_folder_zip) and comp_size < 16384:
            if target is None or fname.startswith("folder_"):
                target = ("folder", fname, comp_method, comp_size, fname_len, local_hdr_off)

    if target is None:
        return ArchiveMeta(kind="unknown", entry_name=None, meta={}, bytes_transferred=bytes_transferred)

    kind, fname, comp_method, comp_size, fname_len, local_hdr_off = target
    # Marge de 256 octets pour l'éventuel champ extra de l'en-tête local
    needed_len = 30 + fname_len + 256 + comp_size
    slice_end = min(total_size - 1, local_hdr_off + needed_len - 1)

    if local_hdr_off >= tail_start and slice_end < total_size:
        # Déjà présent dans le tampon tail -> 0 requête supplémentaire !
        chunk = tail[local_hdr_off - tail_start : slice_end - tail_start + 1]
    else:
        # Requête 2 : micro-plage contenant l'en-tête local + les octets compressés de note_meta.json
        chunk = fetch_range_fn(local_hdr_off, slice_end)
        bytes_transferred += len(chunk)

    if len(chunk) < 30 or chunk[:4] != b"PK\x03\x04":
        return ArchiveMeta(kind="unknown", entry_name=None, meta={}, bytes_transferred=bytes_transferred)

    loc_fn_len, loc_ex_len = struct.unpack_from("<HH", chunk, 26)
    data_start = 30 + loc_fn_len + loc_ex_len
    comp_data = chunk[data_start : data_start + comp_size]
    if len(comp_data) < comp_size:
        # Extra field inhabituellement grand : second fetch exact
        exact_end = min(total_size - 1, local_hdr_off + data_start + comp_size - 1)
        exact_chunk = fetch_range_fn(local_hdr_off + data_start, exact_end)
        bytes_transferred += len(exact_chunk)
        comp_data = exact_chunk

    try:
        if comp_method == 8:
            raw_json = zlib.decompress(comp_data, -zlib.MAX_WBITS)
        elif comp_method == 0:
            raw_json = comp_data
        else:
            return ArchiveMeta(kind="unknown", entry_name=None, meta={}, bytes_transferred=bytes_transferred)
        parsed = json.loads(raw_json.decode("utf-8"))
        if not isinstance(parsed, dict):
            return ArchiveMeta(kind="unknown", entry_name=None, meta={}, bytes_transferred=bytes_transferred)
        return ArchiveMeta(
            kind=kind,
            entry_name=fname,
            meta=parsed,
            bytes_transferred=bytes_transferred,
        )
    except (zlib.error, UnicodeDecodeError, json.JSONDecodeError) as exc:
        LOGGER.warning("Décodage métadonnées ZIP échoué (%s) : %s", fname, exc)
        return ArchiveMeta(kind="unknown", entry_name=None, meta={}, bytes_transferred=bytes_transferred)


# =============================================================================
# Interface commune + Client Google Drive réel
# =============================================================================


class BaseNoteinDriveClient:
    """Interface abstraite permettant de basculer entre Google Drive réel et Mock local."""

    sync_folder_name: str = DEFAULT_SYNC_FOLDER_NAME
    is_mock: bool = False

    def get_auth_status(self) -> Dict[str, Any]:
        raise NotImplementedError

    def authenticate_interactive(self) -> Dict[str, Any]:
        raise NotImplementedError

    def disconnect(self) -> None:
        raise NotImplementedError

    def find_sync_folder_id(self, folder_name: Optional[str] = None) -> str:
        raise NotImplementedError

    def list_sync_files(self, folder_id: str) -> List[DriveRemoteFile]:
        raise NotImplementedError

    def inspect_remote_archive(self, remote_file: DriveRemoteFile) -> ArchiveMeta:
        raise NotImplementedError

    def download_file_to_path(self, file_id: str, dest_path: Path) -> None:
        raise NotImplementedError


class GoogleDriveNoteinClient(BaseNoteinDriveClient):
    """Client officiel Google Drive API v3 (OAuth 2.0 local lecture seule)."""

    def __init__(
        self,
        base_dir: Path,
        sync_folder_name: str = DEFAULT_SYNC_FOLDER_NAME,
    ) -> None:
        self.base_dir = base_dir
        self.credentials_path = base_dir / "credentials.json"
        self.token_path = base_dir / "token.json"
        self.sync_folder_name = sync_folder_name
        self.is_mock = False

        self._auth_lock = threading.Lock()
        self._creds: Optional[Any] = None
        self._user_email: Optional[str] = None

        # Session HTTP thread-safe avec pool de connexions keep-alive pour les requêtes Range
        self._session = requests.Session()
        adapter = HTTPAdapter(pool_connections=16, pool_maxsize=16)
        self._session.mount("https://", adapter)

    def _ensure_google_libs(self) -> None:
        if Credentials is None or InstalledAppFlow is None or build_google_service is None:
            raise DriveClientError(
                "Dépendances Google Drive absentes. Installez : "
                "pip install -r gemini/requirements.txt"
            )

    def _load_or_refresh_credentials(self) -> Optional[Any]:
        """Charge token.json et rafraîchit silencieusement le jeton s'il est expiré."""
        self._ensure_google_libs()
        with self._auth_lock:
            if self._creds is None and self.token_path.is_file():
                try:
                    self._creds = Credentials.from_authorized_user_file(
                        str(self.token_path), SCOPES
                    )
                except Exception as exc:
                    LOGGER.warning("token.json illisible (%s) : reconnexion requise.", exc)
                    self._creds = None

            if self._creds and self._creds.expired and self._creds.refresh_token:
                try:
                    self._creds.refresh(GoogleAuthRequest())
                    self._save_token_unlocked()
                except Exception as exc:
                    LOGGER.warning("Rafraîchissement OAuth échoué : %s", exc)
                    self._creds = None

            if self._creds and self._creds.valid:
                return self._creds
            return None

    def _save_token_unlocked(self) -> None:
        if self._creds is None:
            return
        tmp_path = self.token_path.with_suffix(".json.tmp")
        tmp_path.write_text(self._creds.to_json(), encoding="utf-8")
        tmp_path.replace(self.token_path)

    def _require_credentials(self) -> Any:
        creds = self._load_or_refresh_credentials()
        if creds is None:
            raise NotAuthenticatedError("Non connecté à Google Drive.")
        return creds

    def _force_refresh_token(self) -> str:
        """Force un rafraîchissement de jeton après une erreur HTTP 401."""
        self._ensure_google_libs()
        with self._auth_lock:
            if self._creds is None or not self._creds.refresh_token:
                raise NotAuthenticatedError("Session Google Drive expirée, veuillez vous reconnecter.")
            self._creds.refresh(GoogleAuthRequest())
            self._save_token_unlocked()
            return str(self._creds.token)

    def _fetch_user_email(self, creds: Any) -> Optional[str]:
        if self._user_email:
            return self._user_email
        try:
            service = build_google_service("drive", "v3", credentials=creds, cache_discovery=False)
            about = service.about().get(fields="user(emailAddress, displayName)").execute()
            user = about.get("user") or {}
            self._user_email = user.get("emailAddress") or user.get("displayName")
        except Exception as exc:
            LOGGER.debug("Impossible de récupérer l'e-mail utilisateur Drive : %s", exc)
        return self._user_email

    def get_auth_status(self) -> Dict[str, Any]:
        has_creds = self.credentials_path.is_file()
        creds = self._load_or_refresh_credentials() if has_creds or self.token_path.is_file() else None
        authenticated = creds is not None
        email = self._fetch_user_email(creds) if authenticated else None
        return {
            "has_credentials_file": has_creds,
            "authenticated": authenticated,
            "user_email": email,
            "credentials_path": str(self.credentials_path),
            "sync_folder_name": self.sync_folder_name,
            "is_mock": False,
        }

    def authenticate_interactive(self) -> Dict[str, Any]:
        self._ensure_google_libs()
        if not self.credentials_path.is_file():
            raise CredentialsMissingError(
                f"Fichier credentials.json introuvable dans : {self.credentials_path}"
            )

        with self._auth_lock:
            try:
                flow = InstalledAppFlow.from_client_secrets_file(
                    str(self.credentials_path), SCOPES
                )
                creds = flow.run_local_server(
                    port=0,
                    prompt="select_account",
                    success_message=(
                        "Connexion Google Drive réussie ! "
                        "Vous pouvez fermer cet onglet et retourner dans Notein -> PDF."
                    ),
                )
                self._creds = creds
                self._user_email = None
                self._save_token_unlocked()
            except Exception as exc:
                raise DriveClientError(f"Échec de l'authentification Google Drive : {exc}") from exc

        return self.get_auth_status()

    def disconnect(self) -> None:
        with self._auth_lock:
            self._creds = None
            self._user_email = None
            if self.token_path.is_file():
                self.token_path.unlink(missing_ok=True)

    def find_sync_folder_id(self, folder_name: Optional[str] = None) -> str:
        target_name = (folder_name or self.sync_folder_name).replace("'", "\\'")
        creds = self._require_credentials()
        service = build_google_service("drive", "v3", credentials=creds, cache_discovery=False)

        # 1. Recherche prioritaire à la racine de Mon Drive
        q_root = (
            f"name = '{target_name}' and "
            "mimeType = 'application/vnd.google-apps.folder' and "
            "'root' in parents and trashed = false"
        )
        res = service.files().list(q=q_root, pageSize=10, fields="files(id, name)").execute()
        files = res.get("files") or []
        if files:
            return str(files[0]["id"])

        # 2. Repli : n'importe où dans Mon Drive si l'utilisateur a déplacé le dossier
        q_any = (
            f"name = '{target_name}' and "
            "mimeType = 'application/vnd.google-apps.folder' and "
            "trashed = false"
        )
        res = service.files().list(q=q_any, pageSize=10, fields="files(id, name)").execute()
        files = res.get("files") or []
        if files:
            return str(files[0]["id"])

        raise SyncFolderNotFoundError(
            f"Dossier '{folder_name or self.sync_folder_name}' introuvable sur votre Google Drive."
        )

    def list_sync_files(self, folder_id: str) -> List[DriveRemoteFile]:
        creds = self._require_credentials()
        service = build_google_service("drive", "v3", credentials=creds, cache_discovery=False)
        query = (
            f"'{folder_id}' in parents and trashed = false "
            "and mimeType != 'application/vnd.google-apps.folder'"
        )
        items: List[DriveRemoteFile] = []
        page_token: Optional[str] = None
        while True:
            resp = (
                service.files()
                .list(
                    q=query,
                    pageSize=1000,
                    pageToken=page_token,
                    fields="nextPageToken, files(id, name, mimeType, size, modifiedTime, version, properties)",
                )
                .execute()
            )
            for f in resp.get("files") or []:
                raw_props = f.get("properties") or {}
                props = {str(k): str(v) for k, v in raw_props.items()} if isinstance(raw_props, dict) else {}
                items.append(
                    DriveRemoteFile(
                        drive_id=str(f["id"]),
                        name=str(f.get("name") or ""),
                        mime_type=str(f.get("mimeType") or ""),
                        size=int(f.get("size") or 0),
                        modified_time=str(f.get("modifiedTime") or ""),
                        version=str(f.get("version") or ""),
                        properties=props,
                    )
                )
            page_token = resp.get("nextPageToken")
            if not page_token:
                break
        return items

    def _authorized_get(
        self,
        url: str,
        headers: Optional[Dict[str, str]] = None,
        stream: bool = False,
        timeout: int = 30,
    ) -> requests.Response:
        creds = self._require_credentials()
        token = str(creds.token)
        req_headers = dict(headers or {})

        for attempt in range(3):
            req_headers["Authorization"] = f"Bearer {token}"
            resp = self._session.get(url, headers=req_headers, stream=stream, timeout=timeout)
            if resp.status_code == 401 and attempt == 0:
                resp.close()
                token = self._force_refresh_token()
                continue
            if resp.status_code in (429, 500, 502, 503, 504) and attempt < 2:
                resp.close()
                time.sleep(0.4 * (2**attempt))
                continue
            if resp.status_code not in (200, 206):
                detail = resp.text[:250] if not stream else f"HTTP {resp.status_code}"
                resp.close()
                raise DriveClientError(
                    f"Erreur Google Drive ({resp.status_code}) : {detail}"
                )
            return resp

        raise DriveClientError("Échec de la requête Google Drive après plusieurs tentatives.")

    def fetch_range(self, file_id: str, start: int, end_inclusive: int) -> bytes:
        url = DRIVE_MEDIA_URL.format(file_id=file_id)
        resp = self._authorized_get(
            url,
            headers={"Range": f"bytes={start}-{end_inclusive}"},
            stream=False,
            timeout=25,
        )
        try:
            return resp.content
        finally:
            resp.close()

    def inspect_remote_archive(self, remote_file: DriveRemoteFile) -> ArchiveMeta:
        return extract_archive_meta_from_ranges(
            total_size=remote_file.size,
            fetch_range_fn=lambda s, e: self.fetch_range(remote_file.drive_id, s, e),
            mime_type=remote_file.mime_type,
        )

    def download_file_to_path(self, file_id: str, dest_path: Path) -> None:
        url = DRIVE_MEDIA_URL.format(file_id=file_id)
        resp = self._authorized_get(url, stream=True, timeout=120)
        try:
            with dest_path.open("wb") as fh:
                for chunk in resp.iter_content(chunk_size=262144):
                    if chunk:
                        fh.write(chunk)
        finally:
            resp.close()


# =============================================================================
# Client Mock local (pour tests de bout en bout sur files_examples/ sans Drive)
# =============================================================================


class LocalDirectoryMockClient(BaseNoteinDriveClient):
    """
    Simule Google Drive à partir d'un dossier local (ex. ../files_examples),
    en exécutant exactement le même parseur ZIP par plages d'octets.
    """

    def __init__(self, mock_dir: Path) -> None:
        self.mock_dir = mock_dir.resolve()
        self.sync_folder_name = f"Local Mock ({self.mock_dir.name})"
        self.is_mock = True
        self._id_to_path: Dict[str, Path] = {}

    def get_auth_status(self) -> Dict[str, Any]:
        return {
            "has_credentials_file": True,
            "authenticated": True,
            "user_email": "mode-test-local@mock",
            "credentials_path": str(self.mock_dir),
            "sync_folder_name": self.sync_folder_name,
            "is_mock": True,
        }

    def authenticate_interactive(self) -> Dict[str, Any]:
        return self.get_auth_status()

    def disconnect(self) -> None:
        pass

    def find_sync_folder_id(self, folder_name: Optional[str] = None) -> str:
        if not self.mock_dir.is_dir():
            raise SyncFolderNotFoundError(f"Dossier mock introuvable : {self.mock_dir}")
        return "mock-sync-folder-id"

    def list_sync_files(self, folder_id: str) -> List[DriveRemoteFile]:
        self._id_to_path.clear()
        items: List[DriveRemoteFile] = []
        for idx, path in enumerate(sorted(self.mock_dir.iterdir())):
            if not path.is_file():
                continue
            stat = path.stat()
            drive_id = f"mock-{idx:03d}-{path.name}"
            mtime = datetime.fromtimestamp(stat.st_mtime, tz=timezone.utc).isoformat()
            self._id_to_path[drive_id] = path
            items.append(
                DriveRemoteFile(
                    drive_id=drive_id,
                    name=path.name,
                    mime_type="application/octet-stream",
                    size=stat.st_size,
                    modified_time=mtime,
                )
            )
        return items

    def _read_local_range(self, path: Path, start: int, end_inclusive: int) -> bytes:
        with path.open("rb") as fh:
            fh.seek(start)
            return fh.read(end_inclusive - start + 1)

    def inspect_remote_archive(self, remote_file: DriveRemoteFile) -> ArchiveMeta:
        path = self._id_to_path[remote_file.drive_id]
        return extract_archive_meta_from_ranges(
            total_size=remote_file.size,
            fetch_range_fn=lambda s, e: self._read_local_range(path, s, e),
            mime_type=remote_file.mime_type,
        )

    def download_file_to_path(self, file_id: str, dest_path: Path) -> None:
        if file_id not in self._id_to_path:
            # Reconstruit la map si appelé directement
            self.list_sync_files("mock-sync-folder-id")
        path = self._id_to_path[file_id]
        dest_path.write_bytes(path.read_bytes())
