#!/usr/bin/env python3
"""
Extracteur et reconstructeur PDF pour les fichiers Notein (.dbfile).

Format supporté : application/vnd.notein-apps.dbfile
Structure interne identifiée :
  - Conteneur ZIP standard (magic bytes PK\\x03\\x04)
  - Base de données SQLite 3 (Android Room) : note_database_note_<uuid>_db
  - Métadonnées JSON : note_meta.json, note_extra.json, note_label.json, ...
  - Flux PDF original optionnel : note_pdf_<titre>...pdf (%PDF- ... %%EOF)

Modes de traitement :
  1. PDF incorporé sans annotations ni pages insérées (ou option --raw-only) :
     Extraction directe sans perte du flux PDF original.
  2. PDF incorporé AVEC annotations / surlignages / pages insérées :
     Recomposition fidèle via PyMuPDF (ordre des pages, pages insérées,
     surlignages QuoteEntity, tracés vectoriels StrokeEntity, formes ShapeEntity).
  3. Carnet manuscrit pur (sans PDF incorporé) :
     Génération d'un PDF vectoriel complet (fond de papier, quadrillage/lignes,
     tracés à largeur variable sensibles à la pression, formes géométriques).
     Inclut un moteur vectoriel PDF pur Python en repli si PyMuPDF n'est pas installé.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass, field
import json
import logging
import math
from pathlib import Path
import re
import sqlite3
import struct
import sys
import tempfile
import zipfile
import zlib
from typing import Any, Dict, Iterable, List, Optional, Sequence, Tuple

try:
    import pymupdf  # PyMuPDF >= 1.24 / 2.x
except ImportError:
    try:
        import fitz as pymupdf  # Ancienne API PyMuPDF
    except ImportError:
        pymupdf = None  # type: ignore[assignment]


LOGGER = logging.getLogger("notein_extract")

# Constantes de signatures binaires et géométrie Notein
ZIP_MAGIC = b"PK\x03\x04"
SQLITE_MAGIC = b"SQLite format 3\x00"
PDF_MAGIC = b"%PDF-"
PDF_EOF_MARKER = b"%%EOF"

# Notein utilise 150 DPI pour les feuilles standards (A4 = 1240.1575 x 1753.937 px)
# Un point PDF vaut 1/72 pouce -> facteur de conversion 72 / 150 = 0.48 pt/px.
NOTEIN_STANDARD_DPI = 150.0
PDF_POINTS_PER_INCH = 72.0
STANDARD_PX_TO_PT = PDF_POINTS_PER_INCH / NOTEIN_STANDARD_DPI

# Extensions clairement non-dbfile à ignorer lors du parcours d'un dossier
IGNORED_DIR_EXTENSIONS = {
    ".pdf",
    ".py",
    ".md",
    ".txt",
    ".json",
    ".png",
    ".jpg",
    ".jpeg",
    ".gif",
    ".svg",
    ".csv",
    ".xml",
    ".html",
    ".log",
    ".ini",
    ".cfg",
    ".yaml",
    ".yml",
}


# =============================================================================
# Exceptions métier
# =============================================================================


class NoteinExtractionError(Exception):
    """Erreur générique lors de l'analyse ou de l'extraction d'un .dbfile."""


class InvalidDbFileError(NoteinExtractionError):
    """Le fichier d'entrée est corrompu ou non conforme au format Notein."""


class PdfGenerationError(NoteinExtractionError):
    """Échec lors de la génération ou de la sauvegarde du document PDF."""


# =============================================================================
# Structures de données internes
# =============================================================================


@dataclass
class StrokePoint:
    """Point d'un tracé dans le repère de la page Notein (origine en haut à gauche)."""

    x: float
    y: float
    pressure: float = 0.5
    elapsed_ms: float = 0.0
    tilt: float = 0.0
    orientation: float = 0.0


@dataclass
class StrokeData:
    """Tracé vectoriel issu de la table StrokeEntity (Protobuf ou JSON)."""

    stroke_id: str
    page_id: str
    layer_id: str
    creation_time: int
    rgba: Tuple[float, float, float, float]
    base_width: float  # Diamètre de base dans le repère page Notein
    brush_type: str
    points: List[StrokePoint]
    is_highlighter: bool = False
    is_pressure_sensitive: bool = True
    has_sql_bbox: bool = True


@dataclass
class ShapeData:
    """Forme géométrique issue de la table ShapeEntity."""

    shape_id: str
    page_id: str
    layer_id: str
    creation_time: int
    shape_type: int
    rgba: Tuple[float, float, float, float]
    width: float
    points: List[Tuple[float, float]]
    style: int = 0
    blend_mode: int = -1
    fill_opacity: float = 0.0
    tape_like: bool = False


@dataclass
class QuoteData:
    """Surlignage ou soulignement de texte PDF issu de la table QuoteEntity."""

    quote_id: str
    page_id: str
    layer_id: str
    quote_type: int
    bg_rgba: Tuple[float, float, float, float]
    underline_rgba: Tuple[float, float, float, float]
    rects: List[Tuple[float, float, float, float]]  # (left, top, right, bottom)
    text: str


@dataclass
class TextBoxData:
    """Zone de texte issue de la table TextBoxEntity (support générique)."""

    box_id: str
    page_id: str
    layer_id: str
    text: str
    font_size: float
    text_rgba: Tuple[float, float, float, float]
    bg_rgba: Tuple[float, float, float, float]
    bounds: Optional[Tuple[float, float, float, float]]


@dataclass
class NotePage:
    """Description complète d'une page Notein issue de PageEntity."""

    page_id: str
    source: int  # 0=défaut, 1=page de note, 2=page PDF
    width: float
    height: float
    orientation: str  # "VERTICAL" ou "HORIZONTAL"
    rotation_quarter_turns: int  # 0, 1, 2, 3 -> 0°, 90°, 180°, 270°
    padding: Tuple[float, float, float, float]  # (left, top, right, bottom)
    padding_rgba: Tuple[float, float, float, float]
    paper_spec_name: str
    theme_type: str
    pdf_page_num: Optional[int] = None
    bg_rgba: Tuple[float, float, float, float] = (1.0, 1.0, 1.0, 1.0)
    paper_style_type: str = ""
    paper_style_params: Dict[str, Any] = field(default_factory=dict)
    strokes: List[StrokeData] = field(default_factory=list)
    shapes: List[ShapeData] = field(default_factory=list)
    quotes: List[QuoteData] = field(default_factory=list)
    textboxes: List[TextBoxData] = field(default_factory=list)


@dataclass
class NoteinDocument:
    """Représentation en mémoire complète d'un fichier Notein .dbfile."""

    source_path: Path
    note_id: str
    title: str
    total_pages_meta: int
    embedded_pdf_name: Optional[str] = None
    embedded_pdf_bytes: Optional[bytes] = None
    pages: List[NotePage] = field(default_factory=list)
    layer_order: List[str] = field(default_factory=lambda: ["paper_theme", "default"])
    visible_layers: Dict[str, bool] = field(default_factory=dict)
    warnings: List[str] = field(default_factory=list)

    def has_visual_modifications_over_pdf(self, pdf_page_count: int) -> bool:
        """Indique si la note modifie ou enrichit le PDF d'origine."""
        if not self.pages:
            return False
        if len(self.pages) != pdf_page_count:
            return True
        for expected_idx, page in enumerate(self.pages):
            if page.pdf_page_num != expected_idx:
                return True
            if page.rotation_quarter_turns % 4 != 0:
                return True
            if any(abs(v) > 1e-3 for v in page.padding):
                return True
            if page.strokes or page.shapes or page.quotes or page.textboxes:
                return True
        return False


# =============================================================================
# Utilitaires Couleurs, Matrices & Protobuf (sans dépendance externe)
# =============================================================================


def argb32_to_rgba(color_int: int) -> Tuple[float, float, float, float]:
    """Convertit un entier Android ARGB 32 bits (signé ou non) en RGBA [0..1]."""
    u = color_int & 0xFFFFFFFF
    a = ((u >> 24) & 0xFF) / 255.0
    r = ((u >> 16) & 0xFF) / 255.0
    g = ((u >> 8) & 0xFF) / 255.0
    b = (u & 0xFF) / 255.0
    return (r, g, b, a)


def colorlong_to_rgba(color_val: int) -> Tuple[float, float, float, float]:
    """
    Convertit une couleur Android ColorLong 64 bits (Jetpack Compose / androidx.ink)
    en tuple RGBA normalisé [0..1].

    Encodage Android sRGB (ColorSpace ID = 0) :
      bits 63..32 = 0xAARRGGBB, bits 31..0 = 0x00000000
    Si la valeur tient sur 32 bits (cas de repli), la traite comme ARGB 32 bits.
    """
    if color_val == 0:
        return (0.0, 0.0, 0.0, 0.0)
    if color_val > 0xFFFFFFFF or color_val < -0x80000000:
        argb32 = (color_val >> 32) & 0xFFFFFFFF
    else:
        argb32 = color_val & 0xFFFFFFFF
    return argb32_to_rgba(argb32)


def mat3_mul(a: Sequence[float], b: Sequence[float]) -> Tuple[float, ...]:
    """Produit matriciel de deux matrices 3x3 stockées en ordre ligne (row-major)."""
    return (
        a[0] * b[0] + a[1] * b[3] + a[2] * b[6],
        a[0] * b[1] + a[1] * b[4] + a[2] * b[7],
        a[0] * b[2] + a[1] * b[5] + a[2] * b[8],
        a[3] * b[0] + a[4] * b[3] + a[5] * b[6],
        a[3] * b[1] + a[4] * b[4] + a[5] * b[7],
        a[3] * b[2] + a[4] * b[5] + a[5] * b[8],
        a[6] * b[0] + a[7] * b[3] + a[8] * b[6],
        a[6] * b[1] + a[7] * b[4] + a[8] * b[7],
        a[6] * b[2] + a[7] * b[5] + a[8] * b[8],
    )


