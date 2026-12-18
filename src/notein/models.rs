use std::collections::HashMap;
use std::path::PathBuf;

pub const NOTEIN_STANDARD_DPI: f32 = 150.0;
pub const PDF_POINTS_PER_INCH: f32 = 72.0;
pub const STANDARD_PX_TO_PT: f32 = PDF_POINTS_PER_INCH / NOTEIN_STANDARD_DPI; // 0.48

pub const ZIP_MAGIC: &[u8; 4] = b"PK\x03\x04";
pub const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
pub const PDF_MAGIC: &[u8; 5] = b"%PDF-";
pub const PDF_EOF_MARKER: &[u8; 5] = b"%%EOF";

pub type Rgba = (f32, f32, f32, f32);
pub type Mat3 = [f32; 9];

pub const IDENTITY_MAT3: Mat3 = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];

#[inline]
pub fn argb32_to_rgba(color_int: i64) -> Rgba {
    let u = (color_int as u64) & 0xFFFF_FFFF;
    let a = ((u >> 24) & 0xFF) as f32 / 255.0;
    let r = ((u >> 16) & 0xFF) as f32 / 255.0;
    let g = ((u >> 8) & 0xFF) as f32 / 255.0;
    let b = (u & 0xFF) as f32 / 255.0;
    (r, g, b, a)
}

#[inline]
pub fn argb32_to_hex(color_int: i64) -> String {
    let rgb = (color_int as u64) & 0x00FF_FFFF;
    format!("#{:06x}", rgb)
}

#[inline]
pub fn colorlong_to_rgba(color_val: u64) -> Rgba {
    if color_val == 0 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let argb32 = if color_val > 0xFFFF_FFFF {
        ((color_val >> 32) & 0xFFFF_FFFF) as i64
    } else {
        (color_val & 0xFFFF_FFFF) as i64
    };
    argb32_to_rgba(argb32)
}

#[inline]
pub fn mat3_mul(a: &Mat3, b: &Mat3) -> Mat3 {
    [
        a[0] * b[0] + a[1] * b[3] + a[2] * b[6],
        a[0] * b[1] + a[1] * b[4] + a[2] * b[7],
        a[0] * b[2] + a[1] * b[5] + a[2] * b[8],
        a[3] * b[0] + a[4] * b[3] + a[5] * b[6],
        a[3] * b[1] + a[4] * b[4] + a[5] * b[7],
        a[3] * b[2] + a[4] * b[5] + a[5] * b[8],
        a[6] * b[0] + a[7] * b[3] + a[8] * b[6],
        a[6] * b[1] + a[7] * b[4] + a[8] * b[7],
        a[6] * b[2] + a[7] * b[5] + a[8] * b[8],
    ]
}

#[inline]
pub fn apply_mat3(m: &Mat3, x: f32, y: f32) -> (f32, f32) {
    (m[0] * x + m[1] * y + m[2], m[3] * x + m[4] * y + m[5])
}

#[inline]
pub fn mat3_scale_factor(m: &Mat3) -> f32 {
    let det = (m[0] * m[4] - m[1] * m[3]).abs();
    if det > 1e-12 {
        det.sqrt()
    } else {
        1.0
    }
}

pub fn sanitize_filename(name: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (ch as u32) < 32 {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim_matches(|c: char| c == ' ' || c == '.');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct StrokePoint {
    pub x: f32,
    pub y: f32,
    pub pressure: f32,
}

#[derive(Debug, Clone)]
pub struct StrokeData {
    pub rgba: Rgba,
    pub base_width: f32,
    pub points: Vec<StrokePoint>,
    pub is_highlighter: bool,
    pub is_chisel_highlighter: bool,
    pub is_pressure_sensitive: bool,
    pub has_sql_bbox: bool,
    pub line_style: i32,
}

#[derive(Debug, Clone)]
pub struct ShapeData {
    pub shape_type: i32,
    pub rgba: Rgba,
    pub width: f32,
    pub points: Vec<(f32, f32)>,
    pub style: i32,
    pub line_style: i32,
    pub fill_opacity: f32,
}

#[derive(Debug, Clone)]
pub struct QuoteData {
    pub bg_rgba: Rgba,
    pub underline_rgba: Rgba,
    pub rects: Vec<(f32, f32, f32, f32)>, // (left, top, right, bottom)
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct TextBoxData {
    pub text: String,
    pub font_size: f32,
    pub text_rgba: Rgba,
    pub bg_rgba: Rgba,
    pub bounds: Option<(f32, f32, f32, f32)>,
}

#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct PaperStyleParams {
    pub style_type: String,
    pub required_item_space: f32,
    pub left_padding: f32,
    pub right_padding: f32,
    pub top_padding: f32,
    pub bottom_padding: f32,
    pub foreground_alpha: f32,
}

#[derive(Debug, Clone)]
pub struct ImageOverlayData {
    pub uri: String,
    pub bounds: (f32, f32, f32, f32), // (left, top, right, bottom)
    pub rotation_deg: f32,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct NotePage {
    pub page_id: String,
    pub width: f32,
    pub height: f32,
    pub rotation_quarter_turns: i32,
    pub padding: (f32, f32, f32, f32), // (left, top, right, bottom)
    pub paper_spec_name: String,
    pub pdf_page_num: Option<usize>,
    pub bg_image_uri: Option<String>,
    pub bg_rgba: Rgba,
    pub paper_style: PaperStyleParams,
    pub strokes: Vec<StrokeData>,
    pub shapes: Vec<ShapeData>,
    pub quotes: Vec<QuoteData>,
    pub textboxes: Vec<TextBoxData>,
    pub images: Vec<ImageOverlayData>,
}

#[derive(Debug)]
#[allow(dead_code)]
pub struct NoteinDocument {
    pub source_path: PathBuf,
    pub note_id: String,
    pub title: String,
    pub embedded_pdf_bytes: Option<Vec<u8>>,
    pub image_assets: HashMap<String, Vec<u8>>,
    pub pages: Vec<NotePage>,
    pub warnings: Vec<String>,
}

impl NoteinDocument {
    pub fn has_visual_modifications_over_pdf(&self, pdf_page_count: usize) -> bool {
        if self.pages.is_empty() {
            return false;
        }
        if self.pages.len() != pdf_page_count {
            return true;
        }
        for (expected_idx, page) in self.pages.iter().enumerate() {
            if page.pdf_page_num != Some(expected_idx) {
                return true;
            }
            if page.rotation_quarter_turns.rem_euclid(4) != 0 {
                return true;
            }
            let (l, t, r, b) = page.padding;
            if l.abs() > 1e-3 || t.abs() > 1e-3 || r.abs() > 1e-3 || b.abs() > 1e-3 {
                return true;
            }
            if page.bg_image_uri.is_some()
                || !page.images.is_empty()
                || !page.strokes.is_empty()
                || !page.shapes.is_empty()
                || !page.quotes.is_empty()
                || !page.textboxes.is_empty()
            {
                return true;
            }
        }
        false
    }
}
