use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

use anyhow::{bail, Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use zip::ZipArchive;

use super::models::{
    argb32_to_rgba, ImageOverlayData, NotePage, NoteinDocument, PaperStyleParams, QuoteData,
    ShapeData, TextBoxData, PDF_EOF_MARKER, PDF_MAGIC, SQLITE_MAGIC, ZIP_MAGIC,
};
use super::protobuf::{decode_ink_stroke_blob, decode_record_json_stroke};

pub fn parse_dbfile(file_path: &Path) -> Result<NoteinDocument> {
    let mut file = File::open(file_path)
        .with_context(|| format!("Fichier introuvable ou inaccessible : {}", file_path.display()))?;
    let meta_fs = file.metadata()?;
    if meta_fs.len() < 30 {
        bail!("Fichier trop petit ({} octets) pour être un .dbfile valide", meta_fs.len());
    }

    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)?;
    if &magic != ZIP_MAGIC {
        bail!("Signature binaire invalide (attendu ZIP PK\\x03\\x04)");
    }

    let file = File::open(file_path)?;
    let mut zf = ZipArchive::new(file).context("Archive ZIP corrompue")?;
    if zf.is_empty() {
        bail!("Archive ZIP vide");
    }

    let mut db_entry: Option<String> = None;
    let mut pdf_entry: Option<String> = None;
    let mut fallback_pdf_entry: Option<String> = None;
    let mut has_meta_json = false;
    let mut image_entries: Vec<String> = Vec::new();

    for i in 0..zf.len() {
        let name = zf.by_index_raw(i)?.name().to_string();
        let base = name.rsplit('/').next().unwrap_or(&name);
        let lower = base.to_ascii_lowercase();
        if base.starts_with("note_database_") && base.ends_with("_db") {
            db_entry = Some(name);
        } else if base == "note_meta.json" {
            has_meta_json = true;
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
        bail!(
            "L'archive ZIP ne contient ni base SQLite Notein (note_database_*_db) ni PDF incorporé"
        );
    }

    let mut warnings = Vec::new();
    let meta = if has_meta_json {
        read_zip_json(&mut zf, "note_meta.json", &mut warnings)
    } else {
        Value::Null
    };

    let file_name_str = file_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("document");
    let note_id = meta
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| extract_uuid_from_name(file_name_str));
    let title = meta
        .get("title")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| derive_title_from_filename(file_name_str));

    let embedded_pdf_bytes = if let Some(ref pdf_name) = pdf_entry {
        let mut entry = zf
            .by_name(pdf_name)
            .with_context(|| format!("Entrée PDF introuvable : {}", pdf_name))?;
        let mut buf = Vec::with_capacity(entry.size() as usize);
        entry
            .read_to_end(&mut buf)
            .with_context(|| format!("Flux PDF incorporé corrompu ({})", pdf_name))?;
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

    let mut image_assets: HashMap<String, Vec<u8>> = HashMap::new();
    for img_name in &image_entries {
        if let Ok(mut entry) = zf.by_name(img_name) {
            let mut buf = Vec::with_capacity(entry.size() as usize);
            if entry.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                let base = img_name.rsplit('/').next().unwrap_or(img_name).to_string();
                image_assets.insert(base, buf);
            }
        }
    }

    let mut doc = NoteinDocument {
        source_path: file_path.to_path_buf(),
        note_id,
        title,
        embedded_pdf_bytes,
        image_assets,
        pages: Vec::new(),
        warnings,
    };

    if let Some(ref db_name) = db_entry {
        let db_res: Result<Vec<u8>> = (|| {
            let mut entry = zf.by_name(db_name)?;
            let mut buf = Vec::with_capacity(entry.size() as usize);
            entry.read_to_end(&mut buf)?;
            Ok(buf)
        })();

        let db_bytes = match db_res {
            Ok(b) => b,
            Err(e) => {
                if doc.embedded_pdf_bytes.is_some() {
                    doc.warnings
                        .push(format!("Base SQLite illisible ({}) : repli sur le PDF incorporé.", e));
                    return Ok(doc);
                }
                bail!("Base SQLite corrompue dans l'archive ({}) : {}", db_name, e);
            }
        };

        if db_bytes.len() < 16 || &db_bytes[..16] != SQLITE_MAGIC {
            if doc.embedded_pdf_bytes.is_some() {
                doc.warnings
                    .push("En-tête SQLite invalide : repli sur le PDF incorporé.".to_string());
                return Ok(doc);
            }
            bail!("L'entrée '{}' n'a pas l'en-tête SQLite format 3", db_name);
        }

        if let Err(e) = parse_sqlite_bytes(&db_bytes, &mut doc) {
            if doc.embedded_pdf_bytes.is_some() {
                doc.warnings
                    .push(format!("Erreur SQLite ({}) : repli sur le PDF incorporé.", e));
                doc.pages.clear();
                return Ok(doc);
            }
            return Err(e);
        }
    }

    Ok(doc)
}