def apply_mat3(m: Sequence[float], x: float, y: float) -> Tuple[float, float]:
    """Applique une transformation affine 3x3 (row-major) au point (x, y)."""
    return (
        m[0] * x + m[1] * y + m[2],
        m[3] * x + m[4] * y + m[5],
    )


def mat3_scale_factor(m: Sequence[float]) -> float:
    """Calcule le facteur d'échelle isotrope moyen d'une matrice affine 3x3."""
    det = abs(m[0] * m[4] - m[1] * m[3])
    return math.sqrt(det) if det > 1e-12 else 1.0


def decode_varint(buf: bytes, pos: int) -> Tuple[int, int]:
    """Décode un entier Varint Protobuf non signé à partir de l'offset pos."""
    result = 0
    shift = 0
    length = len(buf)
    while True:
        if pos >= length:
            raise ValueError("Varint Protobuf tronqué")
        byte = buf[pos]
        pos += 1
        result |= (byte & 0x7F) << shift
        if not (byte & 0x80):
            return result, pos
        shift += 7
        if shift > 70:
            raise ValueError("Varint Protobuf invalide (> 10 octets)")


def parse_protobuf_fields(buf: bytes) -> List[Tuple[int, int, Any]]:
    """
    Parseur bas niveau Protobuf (wire format standard) sans schéma compilé.
    Retourne une liste de triplets (field_number, wire_type, raw_value).
    """
    pos = 0
    end = len(buf)
    fields: List[Tuple[int, int, Any]] = []
    while pos < end:
        tag, pos = decode_varint(buf, pos)
        field_num = tag >> 3
        wire_type = tag & 0x07
        if field_num == 0:
            raise ValueError("Numéro de champ Protobuf nul invalide")
        if wire_type == 0:  # Varint
            val, pos = decode_varint(buf, pos)
            fields.append((field_num, wire_type, val))
        elif wire_type == 1:  # 64-bit
            if pos + 8 > end:
                raise ValueError("Champ fixed64 Protobuf tronqué")
            fields.append((field_num, wire_type, buf[pos : pos + 8]))
            pos += 8
        elif wire_type == 2:  # Length-delimited
            size, pos = decode_varint(buf, pos)
            if pos + size > end:
                raise ValueError("Champ length-delimited Protobuf tronqué")
            fields.append((field_num, wire_type, buf[pos : pos + size]))
            pos += size
        elif wire_type == 5:  # 32-bit
            if pos + 4 > end:
                raise ValueError("Champ fixed32 Protobuf tronqué")
            fields.append((field_num, wire_type, buf[pos : pos + 4]))
            pos += 4
        else:
            raise ValueError(f"Wire type Protobuf non supporté : {wire_type}")
    return fields


def decode_ink_stroke_blob(
    blob: bytes,
    page_id: str,
    fallback_id: str,
    fallback_layer: str,
    fallback_time: int,
    has_sql_bbox: bool,
) -> Optional[StrokeData]:
    """
    Décode un BLOB Protobuf de StrokeEntity.ink_stroke_blob.

    Schéma rétro-ingénieré (moteur Notein Ink / notein-fountain-v2) :
      field 1  (string)   : stroke_id (UUID)
      field 2  (string)   : layer_id
      field 3  (varint)   : creation_time (ms)
      field 4  (float32)  : brush_size (diamètre nominal)
      field 5  (varint)   : color (Android ColorLong 64 bits : argb << 32)
      field 6  (float32)  : epsilon (0.01)
      field 7  (string)   : brush_type (ex: "notein-fountain-v2")
      field 8  (varint)   : tool_type (1 = stylet)
      field 9  (float32)  : stroke_unit_length
      field 10 (bytes)    : float32[2*N] -> coordonnées brutes [x0, y0, x1, y1, ...]
      field 11 (bytes)    : float32[5*N] -> attributs par point
                            [elapsed_ms, pressure, tilt_rad, orientation_rad, unit_len]
      field 12 (bytes)    : float32[9] -> matrice 3x3 M_input (échelle vue/zoom)
      field 13 (bytes)    : float32[9] -> matrice 3x3 M_transform (page + lasso)
      field 14 (repeated) : paramètres pinceau {1: key (str), 2: value (float32)}

    Transformation validée : P_page = (M13 @ M12) @ [x_raw, y_raw, 1]^T
    """
    fields = parse_protobuf_fields(blob)
    stroke_id = fallback_id
    layer_id = fallback_layer
    creation_time = fallback_time
    brush_size = 4.0
    rgba = (0.0, 0.0, 0.0, 1.0)
    brush_type = "notein-fountain-v2"
    raw_xy: Tuple[float, ...] = ()
    raw_attrs: Tuple[float, ...] = ()
    m12: Tuple[float, ...] = (1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0)
    m13: Tuple[float, ...] = (1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0)

    for fnum, wtype, val in fields:
        if fnum == 1 and wtype == 2:
            stroke_id = val.decode("utf-8", errors="replace")
        elif fnum == 2 and wtype == 2:
            layer_id = val.decode("utf-8", errors="replace")
        elif fnum == 3 and wtype == 0:
            creation_time = int(val)
        elif fnum == 4 and wtype == 5:
            brush_size = struct.unpack("<f", val)[0]
        elif fnum == 5 and wtype == 0:
            rgba = colorlong_to_rgba(int(val))
        elif fnum == 7 and wtype == 2:
            brush_type = val.decode("utf-8", errors="replace")
        elif fnum == 10 and wtype == 2:
            count = len(val) // 4
            raw_xy = struct.unpack(f"<{count}f", val[: count * 4])
        elif fnum == 11 and wtype == 2:
            count = len(val) // 4
            raw_attrs = struct.unpack(f"<{count}f", val[: count * 4])
        elif fnum == 12 and wtype == 2 and len(val) == 36:
            m12 = struct.unpack("<9f", val)
        elif fnum == 13 and wtype == 2 and len(val) == 36:
            m13 = struct.unpack("<9f", val)

    n_pts = len(raw_xy) // 2
    if n_pts == 0:
        return None

    transform = mat3_mul(m13, m12)
    scale = mat3_scale_factor(transform)
    has_full_attrs = len(raw_attrs) == n_pts * 5

    points: List[StrokePoint] = []
    for i in range(n_pts):
        px, py = apply_mat3(transform, raw_xy[2 * i], raw_xy[2 * i + 1])
        if not (math.isfinite(px) and math.isfinite(py)):
            continue
        if has_full_attrs:
            base = 5 * i
            elapsed_ms = raw_attrs[base]
            pressure = raw_attrs[base + 1]
            tilt = raw_attrs[base + 2]
            orientation = raw_attrs[base + 3]
        else:
            elapsed_ms, pressure, tilt, orientation = 0.0, 0.5, 0.0, 0.0
        points.append(
            StrokePoint(
                x=px,
                y=py,
                pressure=max(0.0, min(1.0, float(pressure))),
                elapsed_ms=float(elapsed_ms),
                tilt=float(tilt),
                orientation=float(orientation),
            )
        )

    if not points:
        return None

    bt_lower = brush_type.lower()
    is_highlighter = "highlight" in bt_lower or "marker" in bt_lower or rgba[3] < 0.85
    is_pressure_sensitive = not is_highlighter and "ball" not in bt_lower and "mono" not in bt_lower

    return StrokeData(
        stroke_id=stroke_id,
        page_id=page_id,
        layer_id=layer_id,
        creation_time=creation_time,
        rgba=rgba,
        base_width=max(0.1, float(brush_size) * scale),
        brush_type=brush_type,
        points=points,
        is_highlighter=is_highlighter,
        is_pressure_sensitive=is_pressure_sensitive,
        has_sql_bbox=has_sql_bbox,
    )


def decode_record_json_stroke(
    record_json: str,
    page_id: str,
    fallback_id: str,
    fallback_layer: str,
    fallback_time: int,
    has_sql_bbox: bool,
) -> Optional[StrokeData]:
    """Décode un tracé stocké en JSON dans StrokeEntity.record_json ou ink_stroke_json."""
    data = json.loads(record_json)
    raw_points = data.get("points") or []
    if not raw_points:
        return None

    stroke_type = int(data.get("type", 0))
    rgba = argb32_to_rgba(int(data.get("color", -16777216)))
    width = float(data.get("width", 4.0))

    # Type 9 observé dans Notein : surligneur rectiligne / marqueur large
    is_highlighter = stroke_type in (2, 3, 9) or rgba[3] < 0.85
    if is_highlighter and rgba[3] > 0.75:
        rgba = (rgba[0], rgba[1], rgba[2], 0.42)

    points: List[StrokePoint] = []
    for pt in raw_points:
        x = float(pt.get("x", 0.0))
        y = float(pt.get("y", 0.0))
        p = float(pt.get("p", 1.0))
        if math.isfinite(x) and math.isfinite(y):
            points.append(StrokePoint(x=x, y=y, pressure=max(0.0, min(1.0, p))))

    if not points:
        return None

    return StrokeData(
        stroke_id=str(data.get("id") or fallback_id),
        page_id=page_id,
        layer_id=str(data.get("layerId") or fallback_layer),
        creation_time=int(data.get("creationTime") or fallback_time),
        rgba=rgba,
        base_width=max(0.1, width),
        brush_type=f"record-json-type-{stroke_type}",
        points=points,
        is_highlighter=is_highlighter,
        is_pressure_sensitive=not is_highlighter,
        has_sql_bbox=has_sql_bbox,
    )


# =============================================================================
# Parseur d'archive .dbfile et de base SQLite Notein
# =============================================================================


