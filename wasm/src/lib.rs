pub mod builder;
pub mod geometry;
pub mod images;
pub mod models;
pub mod protobuf;
pub mod stream_writer;

use std::collections::HashMap;
use std::io::{Cursor, Read};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use wasm_bindgen::prelude::*;
use zip::ZipArchive;

use crate::builder::PdfBuilder;
use crate::models::{
    ImageOverlayData, NotePage, NoteinDocument, PaperStyleParams, QuoteData, ShapeData,
    TextBoxData, PDF_EOF_MARKER, PDF_MAGIC, ZIP_MAGIC,
};
use crate::protobuf::{decode_ink_stroke_blob, decode_record_json_stroke};

const NOTEIN_MIME_FOLDER: &str = "application/vnd.notein-apps.folders";
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

fn js_err(msg: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&msg.to_string())
}

#[inline]
fn read_u32_le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

pub fn is_folder_meta_entry(entry_name: &str, is_known_folder_zip: bool) -> bool {
    let base = entry_name.rsplit('/').next().unwrap_or(entry_name);
    if base == "folder_labels.json" || base.starts_with("folder_tn_") {
        return false;
    }
    if base.starts_with("folder_") {
        return true;
    }
    if is_known_folder_zip
        && !base.to_ascii_lowercase().ends_with(".json")
        && !base.to_ascii_lowercase().ends_with(".png")
    {
        return true;
    }
    false
}

#[derive(Debug, Serialize)]
pub struct ZipInspectionResult {
    kind: String,
    entry_name: Option<String>,
    meta: Map<String, Value>,
}

/// Inspects `.folders` or `.dbfile` ZIP bytes in memory and returns JSON `{ kind, entry_name, meta }`.
pub fn inspect_zip_bytes_impl(zip_bytes: &[u8], mime_type: &str) -> ZipInspectionResult {
    if zip_bytes.len() < 22 || &zip_bytes[..4] != ZIP_MAGIC {
        return ZipInspectionResult {
            kind: "unknown".to_string(),
            entry_name: None,
            meta: Map::new(),
        };
    }

    let Ok(mut zf) = ZipArchive::new(Cursor::new(zip_bytes)) else {
        return ZipInspectionResult {
            kind: "unknown".to_string(),
            entry_name: None,
            meta: Map::new(),
        };
    };

    let mut names: Vec<String> = Vec::with_capacity(zf.len());
    for i in 0..zf.len() {
        if let Ok(f) = zf.by_index_raw(i) {
            names.push(f.name().to_string());
        }
    }

    if let Some(meta_name) = names
        .iter()
        .find(|n| n.rsplit('/').next().unwrap_or(n) == "note_meta.json")
        .cloned()
    {
        if let Ok(mut entry) = zf.by_name(&meta_name) {
            let mut s = String::new();
            if entry.read_to_string(&mut s).is_ok() {
                if let Ok(Value::Object(map)) = serde_json::from_str(&s) {
                    return ZipInspectionResult {
                        kind: "note".to_string(),
                        entry_name: Some(meta_name),
                        meta: map,
                    };
                }
            }
        }
    }

    let is_folder_zip = mime_type == NOTEIN_MIME_FOLDER
        || names.iter().any(|n| {
            let base = n.rsplit('/').next().unwrap_or(n);
            base == "folder_labels.json" || base.starts_with("folder_tn_")
        });

    names.sort_by_key(|n| {
        let base = n.rsplit('/').next().unwrap_or(n);
        (if base.starts_with("folder_") { 0 } else { 1 }, n.clone())
    });

    for name in names {
        if !is_folder_meta_entry(&name, is_folder_zip) {
            continue;
        }
        if let Ok(mut entry) = zf.by_name(&name) {
            if entry.size() > 65_536 {
                continue;
            }
            let mut buf = Vec::with_capacity(entry.size() as usize);
            if entry.read_to_end(&mut buf).is_ok() && !buf.starts_with(b"\x89PNG") {
                if let Ok(Value::Object(map)) = serde_json::from_slice(&buf) {
                    if map.contains_key("id") || map.contains_key("title") {
                        return ZipInspectionResult {
                            kind: "folder".to_string(),
                            entry_name: Some(name),
                            meta: map,
                        };
                    }
                }
            }
        }
    }

    ZipInspectionResult {
        kind: "unknown".to_string(),
        entry_name: None,
        meta: Map::new(),
    }
}

#[wasm_bindgen]
pub fn inspect_zip_bytes(zip_bytes: &[u8], mime_type: &str) -> Result<String, JsValue> {
    let res = inspect_zip_bytes_impl(zip_bytes, mime_type);
    serde_json::to_string(&res).map_err(js_err)
}

#[wasm_bindgen]
pub struct UnpackedDbfile {
    title: String,
    note_id: String,
    sqlite_bytes: Option<Vec<u8>>,
    embedded_pdf_bytes: Option<Vec<u8>>,
    image_assets_bytes: Option<Vec<u8>>,
    warnings: Vec<String>,
}