fn read_zip_json<R: Read + std::io::Seek>(
    zf: &mut ZipArchive<R>,
    name: &str,
    warnings: &mut Vec<String>,
) -> Value {
    match zf.by_name(name) {
        Ok(mut entry) => {
            let mut s = String::new();
            if let Err(e) = entry.read_to_string(&mut s) {
                warnings.push(format!("Impossible de lire {} : {}", name, e));
                return Value::Null;
            }
            serde_json::from_str(&s).unwrap_or(Value::Null)
        }
        Err(_) => Value::Null,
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
    // Recherche d'un motif UUID 8-4-4-4-12 en fin ou milieu de nom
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
    stem.to_string()
}

fn parse_sqlite_bytes(db_bytes: &[u8], doc: &mut NoteinDocument) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new().context("Création fichier temporaire SQLite")?;
    tmp.write_all(db_bytes)?;
    tmp.flush()?;
    // Ferme le descripteur d'écriture Windows avant l'ouverture SQLite en lecture seule
    let temp_path = tmp.into_temp_path();

    let conn = Connection::open_with_flags(
        &temp_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .context("Ouverture base SQLite impossible")?;

    let mut tables = HashSet::new();
    {
        let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type='table'")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for r in rows {
            tables.insert(r?);
        }
    }

    if !tables.contains("NoteContentEntity") || !tables.contains("PageEntity") {
        bail!("Tables NoteContentEntity / PageEntity absentes de la base SQLite");
    }

    let mut visible_layers: HashMap<String, bool> = HashMap::new();
    if tables.contains("PageLayerEntity") {
        let mut stmt = conn.prepare("SELECT id, visible FROM PageLayerEntity")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1).unwrap_or(1) != 0))
        })?;
        for r in rows {
            let (id, vis) = r?;
            visible_layers.insert(id, vis);
        }
    }

    let (mut page_order, default_page_id) = load_note_content(&conn)?;
    let is_in_order_set: HashSet<String> = page_order.iter().cloned().collect();

    // Chargement des pages
    let mut pages_map: HashMap<String, NotePage> = HashMap::new();
    let mut created_order: Vec<(i64, String)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, paper_spec, page_orientation, paper_theme, paper_padding, \
             creation_time, is_in_trash_bin, rotation_direction_index \
             FROM PageEntity",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, i64>(5).unwrap_or(0),
                row.get::<_, i64>(6).unwrap_or(0),
                row.get::<_, i32>(7).unwrap_or(0),
            ))
        })?;

        for r in rows {
            let (
                pid,
                spec_str,
                orient_str,
                theme_str,
                pad_str,
                ctime,
                in_trash,
                rot_idx,
            ) = r?;
            if in_trash != 0 {
                continue;
            }
            if default_page_id.as_deref() == Some(pid.as_str()) && !is_in_order_set.contains(&pid)
            {
                continue;
            }

            let spec = parse_opt_json(spec_str.as_deref());
            let theme = parse_opt_json(theme_str.as_deref());
            let pad = parse_opt_json(pad_str.as_deref());

            let orient = orient_str.unwrap_or_else(|| "VERTICAL".to_string());
            let raw_w = json_f32(&spec, "preciseWidth")
                .or_else(|| json_f32(&spec, "width"))
                .unwrap_or(1240.0);
            let raw_h = json_f32(&spec, "preciseHeight")
                .or_else(|| json_f32(&spec, "height"))
                .unwrap_or(1754.0);
            let (width, height) = if orient.eq_ignore_ascii_case("HORIZONTAL") {
                (raw_h, raw_w)
            } else {
                (raw_w, raw_h)
            };

            let padding = (
                json_f32(&pad, "left").unwrap_or(0.0),
                json_f32(&pad, "top").unwrap_or(0.0),
                json_f32(&pad, "right").unwrap_or(0.0),
                json_f32(&pad, "bottom").unwrap_or(0.0),
            );

            let theme_type = theme.get("type").and_then(Value::as_str).unwrap_or("");
            let mut pdf_page_num: Option<usize> = None;
            let mut bg_image_uri: Option<String> = None;
            let mut bg_rgba = (1.0f32, 1.0f32, 1.0f32, 1.0f32);
            let mut paper_style = PaperStyleParams::default();

            if theme_type.ends_with("PdfPaperTheme") {
                if let Some(pnum) = theme.get("pageNum").and_then(Value::as_i64) {
                    if pnum >= 0 {
                        pdf_page_num = Some(pnum as usize);
                    }
                }
            } else {
                if theme_type.ends_with("LocalUriPaperTheme") {
                    bg_image_uri = theme
                        .get("uri")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            theme
                                .get("tnUri")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                        })
                        .map(str::to_string);
                }
                if let Some(c) = theme
                    .get("baseTheme")
                    .and_then(|bt| bt.get("color"))
                    .and_then(Value::as_i64)
                    .or_else(|| theme.get("color").and_then(Value::as_i64))
                {
                    bg_rgba = argb32_to_rgba(c);
                }
                if let Some(ps) = theme.get("paperStyle") {
                    paper_style = PaperStyleParams {
                        style_type: ps
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        required_item_space: json_f32(ps, "requiredItemSpace").unwrap_or(0.0),
                        left_padding: json_f32(ps, "leftPadding").unwrap_or(0.0),
                        right_padding: json_f32(ps, "rightPadding").unwrap_or(0.0),
                        top_padding: json_f32(ps, "topPadding").unwrap_or(0.0),
                        bottom_padding: json_f32(ps, "bottomPadding").unwrap_or(0.0),
                        foreground_alpha: json_f32(ps, "foregroundAlpha").unwrap_or(1.0),
                    };
                }
            }

            created_order.push((ctime, pid.clone()));
            pages_map.insert(
                pid.clone(),
                NotePage {
                    page_id: pid,
                    width,
                    height,
                    rotation_quarter_turns: rot_idx.rem_euclid(4),
                    padding,
                    paper_spec_name: spec
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    pdf_page_num,
                    bg_image_uri,
                    bg_rgba,
                    paper_style,
                    strokes: Vec::new(),
                    shapes: Vec::new(),
                    quotes: Vec::new(),
                    textboxes: Vec::new(),
                    images: Vec::new(),
                },
            );
        }
    }

    if page_order.is_empty() {
        created_order.sort_by_key(|(t, _)| *t);
        page_order = created_order.into_iter().map(|(_, pid)| pid).collect();
    }

    let is_layer_visible = |layer_id: &str| -> bool {
        if layer_id.is_empty() || layer_id == "none" {
            return true;
        }
        *visible_layers.get(layer_id).unwrap_or(&true)
    };

    // Strokes
    if tables.contains("StrokeEntity") {
        let mut stmt = conn.prepare(
            "SELECT page_id, layer_id, record_json, ink_stroke_json, ink_stroke_blob, left \
             FROM StrokeEntity ORDER BY creation_time ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut skipped = 0usize;
        while let Some(row) = rows.next()? {
            let pid: String = row.get(0)?;
            let Some(page) = pages_map.get_mut(&pid) else {
                continue;
            };
            let layer_id: String = row.get::<_, Option<String>>(1)?.unwrap_or_default();
            if !is_layer_visible(&layer_id) {
                continue;
            }
            let has_bbox = row.get_ref(5)?.as_f64().is_ok();

            let stroke_opt = if let Ok(blob) = row.get_ref(4)?.as_blob() {
                decode_ink_stroke_blob(blob, has_bbox)
            } else if let Ok(s) = row.get_ref(2)?.as_str() {
                decode_record_json_stroke(s, has_bbox)
            } else if let Ok(s) = row.get_ref(3)?.as_str() {
                decode_record_json_stroke(s, has_bbox)
            } else {
                None
            };

            match stroke_opt {
                Some(st) => page.strokes.push(st),
                None => skipped += 1,
            }
        }
        if skipped > 0 {
            doc.warnings
                .push(format!("{} tracé(s) vide(s)/malformé(s) ignoré(s).", skipped));
        }
    }

    // Shapes
    if tables.contains("ShapeEntity") {
        let mut has_line_style = false;
        {
            let mut info_stmt = conn.prepare("PRAGMA table_info(ShapeEntity)")?;
            let mut info_rows = info_stmt.query([])?;
            while let Some(ir) = info_rows.next()? {
                let col_name: String = ir.get(1)?;
                if col_name.eq_ignore_ascii_case("line_style") {
                    has_line_style = true;
                }
            }
        }
        let sql = if has_line_style {
            "SELECT page_id, color, width, points, type, layer_id, style, opacity_of_fill_color, line_style \
             FROM ShapeEntity ORDER BY creation_time ASC"
        } else {
            "SELECT page_id, color, width, points, type, layer_id, style, opacity_of_fill_color, 0 \
             FROM ShapeEntity ORDER BY creation_time ASC"
        };
        let mut stmt = conn.prepare(sql)?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let pid: String = row.get(0)?;
            let Some(page) = pages_map.get_mut(&pid) else {
                continue;
            };
            let layer_id: String = row.get::<_, Option<String>>(5)?.unwrap_or_default();
            if !is_layer_visible(&layer_id) {
                continue;
            }
            let pts_str: String = row.get::<_, Option<String>>(3)?.unwrap_or_default();
            let pts_val: Value = serde_json::from_str(&pts_str).unwrap_or(Value::Null);
            let mut pts = Vec::new();
            if let Some(arr) = pts_val.as_array() {
                for p in arr {
                    if let (Some(x), Some(y)) = (json_f32(p, "x"), json_f32(p, "y")) {
                        pts.push((x, y));
                    }
                }
            }
            if pts.len() < 2 {
                continue;
            }
            let color: i64 = row.get(1).unwrap_or(-16_777_216);
            let width: f32 = row.get::<_, f64>(2).unwrap_or(2.0) as f32;
            let shape_type: i32 = row.get(4).unwrap_or(0);
            let style: i32 = row.get(6).unwrap_or(0);
            let fill_op: f32 = (row.get::<_, i64>(7).unwrap_or(0) as f32 / 100.0).clamp(0.0, 1.0);
            let line_style: i32 = row.get(8).unwrap_or(0);
            page.shapes.push(ShapeData {
                shape_type,
                rgba: argb32_to_rgba(color),
                width: width.max(0.2),
                points: pts,
                style,
                line_style,
                fill_opacity: fill_op,
            });
        }
    }

    // Quotes
    if tables.contains("QuoteEntity") {
        let mut stmt = conn.prepare(
            "SELECT page_id, bg_color, underline_color, rect_list, layer_id \
             FROM QuoteEntity ORDER BY creation_time ASC",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let pid: String = row.get(0)?;
            let Some(page) = pages_map.get_mut(&pid) else {
                continue;
            };
            let layer_id: String = row.get::<_, Option<String>>(4)?.unwrap_or_default();
            if !is_layer_visible(&layer_id) {
                continue;
            }
            let rects_str: String = row.get::<_, Option<String>>(3)?.unwrap_or_default();
            let rects_val: Value = serde_json::from_str(&rects_str).unwrap_or(Value::Null);
            let mut rects = Vec::new();
            if let Some(arr) = rects_val.as_array() {
                for r in arr {
                    if let (Some(l), Some(t), Some(ri), Some(b)) = (
                        json_f32(r, "left"),
                        json_f32(r, "top"),
                        json_f32(r, "right"),
                        json_f32(r, "bottom"),
                    ) {
                        if ri > l && b > t {
                            rects.push((l, t, ri, b));
                        }
                    }
                }
            }
            if rects.is_empty() {
                continue;
            }
            let bg_int: i64 = row.get(1).unwrap_or(0);
            let ul_int: i64 = row.get(2).unwrap_or(0);
            page.quotes.push(QuoteData {
                bg_rgba: if bg_int != 0 {
                    argb32_to_rgba(bg_int)
                } else {
                    (0.0, 0.0, 0.0, 0.0)
                },
                underline_rgba: if ul_int != 0 {
                    argb32_to_rgba(ul_int)
                } else {
                    (0.0, 0.0, 0.0, 0.0)
                },
                rects,
            });
        }
    }

    // TextBoxes
    if tables.contains("TextBoxEntity") {
        let mut stmt = conn.prepare(
            "SELECT page_id, text, text_size, background_color, default_text_color, \
             layer_id, left, top, right, bottom FROM TextBoxEntity ORDER BY creation_time ASC",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let pid: String = row.get(0)?;
            let Some(page) = pages_map.get_mut(&pid) else {
                continue;
            };
            let layer_id: String = row.get::<_, Option<String>>(5)?.unwrap_or_default();
            if !is_layer_visible(&layer_id) {
                continue;
            }
            let text: String = row.get::<_, Option<String>>(1)?.unwrap_or_default();
            if text.is_empty() {
                continue;
            }
            let bounds = match (
                row.get::<_, Option<f64>>(6)?,
                row.get::<_, Option<f64>>(7)?,
                row.get::<_, Option<f64>>(8)?,
                row.get::<_, Option<f64>>(9)?,
            ) {
                (Some(l), Some(t), Some(r), Some(b)) => {
                    Some((l as f32, t as f32, r as f32, b as f32))
                }
                _ => None,
            };
            let bg_int: i64 = row.get(3).unwrap_or(0);
            let txt_int: i64 = row.get(4).unwrap_or(-16_777_216);
            let font_size = (row.get::<_, f64>(2).unwrap_or(24.0) as f32).max(6.0);
            page.textboxes.push(TextBoxData {
                text,
                font_size,
                text_rgba: argb32_to_rgba(txt_int),
                bg_rgba: if bg_int != 0 {
                    argb32_to_rgba(bg_int)
                } else {
                    (0.0, 0.0, 0.0, 0.0)
                },
                bounds,
            });
        }
    }

    // Images (ImageEntity)
    if tables.contains("ImageEntity") {
        let mut stmt = conn.prepare(
            "SELECT page_id, uri, layer_id, bounds, rotation, left, top, right, bottom \
             FROM ImageEntity ORDER BY creation_time ASC",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let pid: String = row.get(0)?;
            let Some(page) = pages_map.get_mut(&pid) else {
                continue;
            };
            let layer_id: String = row.get::<_, Option<String>>(2)?.unwrap_or_default();
            if !is_layer_visible(&layer_id) {
                continue;
            }
            let uri: String = row.get::<_, Option<String>>(1)?.unwrap_or_default();
            if uri.is_empty() {
                continue;
            }
            let bounds_opt = match (
                row.get::<_, Option<f64>>(5)?,
                row.get::<_, Option<f64>>(6)?,
                row.get::<_, Option<f64>>(7)?,
                row.get::<_, Option<f64>>(8)?,
            ) {
                (Some(l), Some(t), Some(r), Some(b)) if r > l && b > t => {
                    Some((l as f32, t as f32, r as f32, b as f32))
                }
                _ => {
                    let b_val = parse_opt_json(row.get::<_, Option<String>>(3)?.as_deref());
                    match (
                        json_f32(&b_val, "left"),
                        json_f32(&b_val, "top"),
                        json_f32(&b_val, "right"),
                        json_f32(&b_val, "bottom"),
                    ) {
                        (Some(l), Some(t), Some(r), Some(b)) if r > l && b > t => Some((l, t, r, b)),
                        _ => None,
                    }
                }
            };
            let Some(bounds) = bounds_opt else {
                continue;
            };
            let rot_deg = row.get::<_, Option<f64>>(4)?.unwrap_or(0.0) as f32;
            page.images.push(ImageOverlayData {
                uri,
                bounds,
                rotation_deg: rot_deg,
            });
        }
    }

    doc.pages = page_order
        .into_iter()
        .filter_map(|pid| pages_map.remove(&pid))
        .collect();
    Ok(())
}

fn load_note_content(conn: &Connection) -> Result<(Vec<String>, Option<String>)> {
    let mut stmt =
        conn.prepare("SELECT page_list, default_page_id FROM NoteContentEntity LIMIT 1")?;
    let mut rows = stmt.query([])?;
    let Some(row) = rows.next()? else {
        return Ok((Vec::new(), None));
    };
    let page_list_str: Option<String> = row.get(0)?;
    let default_id: Option<String> = row.get(1)?;
    let mut order = Vec::new();
    if let Some(s) = page_list_str {
        if let Ok(Value::Array(arr)) = serde_json::from_str(&s) {
            for item in arr {
                if let Some(pid) = item.as_str() {
                    order.push(pid.to_string());
                }
            }
        }
    }
    Ok((order, default_id))
}

fn parse_opt_json(s: Option<&str>) -> Value {
    s.and_then(|txt| serde_json::from_str(txt).ok())
        .unwrap_or(Value::Null)
}

fn json_f32(v: &Value, key: &str) -> Option<f32> {
    v.get(key).and_then(Value::as_f64).map(|x| x as f32)
}