class NoteinParser:
    """Analyse une archive Notein (.dbfile) et extrait sa structure complète."""

    def parse(self, file_path: Path) -> NoteinDocument:
        """Valide et charge un fichier .dbfile en mémoire."""
        if not file_path.exists() or not file_path.is_file():
            raise InvalidDbFileError(f"Fichier introuvable : {file_path}")

        file_size = file_path.stat().st_size
        if file_size < 30:
            raise InvalidDbFileError(
                f"Fichier trop petit ({file_size} octets) pour être un .dbfile valide"
            )

        with file_path.open("rb") as fh:
            header = fh.read(4)
        if header != ZIP_MAGIC:
            raise InvalidDbFileError(
                f"Signature binaire invalide (attendu ZIP PK\\x03\\x04, trouvé {header!r})"
            )

        try:
            zf = zipfile.ZipFile(file_path, "r")
        except (zipfile.BadZipFile, OSError) as exc:
            raise InvalidDbFileError(f"Archive ZIP corrompue : {exc}") from exc

        with zf:
            names = zf.namelist()
            if not names:
                raise InvalidDbFileError("Archive ZIP vide")

            db_entry = self._find_entry(names, prefix="note_database_", suffix="_db")
            pdf_entry = self._find_pdf_entry(names)
            meta_entry = "note_meta.json" if "note_meta.json" in names else None

            if not db_entry and not pdf_entry:
                raise InvalidDbFileError(
                    "L'archive ZIP ne contient ni base SQLite Notein (note_database_*_db) "
                    "ni document PDF incorporé (*.pdf)"
                )

            warnings: List[str] = []
            meta = self._read_meta(zf, meta_entry, warnings)
            note_id = str(meta.get("id") or self._extract_uuid_from_name(file_path.name))
            title = str(meta.get("title") or self._derive_title_from_filename(file_path.name))
            total_pages_meta = int(meta.get("totalPagesCount") or 0)

            embedded_pdf_bytes: Optional[bytes] = None
            if pdf_entry:
                try:
                    raw_pdf = zf.read(pdf_entry)
                except (zipfile.BadZipFile, zlib.error, RuntimeError, OSError) as exc:
                    raise InvalidDbFileError(
                        f"Flux PDF incorporé corrompu ({pdf_entry}) : {exc}"
                    ) from exc
                if not self._is_valid_pdf_stream(raw_pdf):
                    warnings.append(
                        f"Le flux PDF incorporé '{pdf_entry}' ne présente pas les marqueurs "
                        f"standards %PDF- / %%EOF."
                    )
                embedded_pdf_bytes = raw_pdf

            doc = NoteinDocument(
                source_path=file_path,
                note_id=note_id,
                title=title,
                total_pages_meta=total_pages_meta,
                embedded_pdf_name=pdf_entry,
                embedded_pdf_bytes=embedded_pdf_bytes,
                warnings=warnings,
            )

            if db_entry:
                try:
                    db_bytes = zf.read(db_entry)
                except (zipfile.BadZipFile, zlib.error, RuntimeError, OSError) as exc:
                    if embedded_pdf_bytes is not None:
                        doc.warnings.append(
                            f"Base SQLite illisible ({exc}) : repli sur le PDF incorporé brut."
                        )
                        return doc
                    raise InvalidDbFileError(
                        f"Base SQLite corrompue dans l'archive ({db_entry}) : {exc}"
                    ) from exc

                if not db_bytes.startswith(SQLITE_MAGIC):
                    if embedded_pdf_bytes is not None:
                        doc.warnings.append(
                            "En-tête SQLite invalide : repli sur le PDF incorporé brut."
                        )
                        return doc
                    raise InvalidDbFileError(
                        f"L'entrée '{db_entry}' n'a pas l'en-tête SQLite format 3"
                    )

                self._parse_sqlite_bytes(db_bytes, doc)

            return doc

    @staticmethod
    def _find_entry(names: Sequence[str], prefix: str, suffix: str) -> Optional[str]:
        for name in names:
            base = Path(name).name
            if base.startswith(prefix) and base.endswith(suffix):
                return name
        return None

    @staticmethod
    def _find_pdf_entry(names: Sequence[str]) -> Optional[str]:
        # Privilégie les fichiers préfixés par note_pdf_
        for name in names:
            base = Path(name).name
            if base.startswith("note_pdf_") and base.lower().endswith(".pdf"):
                return name
        for name in names:
            if name.lower().endswith(".pdf"):
                return name
        return None

    @staticmethod
    def _is_valid_pdf_stream(data: bytes) -> bool:
        head_idx = data[:1024].find(PDF_MAGIC)
        tail_idx = data[-2048:].rfind(PDF_EOF_MARKER)
        return head_idx != -1 and tail_idx != -1

    @staticmethod
    def _read_meta(
        zf: zipfile.ZipFile, meta_entry: Optional[str], warnings: List[str]
    ) -> Dict[str, Any]:
        if not meta_entry:
            return {}
        try:
            raw = zf.read(meta_entry)
            if not raw.strip():
                return {}
            parsed = json.loads(raw.decode("utf-8"))
            return parsed if isinstance(parsed, dict) else {}
        except Exception as exc:
            warnings.append(f"Impossible de lire note_meta.json : {exc}")
            return {}

    @staticmethod
    def _extract_uuid_from_name(filename: str) -> str:
        match = re.search(
            r"([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})",
            filename,
        )
        return match.group(1) if match else ""

    @staticmethod
    def _derive_title_from_filename(filename: str) -> str:
        stem = filename[:-7] if filename.lower().endswith(".dbfile") else Path(filename).stem
        # Supprime un éventuel suffixe _<uuid> ajouté par la sauvegarde Notein
        cleaned = re.sub(
            r"_[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$",
            "",
            stem,
        )
        return cleaned or stem

    def _parse_sqlite_bytes(self, db_bytes: bytes, doc: NoteinDocument) -> None:
        """Charge la base SQLite via un fichier temporaire sécurisé et lit toutes les entités."""
        with tempfile.TemporaryDirectory(prefix="notein_db_") as tmpdir:
            db_path = Path(tmpdir) / "note.db"
            db_path.write_bytes(db_bytes)

            try:
                conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
                conn.row_factory = sqlite3.Row
            except sqlite3.Error as exc:
                if doc.embedded_pdf_bytes is not None:
                    doc.warnings.append(
                        f"Ouverture SQLite impossible ({exc}) : repli sur le PDF incorporé."
                    )
                    return
                raise InvalidDbFileError(f"Base SQLite illisible : {exc}") from exc

            try:
                tables = {
                    row[0]
                    for row in conn.execute(
                        "SELECT name FROM sqlite_master WHERE type='table'"
                    ).fetchall()
                }
                if "NoteContentEntity" not in tables or "PageEntity" not in tables:
                    if doc.embedded_pdf_bytes is not None:
                        doc.warnings.append(
                            "Schéma SQLite incomplet : repli sur le PDF incorporé."
                        )
                        return
                    raise InvalidDbFileError(
                        "Tables NoteContentEntity / PageEntity absentes de la base SQLite"
                    )

                self._load_layers(conn, tables, doc)
                page_order, default_page_id = self._load_note_content(conn, doc)
                pages_by_id = self._load_pages(conn, page_order, default_page_id, doc)

                if "StrokeEntity" in tables:
                    self._load_strokes(conn, pages_by_id, doc)
                if "ShapeEntity" in tables:
                    self._load_shapes(conn, pages_by_id, doc)
                if "QuoteEntity" in tables:
                    self._load_quotes(conn, pages_by_id, doc)
                if "TextBoxEntity" in tables:
                    self._load_textboxes(conn, pages_by_id, doc)

                doc.pages = [pages_by_id[pid] for pid in page_order if pid in pages_by_id]
            except sqlite3.DatabaseError as exc:
                if doc.embedded_pdf_bytes is not None:
                    doc.warnings.append(
                        f"Erreur de lecture SQLite ({exc}) : repli sur le PDF incorporé."
                    )
                    doc.pages = []
                    return
                raise InvalidDbFileError(f"Base SQLite corrompue : {exc}") from exc
            finally:
                conn.close()

    @staticmethod
    def _load_layers(conn: sqlite3.Connection, tables: set, doc: NoteinDocument) -> None:
        if "PageLayerEntity" not in tables:
            return
        for row in conn.execute("SELECT id, visible FROM PageLayerEntity"):
            doc.visible_layers[str(row["id"])] = bool(row["visible"])

    @staticmethod
    def _load_note_content(
        conn: sqlite3.Connection, doc: NoteinDocument
    ) -> Tuple[List[str], Optional[str]]:
        row = conn.execute(
            "SELECT page_list, page_layer_list, default_page_id FROM NoteContentEntity LIMIT 1"
        ).fetchone()
        if not row:
            return [], None
        page_order = json.loads(row["page_list"]) if row["page_list"] else []
        if row["page_layer_list"]:
            try:
                layers = json.loads(row["page_layer_list"])
                if isinstance(layers, list):
                    doc.layer_order = [str(item) for item in layers]
            except json.JSONDecodeError:
                pass
        return [str(pid) for pid in page_order], row["default_page_id"]

    @staticmethod
    def _load_pages(
        conn: sqlite3.Connection,
        page_order: List[str],
        default_page_id: Optional[str],
        doc: NoteinDocument,
    ) -> Dict[str, NotePage]:
        rows = conn.execute("SELECT * FROM PageEntity").fetchall()
        pages_by_id: Dict[str, NotePage] = {}

        for row in rows:
            pid = str(row["id"])
            if row["is_in_trash_bin"]:
                continue
            # Ignore le modèle de page par défaut s'il ne figure pas dans page_list
            if pid == default_page_id and pid not in page_order:
                continue

            spec = _safe_json_loads(row["paper_spec"], {})
            theme = _safe_json_loads(row["paper_theme"], {})
            padding_obj = _safe_json_loads(row["paper_padding"], {})

            orientation = str(row["page_orientation"] or "VERTICAL").upper()
            raw_w = float(spec.get("preciseWidth") or spec.get("width") or 1240.0)
            raw_h = float(spec.get("preciseHeight") or spec.get("height") or 1754.0)
            if orientation == "HORIZONTAL":
                width, height = raw_h, raw_w
            else:
                width, height = raw_w, raw_h

            padding = (
                float(padding_obj.get("left", 0.0)),
                float(padding_obj.get("top", 0.0)),
                float(padding_obj.get("right", 0.0)),
                float(padding_obj.get("bottom", 0.0)),
            )
            padding_rgba = (
                argb32_to_rgba(int(row["padding_color"]))
                if row["padding_color"]
                else (1.0, 1.0, 1.0, 1.0)
            )

            theme_type = str(theme.get("type") or "")
            pdf_page_num: Optional[int] = None
            bg_rgba = (1.0, 1.0, 1.0, 1.0)
            paper_style_type = ""
            paper_style_params: Dict[str, Any] = {}

            if theme_type.endswith("PdfPaperTheme") and "pageNum" in theme:
                pdf_page_num = int(theme["pageNum"])
            else:
                base_theme = theme.get("baseTheme") or {}
                if isinstance(base_theme, dict) and "color" in base_theme:
                    bg_rgba = argb32_to_rgba(int(base_theme["color"]))
                elif "color" in theme:
                    bg_rgba = argb32_to_rgba(int(theme["color"]))

                paper_style = theme.get("paperStyle") or {}
                if isinstance(paper_style, dict):
                    paper_style_type = str(paper_style.get("type") or "")
                    paper_style_params = paper_style

            pages_by_id[pid] = NotePage(
                page_id=pid,
                source=int(row["source"] or 0),
                width=width,
                height=height,
                orientation=orientation,
                rotation_quarter_turns=int(row["rotation_direction_index"] or 0) % 4,
                padding=padding,
                padding_rgba=padding_rgba,
                paper_spec_name=str(spec.get("name") or ""),
                theme_type=theme_type,
                pdf_page_num=pdf_page_num,
                bg_rgba=bg_rgba,
                paper_style_type=paper_style_type,
                paper_style_params=paper_style_params,
            )

        # Si page_list était absent, ordonne les pages par date de création
        if not page_order:
            ordered = sorted(
                (r for r in rows if str(r["id"]) in pages_by_id),
                key=lambda r: int(r["creation_time"] or 0),
            )
            page_order.extend(str(r["id"]) for r in ordered)

        return pages_by_id

    @staticmethod
    def _is_layer_visible(layer_id: str, doc: NoteinDocument) -> bool:
        if layer_id in ("", "none"):
            return True
        return doc.visible_layers.get(layer_id, True)

    def _load_strokes(
        self,
        conn: sqlite3.Connection,
        pages_by_id: Dict[str, NotePage],
        doc: NoteinDocument,
    ) -> None:
        query = (
            "SELECT id, page_id, layer_id, creation_time, record_json, "
            "ink_stroke_json, ink_stroke_blob, left "
            "FROM StrokeEntity ORDER BY creation_time ASC"
        )
        skipped = 0
        for row in conn.execute(query):
            pid = str(row["page_id"])
            page = pages_by_id.get(pid)
            if page is None:
                continue
            layer_id = str(row["layer_id"] or "default")
            if not self._is_layer_visible(layer_id, doc):
                continue

            has_sql_bbox = row["left"] is not None
            stroke: Optional[StrokeData] = None
            try:
                if row["ink_stroke_blob"] is not None:
                    stroke = decode_ink_stroke_blob(
                        blob=bytes(row["ink_stroke_blob"]),
                        page_id=pid,
                        fallback_id=str(row["id"]),
                        fallback_layer=layer_id,
                        fallback_time=int(row["creation_time"] or 0),
                        has_sql_bbox=has_sql_bbox,
                    )
                elif row["record_json"]:
                    stroke = decode_record_json_stroke(
                        record_json=str(row["record_json"]),
                        page_id=pid,
                        fallback_id=str(row["id"]),
                        fallback_layer=layer_id,
                        fallback_time=int(row["creation_time"] or 0),
                        has_sql_bbox=has_sql_bbox,
                    )
                elif row["ink_stroke_json"]:
                    stroke = decode_record_json_stroke(
                        record_json=str(row["ink_stroke_json"]),
                        page_id=pid,
                        fallback_id=str(row["id"]),
                        fallback_layer=layer_id,
                        fallback_time=int(row["creation_time"] or 0),
                        has_sql_bbox=has_sql_bbox,
                    )
            except Exception as exc:
                skipped += 1
                LOGGER.debug("Tracé ignoré (%s) : %s", row["id"], exc)
                continue

            if stroke is not None:
                page.strokes.append(stroke)

        if skipped:
            doc.warnings.append(f"{skipped} tracé(s) malformé(s) ignoré(s).")

    def _load_shapes(
        self,
        conn: sqlite3.Connection,
        pages_by_id: Dict[str, NotePage],
        doc: NoteinDocument,
    ) -> None:
        query = (
            "SELECT id, page_id, color, width, points, type, blend_mode, layer_id, "
            "tape_like, style, opacity_of_fill_color, creation_time "
            "FROM ShapeEntity ORDER BY creation_time ASC"
        )
        for row in conn.execute(query):
            pid = str(row["page_id"])
            page = pages_by_id.get(pid)
            if page is None:
                continue
            layer_id = str(row["layer_id"] or "default")
            if not self._is_layer_visible(layer_id, doc):
                continue

            raw_pts = _safe_json_loads(row["points"], [])
            pts: List[Tuple[float, float]] = []
            for pt in raw_pts:
                if isinstance(pt, dict) and "x" in pt and "y" in pt:
                    pts.append((float(pt["x"]), float(pt["y"])))
            if len(pts) < 2:
                continue

            rgba = argb32_to_rgba(int(row["color"]))
            fill_op = max(0.0, min(1.0, float(row["opacity_of_fill_color"] or 0) / 255.0))
            page.shapes.append(
                ShapeData(
                    shape_id=str(row["id"]),
                    page_id=pid,
                    layer_id=layer_id,
                    creation_time=int(row["creation_time"] or 0),
                    shape_type=int(row["type"] or 0),
                    rgba=rgba,
                    width=max(0.2, float(row["width"] or 2.0)),
                    points=pts,
                    style=int(row["style"] or 0),
                    blend_mode=int(row["blend_mode"] if row["blend_mode"] is not None else -1),
                    fill_opacity=fill_op,
                    tape_like=bool(row["tape_like"]),
                )
            )

    def _load_quotes(
        self,
        conn: sqlite3.Connection,
        pages_by_id: Dict[str, NotePage],
        doc: NoteinDocument,
    ) -> None:
        query = (
            "SELECT id, page_id, type, color, bg_color, underline_color, "
            "rect_list, text, layer_id "
            "FROM QuoteEntity ORDER BY creation_time ASC"
        )
        for row in conn.execute(query):
            pid = str(row["page_id"])
            page = pages_by_id.get(pid)
            if page is None:
                continue
            layer_id = str(row["layer_id"] or "none")
            if not self._is_layer_visible(layer_id, doc):
                continue

            raw_rects = _safe_json_loads(row["rect_list"], [])
            rects: List[Tuple[float, float, float, float]] = []
            for r in raw_rects:
                if isinstance(r, dict) and all(k in r for k in ("left", "top", "right", "bottom")):
                    left, top = float(r["left"]), float(r["top"])
                    right, bottom = float(r["right"]), float(r["bottom"])
                    if right > left and bottom > top:
                        rects.append((left, top, right, bottom))
            if not rects:
                continue

            bg_int = int(row["bg_color"] or 0)
            ul_int = int(row["underline_color"] or 0)
            page.quotes.append(
                QuoteData(
                    quote_id=str(row["id"]),
                    page_id=pid,
                    layer_id=layer_id,
                    quote_type=int(row["type"] or 0),
                    bg_rgba=argb32_to_rgba(bg_int) if bg_int != 0 else (0.0, 0.0, 0.0, 0.0),
                    underline_rgba=argb32_to_rgba(ul_int) if ul_int != 0 else (0.0, 0.0, 0.0, 0.0),
                    rects=rects,
                    text=str(row["text"] or ""),
                )
            )

    def _load_textboxes(
        self,
        conn: sqlite3.Connection,
        pages_by_id: Dict[str, NotePage],
        doc: NoteinDocument,
    ) -> None:
        query = (
            "SELECT id, page_id, text, text_size, background_color, "
            "default_text_color, layer_id, left, top, right, bottom "
            "FROM TextBoxEntity ORDER BY creation_time ASC"
        )
        for row in conn.execute(query):
            pid = str(row["page_id"])
            page = pages_by_id.get(pid)
            if page is None:
                continue
            layer_id = str(row["layer_id"] or "default")
            if not self._is_layer_visible(layer_id, doc):
                continue
            if not row["text"]:
                continue
            bounds = None
            if row["left"] is not None and row["right"] is not None:
                bounds = (
                    float(row["left"]),
                    float(row["top"]),
                    float(row["right"]),
                    float(row["bottom"]),
                )
            bg_int = int(row["background_color"] or 0)
            page.textboxes.append(
                TextBoxData(
                    box_id=str(row["id"]),
                    page_id=pid,
                    layer_id=layer_id,
                    text=str(row["text"]),
                    font_size=max(6.0, float(row["text_size"] or 24.0)),
                    text_rgba=argb32_to_rgba(int(row["default_text_color"] or -16777216)),
                    bg_rgba=argb32_to_rgba(bg_int) if bg_int != 0 else (0.0, 0.0, 0.0, 0.0),
                    bounds=bounds,
                )
            )