#[wasm_bindgen]
impl UnpackedDbfile {
    #[wasm_bindgen(getter)]
    pub fn title(&self) -> String {
        self.title.clone()
    }

    #[wasm_bindgen(getter)]
    pub fn note_id(&self) -> String {
        self.note_id.clone()
    }

    #[wasm_bindgen(getter)]
    pub fn has_sqlite(&self) -> bool {
        self.sqlite_bytes.is_some()
    }

    #[wasm_bindgen(getter)]
    pub fn has_embedded_pdf(&self) -> bool {
        self.embedded_pdf_bytes.is_some()
    }

    #[wasm_bindgen(getter)]
    pub fn has_images(&self) -> bool {
        self.image_assets_bytes.is_some()
    }

    #[wasm_bindgen(getter)]
    pub fn warnings_json(&self) -> String {
        serde_json::to_string(&self.warnings).unwrap_or_else(|_| "[]".to_string())
    }

    pub fn take_sqlite_bytes(&mut self) -> Option<Vec<u8>> {
        self.sqlite_bytes.take()
    }

    pub fn take_embedded_pdf_bytes(&mut self) -> Option<Vec<u8>> {
        self.embedded_pdf_bytes.take()
    }

    pub fn take_image_assets_bytes(&mut self) -> Option<Vec<u8>> {
        self.image_assets_bytes.take()
    }
}

fn is_valid_pdf_stream(data: &[u8]) -> bool {
    let head_end = data.len().min(1024);
    let tail_start = data.len().saturating_sub(2048);
    let has_head = data[..head_end]
        .windows(PDF_MAGIC.len())
        .any(|w| w == PDF_MAGIC);
    let has_tail = data[tail_start..]
        .windows(PDF_EOF_MARKER.len())
        .any(|w| w == PDF_EOF_MARKER);
    has_head && has_tail
}

fn extract_uuid_from_name(filename: &str) -> String {
    let bytes = filename.as_bytes();
    if bytes.len() < 36 {
        return String::new();
    }
    for start in 0..=(bytes.len() - 36) {
        let cand = &bytes[start..start + 36];
        if cand[8] == b'-'
            && cand[13] == b'-'
            && cand[18] == b'-'
            && cand[23] == b'-'
            && cand
                .iter()
                .enumerate()
                .all(|(i, &c)| matches!(i, 8 | 13 | 18 | 23) || c.is_ascii_hexdigit())
        {
            return String::from_utf8_lossy(cand).to_string();
        }
    }
    String::new()
}

fn derive_title_from_filename(filename: &str) -> String {
    let stem = filename
        .strip_suffix(".dbfile")
        .or_else(|| filename.strip_suffix(".DBFILE"))
        .unwrap_or(filename);
    if stem.len() > 37 && stem.as_bytes()[stem.len() - 37] == b'_' {
        let uuid_part = &stem[stem.len() - 36..];
        if !extract_uuid_from_name(uuid_part).is_empty() {
            return stem[..stem.len() - 37].to_string();
        }
    }
    if stem.is_empty() {
        "document".to_string()
    } else {
        stem.to_string()
    }
}