def _safe_json_loads(raw: Optional[str], default: Any) -> Any:
    if not raw:
        return default
    try:
        return json.loads(raw)
    except json.JSONDecodeError:
        return default


# =============================================================================
# Géométrie vectorielle des tracés (ruban à largeur variable)
# =============================================================================


def compute_fountain_radius(base_width: float, pressure: float) -> float:
    """
    Calcule le demi-diamètre du trait stylo-plume Notein à partir de la pression.
    Calibré empiriquement sur les boîtes englobantes SQLite :
      radius ≈ 0.42 * base_width * pressure (avec plancher fin pour p > 0.005).
    """
    if pressure <= 0.005:
        return 0.0
    factor = max(0.11, min(0.48, 0.42 * pressure))
    return base_width * factor


def split_active_segments(stroke: StrokeData) -> List[List[Tuple[float, float, float]]]:
    """
    Nettoie un tracé (déduplication, filtrage des queues de levée de stylet p <= 0.005,
    lissage léger de pression) et retourne une liste de sous-segments (x, y, radius).
    """
    pts = stroke.points
    if not pts:
        return []

    max_p = max(pt.pressure for pt in pts)

    # Si un tracé n'a qu'une pression quasi-nulle et aucune bbox SQLite,
    # il s'agit d'un contact fantôme invisible dans Notein.
    if stroke.is_pressure_sensitive and max_p <= 0.005:
        if not stroke.has_sql_bbox:
            return []
        # Tracé au doigt sans capteur de pression : largeur constante modérée
        const_r = stroke.base_width * 0.24
        return [[(pt.x, pt.y, const_r) for pt in pts]]

    # Découpage aux points de levée (p <= 0.005) pour les stylos sensibles à la pression
    raw_groups: List[List[StrokePoint]] = []
    current: List[StrokePoint] = []
    for pt in pts:
        if stroke.is_pressure_sensitive and pt.pressure <= 0.005:
            if current:
                raw_groups.append(current)
                current = []
        else:
            current.append(pt)
    if current:
        raw_groups.append(current)

    segments: List[List[Tuple[float, float, float]]] = []
    for grp in raw_groups:
        # Déduplication des points quasi-identiques (ex. début de tracé stationnaire)
        dedup: List[StrokePoint] = [grp[0]]
        for pt in grp[1:]:
            prev = dedup[-1]
            if math.hypot(pt.x - prev.x, pt.y - prev.y) >= 0.15:
                dedup.append(pt)
            elif pt.pressure > prev.pressure:
                dedup[-1] = pt

        # Lissage simple des pressions (moyenne glissante sur 3 points)
        n = len(dedup)
        smoothed_p: List[float] = []
        for i in range(n):
            lo = max(0, i - 1)
            hi = min(n, i + 2)
            smoothed_p.append(sum(dedup[j].pressure for j in range(lo, hi)) / (hi - lo))

        seg: List[Tuple[float, float, float]] = []
        for i, pt in enumerate(dedup):
            if stroke.is_pressure_sensitive:
                r = compute_fountain_radius(stroke.base_width, smoothed_p[i])
            else:
                r = stroke.base_width * 0.5
            seg.append((pt.x, pt.y, max(0.08, r)))
        if seg:
            segments.append(seg)

    return segments


def build_ribbon_polygon(
    points_xyr: Sequence[Tuple[float, float, float]],
    cap_steps: int = 4,
) -> List[Tuple[float, float]]:
    """
    Construit le contour polygonal fermé (gauche aller + embout + droite retour + embout)
    d'un tracé à largeur variable. Retourne une liste de sommets (x, y).
    """
    n = len(points_xyr)
    if n == 0:
        return []

    if n == 1:
        cx, cy, r = points_xyr[0]
        steps = max(8, cap_steps * 2)
        return [
            (
                cx + r * math.cos(2.0 * math.pi * k / steps),
                cy + r * math.sin(2.0 * math.pi * k / steps),
            )
            for k in range(steps)
        ]

    # Tangentes unitaires à chaque sommet (moyenne des directions entrante et sortante)
    tangents: List[Tuple[float, float]] = []
    for i in range(n):
        if i == 0:
            dx = points_xyr[1][0] - points_xyr[0][0]
            dy = points_xyr[1][1] - points_xyr[0][1]
        elif i == n - 1:
            dx = points_xyr[-1][0] - points_xyr[-2][0]
            dy = points_xyr[-1][1] - points_xyr[-2][1]
        else:
            dx1 = points_xyr[i][0] - points_xyr[i - 1][0]
            dy1 = points_xyr[i][1] - points_xyr[i - 1][1]
            l1 = math.hypot(dx1, dy1)
            dx2 = points_xyr[i + 1][0] - points_xyr[i][0]
            dy2 = points_xyr[i + 1][1] - points_xyr[i][1]
            l2 = math.hypot(dx2, dy2)
            if l1 > 1e-9 and l2 > 1e-9:
                dx = dx1 / l1 + dx2 / l2
                dy = dy1 / l1 + dy2 / l2
            elif l2 > 1e-9:
                dx, dy = dx2, dy2
            else:
                dx, dy = dx1, dy1

        norm = math.hypot(dx, dy)
        if norm < 1e-9:
            # Angle à 180° : repli sur la direction du segment précédent
            dx = points_xyr[i][0] - points_xyr[i - 1][0] if i > 0 else 1.0
            dy = points_xyr[i][1] - points_xyr[i - 1][1] if i > 0 else 0.0
            norm = math.hypot(dx, dy) or 1.0
        tangents.append((dx / norm, dy / norm))

    left_edge: List[Tuple[float, float]] = []
    right_edge: List[Tuple[float, float]] = []
    for (x, y, r), (tx, ty) in zip(points_xyr, tangents):
        nx, ny = -ty, tx
        left_edge.append((x + nx * r, y + ny * r))
        right_edge.append((x - nx * r, y - ny * r))

    # Embout semi-circulaire de fin
    ex, ey, er = points_xyr[-1]
    etx, ety = tangents[-1]
    end_angle = math.atan2(etx, -ety)  # Angle du vecteur normal gauche (-ty, tx)
    end_cap: List[Tuple[float, float]] = []
    for k in range(1, cap_steps):
        ang = end_angle - math.pi * k / cap_steps
        end_cap.append((ex + er * math.cos(ang), ey + er * math.sin(ang)))

    # Embout semi-circulaire de début
    sx, sy, sr = points_xyr[0]
    stx, sty = tangents[0]
    start_angle = math.atan2(-stx, sty)  # Angle du vecteur normal droit (ty, -tx)
    start_cap: List[Tuple[float, float]] = []
    for k in range(1, cap_steps):
        ang = start_angle - math.pi * k / cap_steps
        start_cap.append((sx + sr * math.cos(ang), sy + sr * math.sin(ang)))

    return left_edge + end_cap + list(reversed(right_edge)) + start_cap


# =============================================================================
# Générateur PDF principal (PyMuPDF) + Repli vectoriel pur Python
# =============================================================================