#[wasm_bindgen]
pub fn unpack_dbfile_archive(
    dbfile_bytes: &[u8],
    fallback_name: &str,
) -> Result<UnpackedDbfile, JsValue> {
    if dbfile_bytes.len() < 30 || &dbfile_bytes[..4] != ZIP_MAGIC {
        return Err(js_err("Archive .dbfile invalide (signature ZIP PK\\x03\\x04 attendue)"));
    }

    let mut zf = ZipArchive::new(Cursor::new(dbfile_bytes))
        .map_err(|e| js_err(format!("Archive ZIP corrompue : {}", e)))?;
    if zf.is_empty() {
        return Err(js_err("Archive ZIP vide"));
    }

    let mut db_entry: Option<String> = None;
    let mut pdf_entry: Option<String> = None;
    let mut fallback_pdf_entry: Option<String> = None;
    let mut meta_entry: Option<String> = None;
    let mut image_entries: Vec<String> = Vec::new();

    for i in 0..zf.len() {
        let name = zf
            .by_index_raw(i)
            .map_err(js_err)?
            .name()
            .to_string();
        let base = name.rsplit('/').next().unwrap_or(&name);
        let lower = base.to_ascii_lowercase();
        if base.starts_with("note_database_") && base.ends_with("_db") {
            db_entry = Some(name);
        } else if base == "note_meta.json" {
            meta_entry = Some(name);
        } else if lower.ends_with(".pdf") {
            if base.starts_with("note_pdf_") {
                pdf_entry = Some(name);
            } else if fallback_pdf_entry.is_none() {
                fallback_pdf_entry = Some(name);
            }
        } else if base.starts_with("note_local_uri_theme_")
            || base.starts_with("note_image_")
            || lower.ends_with(".jpg")
            || lower.ends_with(".jpeg")
            || lower.ends_with(".png")
        {
            if !base.starts_with("folder_tn_") && !base.starts_with("note_tn_") {
                image_entries.push(name);
            }
        }
    }
    let pdf_entry = pdf_entry.or(fallback_pdf_entry);

    if db_entry.is_none() && pdf_entry.is_none() {
        return Err(js_err(
            "L'archive ZIP ne contient ni base SQLite Notein (note_database_*_db) ni PDF incorporé",
        ));
    }

    let mut warnings = Vec::new();
    let meta = if let Some(ref mn) = meta_entry {
        match zf.by_name(mn) {
            Ok(mut entry) => {
                let mut s = String::new();
                if entry.read_to_string(&mut s).is_ok() {
                    serde_json::from_str(&s).unwrap_or(Value::Null)
                } else {
                    Value::Null
                }
            }
            Err(_) => Value::Null,
        }
    } else {
        Value::Null
    };

    let note_id = meta
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| extract_uuid_from_name(fallback_name));
    let title = meta
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| derive_title_from_filename(fallback_name));

    let embedded_pdf_bytes = if let Some(ref pdf_name) = pdf_entry {
        let mut entry = zf.by_name(pdf_name).map_err(js_err)?;
        let mut buf = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut buf).map_err(js_err)?;
        if !is_valid_pdf_stream(&buf) {
            warnings.push(format!(
                "Le flux PDF incorporé '{}' ne présente pas les marqueurs standards %PDF- / %%EOF.",
                pdf_name
            ));
        }
        Some(buf)
    } else {
        None
    };

    let sqlite_bytes = if let Some(ref db_name) = db_entry {
        let mut entry = zf.by_name(db_name).map_err(js_err)?;
        let mut buf = Vec::with_capacity(entry.size() as usize);
        match entry.read_to_end(&mut buf) {
            Ok(_) if buf.len() >= 16 && &buf[..16] == SQLITE_MAGIC => Some(buf),
            Ok(_) => {
                if embedded_pdf_bytes.is_some() {
                    warnings.push("En-tête SQLite invalide : repli sur le PDF incorporé.".to_string());
                    None
                } else {
                    return Err(js_err(format!(
                        "L'entrée '{}' n'a pas l'en-tête SQLite format 3",
                        db_name
                    )));
                }
            }
            Err(e) => {
                if embedded_pdf_bytes.is_some() {
                    warnings.push(format!("Base SQLite illisible ({}) : repli sur le PDF incorporé.", e));
                    None
                } else {
                    return Err(js_err(format!("Base SQLite corrompue ({}): {}", db_name, e)));
                }
            }
        }
    } else {
        None
    };

    // Empaquète les images ZIP (LocalUriPaperTheme / ImageEntity) en un seul buffer plat LE :
    // [name_len: u32 LE][name_utf8][data_len: u32 LE][raw_bytes]
    let image_assets_bytes = if image_entries.is_empty() {
        None
    } else {
        let mut packed = Vec::new();
        for img_name in &image_entries {
            if let Ok(mut entry) = zf.by_name(img_name) {
                let mut buf = Vec::with_capacity(entry.size() as usize);
                if entry.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                    let base = img_name.rsplit('/').next().unwrap_or(img_name);
                    let nb = base.as_bytes();
                    packed.extend_from_slice(&(nb.len() as u32).to_le_bytes());
                    packed.extend_from_slice(nb);
                    packed.extend_from_slice(&(buf.len() as u32).to_le_bytes());
                    packed.extend_from_slice(&buf);
                }
            }
        }
        (!packed.is_empty()).then_some(packed)
    };

    Ok(UnpackedDbfile {
        title,
        note_id,
        sqlite_bytes,
        embedded_pdf_bytes,
        image_assets_bytes,
        warnings,
    })
}

fn default_one() -> f32 {
    1.0
}

#[derive(Debug, Deserialize)]
pub struct JsonStrokeInput {
    pub raw_json: String,
    #[serde(default)]
    pub has_sql_bbox: bool,
}

#[derive(Debug, Deserialize, Default)]
pub struct PaperStyleInput {
    #[serde(default)]
    pub style_type: String,
    #[serde(default)]
    pub required_item_space: f32,
    #[serde(default)]
    pub left_padding: f32,
    #[serde(default)]
    pub right_padding: f32,
    #[serde(default)]
    pub top_padding: f32,
    #[serde(default)]
    pub bottom_padding: f32,
    #[serde(default = "default_one")]
    pub foreground_alpha: f32,
}

#[derive(Debug, Deserialize)]
pub struct ShapeInput {
    pub shape_type: i32,
    pub rgba: (f32, f32, f32, f32),
    pub width: f32,
    pub points: Vec<(f32, f32)>,
    #[serde(default)]
    pub style: i32,
    #[serde(default)]
    pub line_style: i32,
    #[serde(default)]
    pub fill_opacity: f32,
}