class PdfBuilder:
    """Reconstitue ou extrait un document PDF lisible depuis un NoteinDocument."""

    def __init__(self, raw_only: bool = False, render_background: bool = True) -> None:
        self.raw_only = raw_only
        self.render_background = render_background

    def build(self, doc: NoteinDocument, output_path: Path) -> str:
        """
        Génère le PDF final dans output_path.
        Retourne une chaîne synthétique décrivant le mode utilisé.
        """
        output_path.parent.mkdir(parents=True, exist_ok=True)

        # Cas 1 : Extraction directe demandée (--raw-only) et PDF incorporé présent
        if self.raw_only and doc.embedded_pdf_bytes is not None:
            output_path.write_bytes(doc.embedded_pdf_bytes)
            return "extraction directe du PDF incorporé (--raw-only)"

        # Cas 2 : PDF incorporé présent
        if doc.embedded_pdf_bytes is not None:
            return self._build_from_embedded_pdf(doc, output_path)

        # Cas 3 : Carnet manuscrit pur (sans PDF incorporé)
        if not doc.pages:
            raise PdfGenerationError(
                "Aucune page exploitable trouvée dans la base SQLite et aucun PDF incorporé."
            )

        if pymupdf is not None:
            self._build_pure_notes_pymupdf(doc, output_path)
            return f"reconstruction vectorielle PyMuPDF ({len(doc.pages)} pages)"

        self._build_pure_notes_stdlib(doc, output_path)
        return f"reconstruction vectorielle pur Python ({len(doc.pages)} pages)"

    # -------------------------------------------------------------------------
    # Cas 2 : PDF incorporé (direct ou enrichi d'annotations / pages insérées)
    # -------------------------------------------------------------------------

    def _build_from_embedded_pdf(self, doc: NoteinDocument, output_path: Path) -> str:
        assert doc.embedded_pdf_bytes is not None

        if pymupdf is None:
            # Repli sans PyMuPDF : extraction directe du PDF original
            output_path.write_bytes(doc.embedded_pdf_bytes)
            if any(
                p.strokes or p.shapes or p.quotes or p.pdf_page_num is None
                for p in doc.pages
            ):
                doc.warnings.append(
                    "PyMuPDF n'est pas installé : extraction du PDF d'origine sans les "
                    "annotations Notein. Installez 'pymupdf' pour fusionner les annotations."
                )
            return "extraction directe du PDF incorporé (sans PyMuPDF)"

        try:
            src_pdf = pymupdf.open(stream=doc.embedded_pdf_bytes, filetype="pdf")
        except Exception as exc:
            raise PdfGenerationError(f"PDF incorporé illisible par PyMuPDF : {exc}") from exc

        try:
            src_count = len(src_pdf)
            # Si le document n'a subi aucune modification dans Notein, on écrit les octets
            # d'origine tels quels pour une préservation 100 % sans perte.
            if not doc.pages or not doc.has_visual_modifications_over_pdf(src_count):
                output_path.write_bytes(doc.embedded_pdf_bytes)
                return f"extraction directe sans perte du PDF original ({src_count} pages)"

            # Détermine une échelle de référence (pt/px) à partir des pages PDF du document
            # afin que les pages manuscrites insérées (ex. papier ligné) s'alignent en largeur.
            ref_scale = self._compute_reference_pdf_scale(doc, src_pdf)

            out_pdf = pymupdf.open()
            src_to_out_page: Dict[int, int] = {}

            # Regroupe les plages consécutives de pages PDF source afin d'éviter la
            # duplication des polices embarquées lors de multiples appels insert_pdf().
            idx = 0
            total_pages = len(doc.pages)
            while idx < total_pages:
                page = doc.pages[idx]
                if (
                    page.pdf_page_num is not None
                    and 0 <= page.pdf_page_num < src_count
                ):
                    run_start_idx = idx
                    run_end_idx = idx
                    while (
                        run_end_idx + 1 < total_pages
                        and doc.pages[run_end_idx + 1].pdf_page_num
                        == doc.pages[run_end_idx].pdf_page_num + 1
                        and doc.pages[run_end_idx + 1].pdf_page_num < src_count
                    ):
                        run_end_idx += 1

                    from_p = doc.pages[run_start_idx].pdf_page_num
                    to_p = doc.pages[run_end_idx].pdf_page_num
                    assert from_p is not None and to_p is not None
                    out_start = len(out_pdf)
                    out_pdf.insert_pdf(src_pdf, from_page=from_p, to_page=to_p)

                    for offset, p_idx in enumerate(range(run_start_idx, run_end_idx + 1)):
                        cur_page = doc.pages[p_idx]
                        pdf_page = out_pdf[out_start + offset]
                        assert cur_page.pdf_page_num is not None
                        src_to_out_page.setdefault(
                            cur_page.pdf_page_num + 1, out_start + offset + 1
                        )
                        if cur_page.rotation_quarter_turns % 4 != 0:
                            pdf_page.set_rotation(
                                (pdf_page.rotation + cur_page.rotation_quarter_turns * 90) % 360
                            )
                        self._overlay_page_content_pymupdf(
                            pdf_page=pdf_page,
                            page=cur_page,
                            is_pdf_backed=True,
                        )
                    idx = run_end_idx + 1
                else:
                    # Page de note insérée (LambdaPaperTheme, ex. page lignée ou quadrillée)
                    scale = ref_scale if page.paper_spec_name == "PDF" else STANDARD_PX_TO_PT
                    pw = page.width * scale
                    ph = page.height * scale
                    pdf_page = out_pdf.new_page(width=pw, height=ph)
                    self._overlay_page_content_pymupdf(
                        pdf_page=pdf_page,
                        page=page,
                        is_pdf_backed=False,
                    )
                    idx += 1

            # Réaffecte le sommaire (TOC) du PDF source si présent
            self._transfer_toc(src_pdf, out_pdf, src_to_out_page)
            self._set_pdf_metadata(out_pdf, doc)
            out_pdf.save(str(output_path), deflate=True, garbage=4)
            out_pdf.close()

            n_strokes = sum(len(p.strokes) for p in doc.pages)
            n_quotes = sum(len(p.quotes) for p in doc.pages)
            n_inserted = sum(1 for p in doc.pages if p.pdf_page_num is None)
            return (
                f"PDF enrichi ({len(doc.pages)} pages dont {n_inserted} insérée(s), "
                f"{n_quotes} surlignage(s), {n_strokes} tracé(s))"
            )
        finally:
            src_pdf.close()

    @staticmethod
    def _compute_reference_pdf_scale(doc: NoteinDocument, src_pdf: Any) -> float:
        for page in doc.pages:
            if page.pdf_page_num is not None and 0 <= page.pdf_page_num < len(src_pdf):
                rect = src_pdf[page.pdf_page_num].rect
                if page.width > 0:
                    return rect.width / page.width
        return STANDARD_PX_TO_PT

    @staticmethod
    def _transfer_toc(
        src_pdf: Any, out_pdf: Any, src_to_out_page: Dict[int, int]
    ) -> None:
        try:
            toc = src_pdf.get_toc(simple=True)
            if not toc:
                return
            remapped = []
            for level, title, src_pno in toc:
                if src_pno in src_to_out_page:
                    remapped.append([level, title, src_to_out_page[src_pno]])
            if remapped:
                out_pdf.set_toc(remapped)
        except Exception:
            pass

    @staticmethod
    def _set_pdf_metadata(pdf_doc: Any, doc: NoteinDocument) -> None:
        meta = dict(pdf_doc.metadata or {})
        if doc.title and not meta.get("title"):
            meta["title"] = doc.title
        meta["creator"] = "Notein .dbfile PDF Extractor"
        try:
            pdf_doc.set_metadata(meta)
        except Exception:
            pass

    # -------------------------------------------------------------------------
    # Cas 3A : Carnet manuscrit pur via PyMuPDF
    # -------------------------------------------------------------------------

    def _build_pure_notes_pymupdf(self, doc: NoteinDocument, output_path: Path) -> None:
        out_pdf = pymupdf.open()
        try:
            for page in doc.pages:
                pw = (page.width + page.padding[0] + page.padding[2]) * STANDARD_PX_TO_PT
                ph = (page.height + page.padding[1] + page.padding[3]) * STANDARD_PX_TO_PT
                pdf_page = out_pdf.new_page(width=pw, height=ph)
                self._overlay_page_content_pymupdf(
                    pdf_page=pdf_page,
                    page=page,
                    is_pdf_backed=False,
                )
                if page.rotation_quarter_turns % 4 != 0:
                    pdf_page.set_rotation((page.rotation_quarter_turns * 90) % 360)

            self._set_pdf_metadata(out_pdf, doc)
            out_pdf.save(str(output_path), deflate=True, garbage=3)
        finally:
            out_pdf.close()

    # -------------------------------------------------------------------------
    # Rendu d'une page avec PyMuPDF (fond, grille, surlignages, formes, tracés)
    # -------------------------------------------------------------------------

    def _overlay_page_content_pymupdf(
        self, pdf_page: Any, page: NotePage, is_pdf_backed: bool
    ) -> None:
        rect = pdf_page.rect
        total_nw = page.width + page.padding[0] + page.padding[2]
        total_nh = page.height + page.padding[1] + page.padding[3]
        sx = rect.width / total_nw if total_nw > 0 else STANDARD_PX_TO_PT
        sy = rect.height / total_nh if total_nh > 0 else STANDARD_PX_TO_PT
        ox = page.padding[0] * sx
        oy = page.padding[1] * sy
        s_avg = 0.5 * (sx + sy)

        # 1. Fond de papier + motif (quadrillage / lignes / points) pour pages non-PDF
        if not is_pdf_backed and self.render_background:
            self._draw_paper_background_pymupdf(pdf_page, page, sx, sy, ox, oy)

        # 2. Surlignages / soulignements PDF (QuoteEntity)
        # Utilise les annotations PDF natives Highlight (mode Multiply intégré, texte net).
        for quote in page.quotes:
            self._draw_quote_pymupdf(pdf_page, quote, sx, sy, ox, oy)

        # 3. Tracés surligneurs (dessinés avant l'encre noire pour la lisibilité)
        shape = pdf_page.new_shape()
        drawn_anything = False

        for stroke in page.strokes:
            if stroke.is_highlighter:
                if self._draw_stroke_pymupdf(shape, stroke, sx, sy, ox, oy, s_avg):
                    drawn_anything = True

        # 4. Formes géométriques (ShapeEntity)
        for sh in page.shapes:
            if self._draw_shape_pymupdf(shape, sh, sx, sy, ox, oy, s_avg):
                drawn_anything = True

        # 5. Tracés d'encre principaux (stylo-plume, bille, crayon)
        for stroke in page.strokes:
            if not stroke.is_highlighter:
                if self._draw_stroke_pymupdf(shape, stroke, sx, sy, ox, oy, s_avg):
                    drawn_anything = True

        if drawn_anything:
            shape.commit(overlay=True)

        # 6. Zones de texte (TextBoxEntity) si présentes
        for tb in page.textboxes:
            self._draw_textbox_pymupdf(pdf_page, tb, sx, sy, ox, oy, s_avg)

    def _draw_paper_background_pymupdf(
        self,
        pdf_page: Any,
        page: NotePage,
        sx: float,
        sy: float,
        ox: float,
        oy: float,
    ) -> None:
        bg_shape = pdf_page.new_shape()
        r, g, b, a = page.bg_rgba
        if a > 0.01 and (r < 0.999 or g < 0.999 or b < 0.999):
            bg_shape.draw_rect(pdf_page.rect)
            bg_shape.finish(color=None, fill=(r, g, b), fill_opacity=a)

        style_name = page.paper_style_type.rsplit(".", 1)[-1]
        params = page.paper_style_params
        space = float(params.get("requiredItemSpace") or 0.0)
        if space > 1.0:
            left_pad = float(params.get("leftPadding") or 0.0)
            right_pad = float(params.get("rightPadding") or 0.0)
            top_pad = float(params.get("topPadding") or 0.0)
            bottom_pad = float(params.get("bottomPadding") or 0.0)
            fg_alpha = float(params.get("foregroundAlpha", 1.0))

            x0 = left_pad
            x1 = max(x0, page.width - right_pad)
            y0 = top_pad
            y1 = max(y0, page.height - bottom_pad)

            # Couleur discrète adaptée au fond (gris-brun léger sur crème, gris clair sur blanc)
            line_rgb = (0.80, 0.81, 0.83) if r + g + b > 1.5 else (0.35, 0.35, 0.38)
            line_opacity = max(0.25, min(0.85, 0.70 * fg_alpha))
            line_width = 0.45

            if "Square" in style_name or "Grid" in style_name:
                # Lignes verticales
                x = x0
                while x <= x1 + 0.5:
                    bg_shape.draw_line(
                        pymupdf.Point(ox + x * sx, oy + y0 * sy),
                        pymupdf.Point(ox + x * sx, oy + y1 * sy),
                    )
                    x += space
                # Lignes horizontales
                y = y0
                while y <= y1 + 0.5:
                    bg_shape.draw_line(
                        pymupdf.Point(ox + x0 * sx, oy + y * sy),
                        pymupdf.Point(ox + x1 * sx, oy + y * sy),
                    )
                    y += space
                bg_shape.finish(
                    color=line_rgb,
                    width=line_width,
                    stroke_opacity=line_opacity,
                )
            elif "Line" in style_name:
                y = y0
                while y <= y1 + 0.5:
                    bg_shape.draw_line(
                        pymupdf.Point(ox + x0 * sx, oy + y * sy),
                        pymupdf.Point(ox + x1 * sx, oy + y * sy),
                    )
                    y += space
                bg_shape.finish(
                    color=line_rgb,
                    width=line_width,
                    stroke_opacity=line_opacity,
                )
            elif "Dot" in style_name:
                y = y0
                while y <= y1 + 0.5:
                    x = x0
                    while x <= x1 + 0.5:
                        bg_shape.draw_circle(
                            pymupdf.Point(ox + x * sx, oy + y * sy), 0.65
                        )
                        x += space
                    y += space
                bg_shape.finish(
                    color=None,
                    fill=line_rgb,
                    fill_opacity=line_opacity,
                )

        bg_shape.commit(overlay=False)

    @staticmethod
    def _draw_quote_pymupdf(
        pdf_page: Any,
        quote: QuoteData,
        sx: float,
        sy: float,
        ox: float,
        oy: float,
    ) -> None:
        mapped_rects = [
            pymupdf.Rect(ox + l * sx, oy + t * sy, ox + r * sx, oy + b * sy)
            for (l, t, r, b) in quote.rects
        ]
        if not mapped_rects:
            return

        br, bg, bb, ba = quote.bg_rgba
        if ba > 0.01:
            try:
                quads = [rc.quad for rc in mapped_rects]
                annot = pdf_page.add_highlight_annot(quads)
                annot.set_colors(stroke=(br, bg, bb))
                annot.set_opacity(min(0.85, ba))
                if quote.text:
                    annot.set_info(content=quote.text.strip())
                annot.update()
            except Exception:
                # Repli vectoriel translucide si l'annotation échoue
                sh = pdf_page.new_shape()
                for rc in mapped_rects:
                    sh.draw_rect(rc)
                sh.finish(color=None, fill=(br, bg, bb), fill_opacity=0.35)
                sh.commit(overlay=True)

        ur, ug, ub, ua = quote.underline_rgba
        if ua > 0.01:
            sh = pdf_page.new_shape()
            for rc in mapped_rects:
                sh.draw_line(
                    pymupdf.Point(rc.x0, rc.y1),
                    pymupdf.Point(rc.x1, rc.y1),
                )
            sh.finish(color=(ur, ug, ub), width=1.1, stroke_opacity=ua)
            sh.commit(overlay=True)

    @staticmethod
    def _draw_stroke_pymupdf(
        shape: Any,
        stroke: StrokeData,
        sx: float,
        sy: float,
        ox: float,
        oy: float,
        s_avg: float,
    ) -> bool:
        segments = split_active_segments(stroke)
        if not segments:
            return False

        r, g, b, a = stroke.rgba
        if a <= 0.01:
            return False

        # Cas surligneur ou trait uniforme : polyligne arrondie translucide
        if stroke.is_highlighter or not stroke.is_pressure_sensitive:
            opacity = min(a, 0.42) if stroke.is_highlighter else a
            width_pt = max(0.35, stroke.base_width * s_avg)
            for seg in segments:
                pts = [pymupdf.Point(ox + x * sx, oy + y * sy) for x, y, _ in seg]
                if len(pts) == 1:
                    shape.draw_circle(pts[0], width_pt * 0.5)
                    shape.finish(color=None, fill=(r, g, b), fill_opacity=opacity)
                else:
                    shape.draw_polyline(pts)
                    shape.finish(
                        color=(r, g, b),
                        width=width_pt,
                        lineCap=1,
                        lineJoin=1,
                        closePath=False,
                        stroke_opacity=opacity,
                    )
            return True

        # Cas stylo-plume sensible à la pression : polygone vectoriel à largeur variable
        drew = False
        for seg in segments:
            scaled = [(ox + x * sx, oy + y * sy, max(0.12, rad * s_avg)) for x, y, rad in seg]
            poly = build_ribbon_polygon(scaled, cap_steps=4)
            if len(poly) < 3:
                continue
            pts = [pymupdf.Point(px, py) for px, py in poly]
            shape.draw_polyline(pts)
            shape.finish(
                color=None,
                fill=(r, g, b),
                fill_opacity=a,
                closePath=True,
            )
            drew = True
        return drew

    @staticmethod
    def _draw_shape_pymupdf(
        shape: Any,
        sh: ShapeData,
        sx: float,
        sy: float,
        ox: float,
        oy: float,
        s_avg: float,
    ) -> bool:
        pts = [pymupdf.Point(ox + x * sx, oy + y * sy) for x, y in sh.points]
        if len(pts) < 2:
            return False

        r, g, b, a = sh.rgba
        width_pt = max(0.3, sh.width * s_avg)
        dashes = "[4 3] 0" if sh.style == 1 else ("[1.5 2.5] 0" if sh.style == 2 else None)
        is_closed = len(pts) >= 3 and sh.shape_type not in (7, 8)
        fill_rgb = (r, g, b) if (is_closed and sh.fill_opacity > 0.01) else None

        if len(pts) == 2:
            shape.draw_line(pts[0], pts[1])
            shape.finish(
                color=(r, g, b),
                width=width_pt,
                lineCap=1,
                dashes=dashes,
                closePath=False,
                stroke_opacity=a,
            )
        else:
            shape.draw_polyline(pts)
            shape.finish(
                color=(r, g, b),
                fill=fill_rgb,
                width=width_pt,
                lineCap=1,
                lineJoin=1,
                dashes=dashes,
                closePath=is_closed,
                stroke_opacity=a,
                fill_opacity=sh.fill_opacity,
            )
        return True

    @staticmethod
    def _draw_textbox_pymupdf(
        pdf_page: Any,
        tb: TextBoxData,
        sx: float,
        sy: float,
        ox: float,
        oy: float,
        s_avg: float,
    ) -> None:
        if not tb.bounds:
            return
        l, t, r, b = tb.bounds
        rect = pymupdf.Rect(ox + l * sx, oy + t * sy, ox + r * sx, oy + b * sy)
        if tb.bg_rgba[3] > 0.01:
            sh = pdf_page.new_shape()
            sh.draw_rect(rect)
            sh.finish(
                color=None,
                fill=tb.bg_rgba[:3],
                fill_opacity=tb.bg_rgba[3],
            )
            sh.commit(overlay=True)
        pdf_page.insert_textbox(
            rect,
            tb.text,
            fontsize=max(5.0, tb.font_size * s_avg),
            color=tb.text_rgba[:3],
        )

    # -------------------------------------------------------------------------
    # Cas 3B : Générateur PDF vectoriel pur Python (repli zéro dépendance)
    # -------------------------------------------------------------------------

    def _build_pure_notes_stdlib(self, doc: NoteinDocument, output_path: Path) -> None:
        """
        Génère un document PDF 1.4 vectoriel valide sans aucune bibliothèque externe
        (uniquement la bibliothèque standard Python + zlib).
        """
        objects: List[bytes] = []

        def add_obj(body: bytes) -> int:
            objects.append(body)
            return len(objects)  # Numéro d'objet PDF 1-indexé

        # Réserve les emplacements pour Catalog (1) et Pages (2)
        add_obj(b"")  # 1: Catalog
        add_obj(b"")  # 2: Pages

        page_obj_ids: List[int] = []
        for page in doc.pages:
            pw = (page.width + page.padding[0] + page.padding[2]) * STANDARD_PX_TO_PT
            ph = (page.height + page.padding[1] + page.padding[3]) * STANDARD_PX_TO_PT
            stream_data = self._render_page_pdf_stream_stdlib(page, pw, ph)
            compressed = zlib.compress(stream_data, level=6)
            content_id = add_obj(
                f"<< /Length {len(compressed)} /Filter /FlateDecode >>\nstream\n".encode("ascii")
                + compressed
                + b"\nendstream"
            )
            rot = (page.rotation_quarter_turns * 90) % 360
            rot_part = f" /Rotate {rot}" if rot else ""
            page_id = add_obj(
                (
                    f"<< /Type /Page /Parent 2 0 R "
                    f"/MediaBox [0 0 {pw:.2f} {ph:.2f}]{rot_part} "
                    f"/Contents {content_id} 0 R /Resources << >> >>"
                ).encode("ascii")
            )
            page_obj_ids.append(page_id)

        kids_str = " ".join(f"{pid} 0 R" for pid in page_obj_ids)
        objects[0] = b"<< /Type /Catalog /Pages 2 0 R >>"
        objects[1] = (
            f"<< /Type /Pages /Kids [{kids_str}] /Count {len(page_obj_ids)} >>"
        ).encode("ascii")

        # Assemblage du fichier PDF + table xref
        chunks: List[bytes] = [b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n"]
        offsets: List[int] = [0]
        cursor = len(chunks[0])
        for idx, body in enumerate(objects, start=1):
            offsets.append(cursor)
            entry = f"{idx} 0 obj\n".encode("ascii") + body + b"\nendobj\n"
            chunks.append(entry)
            cursor += len(entry)

        xref_offset = cursor
        xref_lines = [f"xref\n0 {len(objects) + 1}\n", "0000000000 65535 f \n"]
        for off in offsets[1:]:
            xref_lines.append(f"{off:010d} 00000 n \n")
        trailer = (
            f"trailer\n<< /Size {len(objects) + 1} /Root 1 0 R >>\n"
            f"startxref\n{xref_offset}\n%%EOF\n"
        )
        chunks.append("".join(xref_lines).encode("ascii"))
        chunks.append(trailer.encode("ascii"))
        output_path.write_bytes(b"".join(chunks))

    def _render_page_pdf_stream_stdlib(
        self, page: NotePage, pw: float, ph: float
    ) -> bytes:
        """Génère les opérateurs graphiques PDF natifs pour une page manuscrite."""
        cmds: List[str] = ["1 J 1 j"]  # Extrémités et jointures arrondies
        s = STANDARD_PX_TO_PT
        ox = page.padding[0] * s
        oy = page.padding[1] * s

        def to_pdf(x: float, y: float) -> Tuple[float, float]:
            # En PDF natif, l'origine est en bas à gauche (inversion de Y)
            return (ox + x * s, ph - (oy + y * s))

        # Fond et quadrillage / lignes
        if self.render_background:
            r, g, b, a = page.bg_rgba
            if a > 0.01 and (r < 0.999 or g < 0.999 or b < 0.999):
                cmds.append(f"{r:.3f} {g:.3f} {b:.3f} rg 0 0 {pw:.2f} {ph:.2f} re f")

            style_name = page.paper_style_type.rsplit(".", 1)[-1]
            params = page.paper_style_params
            space = float(params.get("requiredItemSpace") or 0.0)
            if space > 1.0:
                x0 = float(params.get("leftPadding") or 0.0)
                x1 = max(x0, page.width - float(params.get("rightPadding") or 0.0))
                y0 = float(params.get("topPadding") or 0.0)
                y1 = max(y0, page.height - float(params.get("bottomPadding") or 0.0))
                cmds.append("0.82 0.83 0.85 RG 0.45 w")
                if "Square" in style_name or "Grid" in style_name:
                    x = x0
                    while x <= x1 + 0.5:
                        px0, py0 = to_pdf(x, y0)
                        px1, py1 = to_pdf(x, y1)
                        cmds.append(f"{px0:.2f} {py0:.2f} m {px1:.2f} {py1:.2f} l S")
                        x += space
                if "Square" in style_name or "Grid" in style_name or "Line" in style_name:
                    y = y0
                    while y <= y1 + 0.5:
                        px0, py0 = to_pdf(x0, y)
                        px1, py1 = to_pdf(x1, y)
                        cmds.append(f"{px0:.2f} {py0:.2f} m {px1:.2f} {py1:.2f} l S")
                        y += space

        # Formes géométriques
        for sh in page.shapes:
            if len(sh.points) < 2:
                continue
            r, g, b, _ = sh.rgba
            cmds.append(f"{r:.3f} {g:.3f} {b:.3f} RG {max(0.3, sh.width * s):.2f} w")
            px0, py0 = to_pdf(*sh.points[0])
            seg_ops = [f"{px0:.2f} {py0:.2f} m"]
            for pt in sh.points[1:]:
                px, py = to_pdf(*pt)
                seg_ops.append(f"{px:.2f} {py:.2f} l")
            seg_ops.append("S")
            cmds.append(" ".join(seg_ops))

        # Tracés vectoriels
        for stroke in page.strokes:
            segments = split_active_segments(stroke)
            if not segments:
                continue
            r, g, b, a = stroke.rgba
            if a <= 0.01:
                continue
            cmds.append(f"{r:.3f} {g:.3f} {b:.3f} rg")
            for seg in segments:
                scaled = [(ox + x * s, ph - (oy + y * s), max(0.12, rad * s)) for x, y, rad in seg]
                poly = build_ribbon_polygon(scaled, cap_steps=3)
                if len(poly) < 3:
                    continue
                ops = [f"{poly[0][0]:.2f} {poly[0][1]:.2f} m"]
                for px, py in poly[1:]:
                    ops.append(f"{px:.2f} {py:.2f} l")
                ops.append("f")
                cmds.append(" ".join(ops))

        return "\n".join(cmds).encode("ascii")


# =============================================================================
# Utilitaires CLI, collecte des fichiers et orchestration
# =============================================================================


def sanitize_filename(name: str, fallback: str = "notein_document") -> str:
    """Nettoie un titre pour produire un nom de fichier valide sous Windows et POSIX."""
    cleaned = re.sub(r'[<>:"/\\|?*\x00-\x1f]', "_", name).strip(" .")
    return cleaned or fallback


def collect_input_files(input_path: Path, recursive: bool = False) -> List[Path]:
    """
    Collecte les fichiers candidats à partir d'un fichier unique ou d'un dossier.
    Accepte à la fois les fichiers avec extension .dbfile et les sauvegardes Notein
    sans extension (telles qu'exportées depuis Android / Google Drive).
    """
    if not input_path.exists():
        raise FileNotFoundError(f"Chemin d'entrée introuvable : {input_path}")

    if input_path.is_file():
        return [input_path]

    if not input_path.is_dir():
        raise ValueError(f"Chemin d'entrée non supporté : {input_path}")

    iterator: Iterable[Path] = (
        input_path.rglob("*") if recursive else input_path.iterdir()
    )
    candidates: List[Path] = []
    for item in sorted(iterator):
        if not item.is_file():
            continue
        suffix = item.suffix.lower()
        if suffix == ".dbfile" or suffix == "":
            candidates.append(item)
        elif suffix not in IGNORED_DIR_EXTENSIONS:
            # Vérifie par signature magique ZIP pour les noms contenant un point (ex. v1.2)
            try:
                with item.open("rb") as fh:
                    if fh.read(4) == ZIP_MAGIC:
                        candidates.append(item)
            except OSError:
                continue
    return candidates


def resolve_output_path(
    doc: NoteinDocument, output_dir: Path, used_paths: set
) -> Path:
    """Calcule un chemin de sortie .pdf unique sans écraser un autre document du lot."""
    base_name = sanitize_filename(doc.title, fallback=sanitize_filename(doc.source_path.stem))
    candidate = output_dir / f"{base_name}.pdf"
    if candidate not in used_paths:
        used_paths.add(candidate)
        return candidate

    short_id = doc.note_id[:8] if doc.note_id else "dup"
    candidate = output_dir / f"{base_name}_{short_id}.pdf"
    counter = 2
    while candidate in used_paths:
        candidate = output_dir / f"{base_name}_{short_id}_{counter}.pdf"
        counter += 1
    used_paths.add(candidate)
    return candidate


def process_path(
    input_path: Path,
    output_dir: Path,
    raw_only: bool = False,
    render_background: bool = True,
    recursive: bool = False,
) -> Tuple[int, int]:
    """
    Traite un fichier .dbfile ou un dossier complet.
    Retourne le couple (nb_succès, nb_erreurs).
    """
    files = collect_input_files(input_path, recursive=recursive)
    if not files:
        LOGGER.warning("Aucun fichier .dbfile candidat trouvé dans : %s", input_path)
        return 0, 0

    output_dir.mkdir(parents=True, exist_ok=True)
    parser = NoteinParser()
    builder = PdfBuilder(raw_only=raw_only, render_background=render_background)
    used_outputs: set = set()

    success_count = 0
    error_count = 0

    for file_path in files:
        LOGGER.info("Traitement de : %s", file_path.name)
        try:
            doc = parser.parse(file_path)
            out_path = resolve_output_path(doc, output_dir, used_outputs)
            mode_desc = builder.build(doc, out_path)
            for warn in doc.warnings:
                LOGGER.warning("  [Avertissement] %s", warn)
            out_size_kb = out_path.stat().st_size / 1024.0
            LOGGER.info(
                "  [OK] -> %s (%.1f Ko) | %s",
                out_path,
                out_size_kb,
                mode_desc,
            )
            success_count += 1
        except NoteinExtractionError as exc:
            LOGGER.error("  [ERREUR] %s : %s", file_path.name, exc)
            error_count += 1
        except Exception as exc:
            LOGGER.exception("  [ERREUR INATTENDUE] %s : %s", file_path.name, exc)
            error_count += 1

    return success_count, error_count


def build_arg_parser() -> argparse.ArgumentParser:
    default_output = Path(__file__).resolve().parent / "output"
    parser = argparse.ArgumentParser(
        description=(
            "Extrait ou reconstruit des documents PDF lisibles à partir de fichiers "
            "Notein (.dbfile / application/vnd.notein-apps.dbfile)."
        )
    )
    parser.add_argument(
        "input",
        type=Path,
        help="Chemin vers un fichier .dbfile unique ou un dossier contenant des fichiers .dbfile.",
    )
    parser.add_argument(
        "-o",
        "--output",
        type=Path,
        default=default_output,
        help=f"Dossier de sortie des PDF générés (par défaut : {default_output}).",
    )
    parser.add_argument(
        "--raw-only",
        action="store_true",
        help=(
            "Si un PDF original est incorporé dans l'archive, l'extrait tel quel sans "
            "appliquer les annotations, surlignages ni pages insérées de Notein."
        ),
    )
    parser.add_argument(
        "--no-background",
        action="store_true",
        help="N'affiche pas la couleur de fond ni le quadrillage/lignage des pages manuscrites.",
    )
    parser.add_argument(
        "-r",
        "--recursive",
        action="store_true",
        help="Parcourt récursivement les sous-dossiers si l'entrée est un répertoire.",
    )
    parser.add_argument(
        "-v",
        "--verbose",
        action="store_true",
        help="Active les journaux de débogage détaillés.",
    )
    return parser


def main(argv: Optional[Sequence[str]] = None) -> int:
    arg_parser = build_arg_parser()
    args = arg_parser.parse_args(argv)

    logging.basicConfig(
        level=logging.DEBUG if args.verbose else logging.INFO,
        format="%(levelname)s: %(message)s",
    )

    try:
        ok, err = process_path(
            input_path=args.input,
            output_dir=args.output,
            raw_only=args.raw_only,
            render_background=not args.no_background,
            recursive=args.recursive,
        )
    except (FileNotFoundError, ValueError) as exc:
        LOGGER.error("%s", exc)
        return 2

    LOGGER.info("Terminé : %d PDF généré(s), %d erreur(s).", ok, err)
    return 0 if err == 0 and ok > 0 else (1 if err > 0 else 0)


if __name__ == "__main__":
    sys.exit(main())