#[derive(Debug, Deserialize)]
pub struct QuoteInput {
    pub bg_rgba: (f32, f32, f32, f32),
    pub underline_rgba: (f32, f32, f32, f32),
    pub rects: Vec<(f32, f32, f32, f32)>,
}

#[derive(Debug, Deserialize)]
pub struct TextBoxInput {
    pub text: String,
    pub font_size: f32,
    pub text_rgba: (f32, f32, f32, f32),
    pub bg_rgba: (f32, f32, f32, f32),
    pub bounds: Option<(f32, f32, f32, f32)>,
}

#[derive(Debug, Deserialize)]
pub struct ImageOverlayInput {
    pub uri: String,
    pub bounds: (f32, f32, f32, f32),
    #[serde(default)]
    pub rotation_deg: f32,
}

#[derive(Debug, Deserialize)]
pub struct WasmPageInput {
    pub page_id: String,
    pub width: f32,
    pub height: f32,
    #[serde(default)]
    pub rotation_quarter_turns: i32,
    #[serde(default)]
    pub padding: (f32, f32, f32, f32),
    #[serde(default)]
    pub paper_spec_name: String,
    pub pdf_page_num: Option<usize>,
    #[serde(default)]
    pub bg_image_uri: Option<String>,
    pub bg_rgba: (f32, f32, f32, f32),
    #[serde(default)]
    pub paper_style: PaperStyleInput,
    #[serde(default)]
    pub json_strokes: Vec<JsonStrokeInput>,
    #[serde(default)]
    pub shapes: Vec<ShapeInput>,
    #[serde(default)]
    pub quotes: Vec<QuoteInput>,
    #[serde(default)]
    pub textboxes: Vec<TextBoxInput>,
    #[serde(default)]
    pub images: Vec<ImageOverlayInput>,
}

fn unpack_image_assets(raw: Option<&[u8]>) -> HashMap<String, Vec<u8>> {
    let mut map = HashMap::new();
    let Some(buf) = raw else {
        return map;
    };
    let mut pos = 0usize;
    let total = buf.len();
    while pos + 8 <= total {
        let name_len = read_u32_le(buf, pos) as usize;
        pos += 4;
        if pos + name_len + 4 > total {
            break;
        }
        let name = String::from_utf8_lossy(&buf[pos..pos + name_len]).to_string();
        pos += name_len;
        let data_len = read_u32_le(buf, pos) as usize;
        pos += 4;
        if pos + data_len > total {
            break;
        }
        map.insert(name, buf[pos..pos + data_len].to_vec());
        pos += data_len;
    }
    map
}

fn build_notein_pages_from_inputs(
    page_inputs: Vec<WasmPageInput>,
    packed_blobs: &[u8],
    subset_indices: Option<&[u32]>,
) -> Result<Vec<NotePage>, String> {
    let total_src_pages = page_inputs.len();
    let mut index_remap: Option<std::collections::HashMap<usize, usize>> = None;

    let selected_inputs: Vec<WasmPageInput> = if let Some(raw_indices) = subset_indices {
        let mut unique_sorted: Vec<usize> = raw_indices
            .iter()
            .map(|&i| i as usize)
            .filter(|&i| i < total_src_pages)
            .collect();
        unique_sorted.sort_unstable();
        unique_sorted.dedup();
        if unique_sorted.is_empty() {
            return Err("Aucune page valide sélectionnée pour l'extraction partielle.".to_string());
        }
        let mut map = std::collections::HashMap::with_capacity(unique_sorted.len());
        let mut slots: Vec<Option<WasmPageInput>> = page_inputs.into_iter().map(Some).collect();
        let mut picked = Vec::with_capacity(unique_sorted.len());
        for (new_idx, old_idx) in unique_sorted.into_iter().enumerate() {
            if let Some(pi) = slots[old_idx].take() {
                map.insert(old_idx, new_idx);
                picked.push(pi);
            }
        }
        index_remap = Some(map);
        picked
    } else {
        page_inputs
    };

    let mut pages: Vec<NotePage> = selected_inputs
        .into_iter()
        .map(|pi| {
            let mut strokes = Vec::with_capacity(pi.json_strokes.len());
            for js in pi.json_strokes {
                if let Some(st) = decode_record_json_stroke(&js.raw_json, js.has_sql_bbox) {
                    strokes.push(st);
                }
            }
            NotePage {
                page_id: pi.page_id,
                width: pi.width,
                height: pi.height,
                rotation_quarter_turns: pi.rotation_quarter_turns,
                padding: pi.padding,
                paper_spec_name: pi.paper_spec_name,
                pdf_page_num: pi.pdf_page_num,
                bg_image_uri: pi.bg_image_uri,
                bg_rgba: pi.bg_rgba,
                paper_style: PaperStyleParams {
                    style_type: pi.paper_style.style_type,
                    required_item_space: pi.paper_style.required_item_space,
                    left_padding: pi.paper_style.left_padding,
                    right_padding: pi.paper_style.right_padding,
                    top_padding: pi.paper_style.top_padding,
                    bottom_padding: pi.paper_style.bottom_padding,
                    foreground_alpha: pi.paper_style.foreground_alpha,
                },
                strokes,
                shapes: pi
                    .shapes
                    .into_iter()
                    .map(|s| ShapeData {
                        shape_type: s.shape_type,
                        rgba: s.rgba,
                        width: s.width.max(0.2),
                        points: s.points,
                        style: s.style,
                        line_style: s.line_style,
                        fill_opacity: s.fill_opacity.clamp(0.0, 1.0),
                    })
                    .collect(),
                quotes: pi
                    .quotes
                    .into_iter()
                    .map(|q| QuoteData {
                        bg_rgba: q.bg_rgba,
                        underline_rgba: q.underline_rgba,
                        rects: q.rects,
                    })
                    .collect(),
                textboxes: pi
                    .textboxes
                    .into_iter()
                    .map(|t| TextBoxData {
                        text: t.text,
                        font_size: t.font_size.max(6.0),
                        text_rgba: t.text_rgba,
                        bg_rgba: t.bg_rgba,
                        bounds: t.bounds,
                    })
                    .collect(),
                images: pi
                    .images
                    .into_iter()
                    .map(|im| ImageOverlayData {
                        uri: im.uri,
                        bounds: im.bounds,
                        rotation_deg: im.rotation_deg,
                    })
                    .collect(),
            }
        })
        .collect();

    // Unpack contiguous binary stream:
    // [page_idx: u32 LE][has_sql_bbox: u8][blob_len: u32 LE][blob_bytes: blob_len]
    let mut pos = 0usize;
    let total = packed_blobs.len();
    while pos < total {
        if pos + 9 > total {
            return Err("Buffer packed_blobs tronqué (en-tête incomplet)".to_string());
        }
        let orig_page_idx = read_u32_le(packed_blobs, pos) as usize;
        let has_bbox = packed_blobs[pos + 4] != 0;
        let blob_len = read_u32_le(packed_blobs, pos + 5) as usize;
        pos += 9;
        if pos + blob_len > total {
            return Err("Buffer packed_blobs tronqué (données de tracé incomplètes)".to_string());
        }
        let blob = &packed_blobs[pos..pos + blob_len];
        pos += blob_len;

        let target_idx_opt = match &index_remap {
            Some(map) => map.get(&orig_page_idx).copied(),
            None => (orig_page_idx < pages.len()).then_some(orig_page_idx),
        };

        if let Some(target_idx) = target_idx_opt {
            if let Some(st) = decode_ink_stroke_blob(blob, has_bbox) {
                pages[target_idx].strokes.push(st);
            }
        }
    }

    Ok(pages)
}

pub fn build_pdf_from_sql_data_impl(
    pages_json: &str,
    packed_blobs: &[u8],
    embedded_pdf: Option<Vec<u8>>,
    title: &str,
    raw_only: bool,
    render_background: bool,
    image_assets_raw: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let page_inputs: Vec<WasmPageInput> = serde_json::from_str(pages_json)
        .map_err(|e| format!("JSON pages invalide : {}", e))?;
    let pages = build_notein_pages_from_inputs(page_inputs, packed_blobs, None)?;

    let doc = NoteinDocument {
        title: title.to_string(),
        embedded_pdf_bytes: embedded_pdf,
        image_assets: unpack_image_assets(image_assets_raw),
        pages,
    };

    let builder = PdfBuilder::new(raw_only, render_background);
    let (pdf_bytes, _desc) = builder
        .build_to_bytes(&doc)
        .map_err(|e| format!("Échec génération PDF : {:#}", e))?;

    Ok(pdf_bytes)
}

pub fn build_pdf_page_subset_impl(
    pages_json: &str,
    packed_blobs: &[u8],
    embedded_pdf: Option<Vec<u8>>,
    title: &str,
    page_indices: &[u32],
    render_background: bool,
    image_assets_raw: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let page_inputs: Vec<WasmPageInput> = serde_json::from_str(pages_json)
        .map_err(|e| format!("JSON pages invalide : {}", e))?;
    let pages = build_notein_pages_from_inputs(page_inputs, packed_blobs, Some(page_indices))?;

    let doc = NoteinDocument {
        title: title.to_string(),
        embedded_pdf_bytes: embedded_pdf,
        image_assets: unpack_image_assets(image_assets_raw),
        pages,
    };

    let builder = PdfBuilder::new(false, render_background);
    let (pdf_bytes, _desc) = builder
        .build_to_bytes_pruned(&doc, true)
        .map_err(|e| format!("Échec extraction partielle PDF : {:#}", e))?;

    Ok(pdf_bytes)
}

#[wasm_bindgen]
pub fn build_pdf_from_sql_data(
    pages_json: &str,
    packed_blobs: &[u8],
    embedded_pdf: Option<Vec<u8>>,
    title: &str,
    raw_only: bool,
    render_background: bool,
    image_assets: Option<Vec<u8>>,
) -> Result<Vec<u8>, JsValue> {
    build_pdf_from_sql_data_impl(
        pages_json,
        packed_blobs,
        embedded_pdf,
        title,
        raw_only,
        render_background,
        image_assets.as_deref(),
    )
    .map_err(js_err)
}

#[wasm_bindgen]
pub fn build_pdf_page_subset_from_sql_data(
    pages_json: &str,
    packed_blobs: &[u8],
    embedded_pdf: Option<Vec<u8>>,
    title: &str,
    page_indices: &[u32],
    render_background: bool,
    image_assets: Option<Vec<u8>>,
) -> Result<Vec<u8>, JsValue> {
    build_pdf_page_subset_impl(
        pages_json,
        packed_blobs,
        embedded_pdf,
        title,
        page_indices,
        render_background,
        image_assets.as_deref(),
    )
    .map_err(js_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    #[test]
    fn test_inspect_slash_named_folder_zip() {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut buf);
            let opts = SimpleFileOptions::default();
            zw.start_file("folder_labels.json", opts).unwrap();
            zw.write_all(b"[]").unwrap();
            zw.start_file("folder_tn_hw.png", opts).unwrap();
            zw.write_all(b"\x89PNG\r\n\x1a\n").unwrap();
            zw.start_file("homework", opts).unwrap();
            zw.write_all(br#"{"id":"hw-1","title":"Exam/homework","coverColor":-14575885}"#)
                .unwrap();
            zw.finish().unwrap();
        }
        let bytes = buf.into_inner();
        let res = inspect_zip_bytes_impl(&bytes, NOTEIN_MIME_FOLDER);
        assert_eq!(res.kind, "folder");
        assert_eq!(res.entry_name.as_deref(), Some("homework"));
        assert_eq!(
            res.meta.get("title").and_then(Value::as_str),
            Some("Exam/homework")
        );
        assert_eq!(
            res.meta.get("coverColor").and_then(Value::as_i64),
            Some(-14575885)
        );
    }

    #[test]
    fn test_build_pdf_with_packed_protobuf_blob() {
        // Minimal valid protobuf stroke: field 4 (brush_size=6.0), field 5 (black),
        // field 10 (2 points: (100,100) and (300,200))
        let mut blob = Vec::new();
        blob.push((4 << 3) | 5); // field 4 wire fixed32
        blob.extend_from_slice(&6.0f32.to_le_bytes());
        blob.push((5 << 3) | 0); // field 5 varint
        blob.extend_from_slice(&[0x01]); // non-zero small value -> rgba via colorlong
        // Wait: use 64-bit black: 0xFF000000_00000000
        blob.pop();
        let mut v = 0xFF00_0000_0000_0000u64;
        loop {
            let mut byte = (v & 0x7F) as u8;
            v >>= 7;
            if v != 0 {
                byte |= 0x80;
            }
            blob.push(byte);
            if v == 0 {
                break;
            }
        }
        blob.push((10 << 3) | 2); // field 10 bytes
        blob.push(16); // 4 f32s = 16 bytes
        for val in [100.0f32, 100.0, 300.0, 200.0] {
            blob.extend_from_slice(&val.to_le_bytes());
        }

        let mut packed = Vec::new();
        packed.extend_from_slice(&0u32.to_le_bytes()); // page 0
        packed.push(1u8); // has_sql_bbox = true
        packed.extend_from_slice(&(blob.len() as u32).to_le_bytes());
        packed.extend_from_slice(&blob);

        let pages_json = r#"[{
            "page_id": "p0",
            "width": 1240.0,
            "height": 1754.0,
            "rotation_quarter_turns": 0,
            "padding": [0.0, 0.0, 0.0, 0.0],
            "paper_spec_name": "A4",
            "pdf_page_num": null,
            "bg_rgba": [1.0, 1.0, 1.0, 1.0],
            "paper_style": { "style_type": "LinePaper", "required_item_space": 60.0 },
            "json_strokes": [],
            "shapes": [],
            "quotes": [],
            "textboxes": []
        }]"#;

        let pdf = build_pdf_from_sql_data_impl(pages_json, &packed, None, "Test Note", false, true, None)
            .expect("PDF generation should succeed");
        assert!(pdf.starts_with(b"%PDF-1.4"));
        assert!(pdf.ends_with(b"%%EOF\n"));
        assert!(pdf.len() > 300);
    }

    #[test]
    fn test_build_pdf_subset_pure_notes() {
        let pages_json = r#"[
            {"page_id":"p0","width":1240.0,"height":1754.0,"rotation_quarter_turns":0,"padding":[0,0,0,0],"paper_spec_name":"A4","pdf_page_num":null,"bg_rgba":[1,1,1,1],"paper_style":{},"json_strokes":[],"shapes":[],"quotes":[],"textboxes":[]},
            {"page_id":"p1","width":1240.0,"height":1754.0,"rotation_quarter_turns":0,"padding":[0,0,0,0],"paper_spec_name":"A4","pdf_page_num":null,"bg_rgba":[1,1,1,1],"paper_style":{},"json_strokes":[],"shapes":[],"quotes":[],"textboxes":[]},
            {"page_id":"p2","width":1240.0,"height":1754.0,"rotation_quarter_turns":0,"padding":[0,0,0,0],"paper_spec_name":"A4","pdf_page_num":null,"bg_rgba":[1,1,1,1],"paper_style":{},"json_strokes":[],"shapes":[],"quotes":[],"textboxes":[]}
        ]"#;

        let sub = build_pdf_page_subset_impl(pages_json, &[], None, "Subset", &[2, 0, 2], true, None)
            .expect("subset pure PDF");
        let parsed = lopdf::Document::load_mem(&sub).expect("valid PDF");
        assert_eq!(parsed.get_pages().len(), 2);
    }

    #[test]
    fn test_build_pdf_subset_embedded_pruned() {
        let pages_json_full = r#"[
            {"page_id":"p0","width":1240.0,"height":1754.0,"rotation_quarter_turns":0,"padding":[0,0,0,0],"paper_spec_name":"A4","pdf_page_num":null,"bg_rgba":[1,1,1,1],"paper_style":{},"json_strokes":[],"shapes":[],"quotes":[],"textboxes":[]},
            {"page_id":"p1","width":1240.0,"height":1754.0,"rotation_quarter_turns":0,"padding":[0,0,0,0],"paper_spec_name":"A4","pdf_page_num":null,"bg_rgba":[1,1,1,1],"paper_style":{},"json_strokes":[],"shapes":[],"quotes":[],"textboxes":[]},
            {"page_id":"p2","width":1240.0,"height":1754.0,"rotation_quarter_turns":0,"padding":[0,0,0,0],"paper_spec_name":"A4","pdf_page_num":null,"bg_rgba":[1,1,1,1],"paper_style":{},"json_strokes":[],"shapes":[],"quotes":[],"textboxes":[]}
        ]"#;
        let base_pdf = build_pdf_from_sql_data_impl(pages_json_full, &[], None, "Base3", false, true, None)
            .expect("base 3p");

        let pages_over_pdf = r#"[
            {"page_id":"n0","width":1240.0,"height":1754.0,"rotation_quarter_turns":0,"padding":[0,0,0,0],"paper_spec_name":"PDF","pdf_page_num":0,"bg_rgba":[1,1,1,1],"paper_style":{},"json_strokes":[],"shapes":[],"quotes":[],"textboxes":[]},
            {"page_id":"n1","width":1240.0,"height":1754.0,"rotation_quarter_turns":0,"padding":[0,0,0,0],"paper_spec_name":"PDF","pdf_page_num":1,"bg_rgba":[1,1,1,1],"paper_style":{},"json_strokes":[],"shapes":[],"quotes":[],"textboxes":[]},
            {"page_id":"n2","width":1240.0,"height":1754.0,"rotation_quarter_turns":0,"padding":[0,0,0,0],"paper_spec_name":"PDF","pdf_page_num":2,"bg_rgba":[1,1,1,1],"paper_style":{},"json_strokes":[],"shapes":[],"quotes":[],"textboxes":[]}
        ]"#;
        let sub = build_pdf_page_subset_impl(
            pages_over_pdf,
            &[],
            Some(base_pdf),
            "Sub1",
            &[1],
            true,
            None,
        )
        .expect("embedded subset");
        let parsed = lopdf::Document::load_mem(&sub).expect("valid subset PDF");
        assert_eq!(parsed.get_pages().len(), 1);
    }

    #[test]
    fn test_local_uri_paper_theme_png_embedding() {
        // Génère un vrai PNG 2x2 RGB en mémoire
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 2, 2);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            writer
                .write_image_data(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0])
                .unwrap();
        }
        let mut packed_assets = Vec::new();
        let name = b"note_local_uri_theme_6699.png";
        packed_assets.extend_from_slice(&(name.len() as u32).to_le_bytes());
        packed_assets.extend_from_slice(name);
        packed_assets.extend_from_slice(&(png_bytes.len() as u32).to_le_bytes());
        packed_assets.extend_from_slice(&png_bytes);

        let pages_json = r#"[{
            "page_id": "p0",
            "width": 1315.0,
            "height": 1754.0,
            "rotation_quarter_turns": 0,
            "padding": [0, 0, 0, 0],
            "paper_spec_name": "Photo",
            "pdf_page_num": null,
            "bg_image_uri": "/data/user/0/com.orion.notein.global/files/documents/6699.png",
            "bg_rgba": [1, 1, 1, 1],
            "paper_style": {},
            "json_strokes": [],
            "shapes": [],
            "quotes": [],
            "textboxes": [],
            "images": []
        }]"#;

        let pdf = build_pdf_from_sql_data_impl(
            pages_json,
            &[],
            None,
            "Photo Page",
            false,
            true,
            Some(&packed_assets),
        )
        .expect("photo page PDF should build");
        let parsed = lopdf::Document::load_mem(&pdf).expect("valid PDF with image");
        assert_eq!(parsed.get_pages().len(), 1);
        let has_img = parsed.objects.values().any(|o| {
            o.as_stream()
                .ok()
                .and_then(|s| s.dict.get(b"Subtype").and_then(lopdf::Object::as_name).ok())
                == Some(b"Image")
        });
        assert!(has_img, "PDF should contain an embedded Image XObject");
    }

    #[test]
    fn test_shapes_and_dashed_strokes_pdf() {
        let mut blob = Vec::new();
        blob.push((4 << 3) | 5);
        blob.extend_from_slice(&5.2f32.to_le_bytes());
        blob.push((5 << 3) | 0);
        let mut v = 0xFF00_0000_0000_0000u64;
        loop {
            let mut b = (v & 0x7F) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            blob.push(b);
            if v == 0 {
                break;
            }
        }
        blob.push((10 << 3) | 2);
        blob.push(16);
        for val in [100.0f32, 1500.0, 300.0, 1600.0] {
            blob.extend_from_slice(&val.to_le_bytes());
        }
        // Field 14: {"line_style": 1.0}
        let mut prop = Vec::new();
        prop.push((1 << 3) | 2);
        prop.push(10);
        prop.extend_from_slice(b"line_style");
        prop.push((2 << 3) | 5);
        prop.extend_from_slice(&1.0f32.to_le_bytes());
        blob.push((14 << 3) | 2);
        blob.push(prop.len() as u8);
        blob.extend_from_slice(&prop);

        let mut packed = Vec::new();
        packed.extend_from_slice(&0u32.to_le_bytes());
        packed.push(1u8);
        packed.extend_from_slice(&(blob.len() as u32).to_le_bytes());
        packed.extend_from_slice(&blob);

        let pages_json = r#"[{
            "page_id": "p0",
            "width": 1240.0,
            "height": 1754.0,
            "rotation_quarter_turns": 0,
            "padding": [0, 0, 0, 0],
            "paper_spec_name": "A4",
            "pdf_page_num": null,
            "bg_rgba": [1, 1, 1, 1],
            "paper_style": {},
            "json_strokes": [
                {"raw_json": "{\"type\":9,\"color\":-7082245,\"width\":26.0,\"points\":[{\"x\":650,\"y\":1700,\"p\":0.2},{\"x\":700,\"y\":1600,\"p\":0.2}]}", "has_sql_bbox": true}
            ],
            "shapes": [
                {"shape_type": 0, "rgba": [0.9,0.1,0.1,1.0], "width": 2.6, "points": [[320,300],[425,45],[420,300]], "style": 0, "line_style": 0, "fill_opacity": 0.0},
                {"shape_type": 6, "rgba": [0.9,0.1,0.1,1.0], "width": 2.6, "points": [[100,600],[350,600],[350,850],[100,850]], "style": 0, "line_style": 0, "fill_opacity": 0.0},
                {"shape_type": 11, "rgba": [0.2,0.8,0.7,1.0], "width": 2.6, "points": [[540,1130],[660,1130],[660,1250],[540,1250]], "style": 2, "line_style": 0, "fill_opacity": 1.0},
                {"shape_type": 16, "rgba": [0.9,0.5,0.0,1.0], "width": 2.6, "points": [[1030,1110],[1180,1110],[1180,1320],[1030,1320]], "style": 0, "line_style": 2, "fill_opacity": 0.0},
                {"shape_type": 21, "rgba": [0.9,0.1,0.1,1.0], "width": 2.6, "points": [[850,50],[1040,260]], "style": 0, "line_style": 0, "fill_opacity": 0.0},
                {"shape_type": 24, "rgba": [0.9,0.1,0.1,1.0], "width": 2.6, "points": [[105,318],[105,622]], "style": 0, "line_style": 0, "fill_opacity": 0.0}
            ],
            "quotes": [],
            "textboxes": [],
            "images": []
        }]"#;

        let pdf = build_pdf_from_sql_data_impl(pages_json, &packed, None, "Geo Test", false, true, None)
            .expect("geo PDF should build");
        let parsed = lopdf::Document::load_mem(&pdf).expect("valid PDF");
        let pages = parsed.get_pages();
        assert_eq!(pages.len(), 1);
        let content = parsed.get_page_content(*pages.values().next().unwrap());
        let text = String::from_utf8_lossy(&content);
        assert!(text.contains(" c\n"), "Expected Bezier curves in stream");
        assert!(text.contains(" d\n"), "Expected dash patterns in stream");
        assert!(text.contains("/GSH1 gs\n"), "Expected opaque Multiply ExtGState");
    }
}
