use std::collections::HashMap;
use std::io::{Cursor, Write};

use flate2::write::ZlibEncoder;
use flate2::Compression;

#[derive(Debug, Clone)]
pub struct PreparedPdfImage {
    pub width: u32,
    pub height: u32,
    pub color_space: &'static str, // "DeviceRGB" | "DeviceGray" | "DeviceCMYK"
    pub filter: &'static str,      // "DCTDecode" | "FlateDecode"
    pub data: Vec<u8>,
    pub smask_flate: Option<Vec<u8>>,
    pub exif_orientation: u16, // 1..=8
    pub invert_cmyk: bool,
}

/// Résout l'entrée binaire d'une image stockée dans l'archive `.dbfile` à partir d'une URI Android.
pub fn resolve_image_asset<'a>(
    assets: &'a HashMap<String, Vec<u8>>,
    uri: &str,
) -> Option<&'a [u8]> {
    if assets.is_empty() || uri.is_empty() {
        return None;
    }
    if let Some(exact) = assets.get(uri) {
        return Some(exact.as_slice());
    }
    let clean = uri.split('?').next().unwrap_or(uri);
    let base = clean.rsplit('/').next().unwrap_or(clean);
    if base.is_empty() {
        return None;
    }

    let candidates = [
        format!("note_local_uri_theme_{}", base),
        format!("note_image_{}", base),
        base.to_string(),
    ];
    for c in &candidates {
        if let Some(bytes) = assets.get(c) {
            return Some(bytes.as_slice());
        }
    }

    let suffix_under = format!("_{}", base.to_ascii_lowercase());
    let suffix_slash = format!("/{}", base.to_ascii_lowercase());
    let base_lower = base.to_ascii_lowercase();
    for (k, v) in assets {
        let kl = k.to_ascii_lowercase();
        if kl == base_lower || kl.ends_with(&suffix_under) || kl.ends_with(&suffix_slash) {
            return Some(v.as_slice());
        }
    }
    None
}

/// Prépare une image JPEG (passthrough `/DCTDecode` ultra-rapide) ou PNG (`/FlateDecode` + `/SMask`).
pub fn prepare_pdf_image(raw: &[u8]) -> Option<PreparedPdfImage> {
    if raw.len() >= 4 && raw[0] == 0xFF && raw[1] == 0xD8 {
        return parse_jpeg_image(raw);
    }
    if raw.len() >= 8 && &raw[..8] == b"\x89PNG\r\n\x1a\n" {
        return decode_png_image(raw);
    }
    None
}

fn parse_jpeg_image(raw: &[u8]) -> Option<PreparedPdfImage> {
    let len = raw.len();
    let mut i = 2usize;
    let mut dims: Option<(u32, u32, u8)> = None;
    let mut exif_orientation: u16 = 1;

    while i + 4 <= len {
        if raw[i] != 0xFF {
            break;
        }
        while i < len && raw[i] == 0xFF {
            i += 1;
        }
        if i >= len {
            break;
        }
        let marker = raw[i];
        i += 1;

        if marker == 0xD9 || marker == 0xDA {
            // EOI ou SOS : fin des en-têtes
            break;
        }
        if marker == 0xD8 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue;
        }
        if i + 2 > len {
            break;
        }
        let seg_len = u16::from_be_bytes([raw[i], raw[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > len {
            break;
        }
        let seg = &raw[i + 2..i + seg_len];

        // SOF0, SOF1, SOF2 (baseline, extended, progressive)
        if matches!(marker, 0xC0 | 0xC1 | 0xC2) && seg.len() >= 6 {
            let h = u16::from_be_bytes([seg[1], seg[2]]) as u32;
            let w = u16::from_be_bytes([seg[3], seg[4]]) as u32;
            let comps = seg[5];
            if w > 0 && h > 0 {
                dims = Some((w, h, comps));
            }
        } else if marker == 0xE1 && seg.len() > 14 && &seg[..6] == b"Exif\0\0" {
            if let Some(orient) = parse_exif_orientation(&seg[6..]) {
                exif_orientation = orient;
            }
        }

        i += seg_len;
    }

    let (width, height, comps) = dims?;
    let (color_space, invert_cmyk) = match comps {
        1 => ("DeviceGray", false),
        4 => ("DeviceCMYK", true),
        _ => ("DeviceRGB", false),
    };

    Some(PreparedPdfImage {
        width,
        height,
        color_space,
        filter: "DCTDecode",
        data: raw.to_vec(),
        smask_flate: None,
        exif_orientation,
        invert_cmyk,
    })
}

fn parse_exif_orientation(tiff: &[u8]) -> Option<u16> {
    if tiff.len() < 8 {
        return None;
    }
    let little = match &tiff[..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let read_u16 = |off: usize| -> Option<u16> {
        let s = tiff.get(off..off + 2)?;
        Some(if little {
            u16::from_le_bytes([s[0], s[1]])
        } else {
            u16::from_be_bytes([s[0], s[1]])
        })
    };
    let read_u32 = |off: usize| -> Option<u32> {
        let s = tiff.get(off..off + 4)?;
        Some(if little {
            u32::from_le_bytes([s[0], s[1], s[2], s[3]])
        } else {
            u32::from_be_bytes([s[0], s[1], s[2], s[3]])
        })
    };

    let ifd_off = read_u32(4)? as usize;
    let count = read_u16(ifd_off)? as usize;
    for k in 0..count {
        let ent = ifd_off + 2 + k * 12;
        if ent + 12 > tiff.len() {
            break;
        }
        let tag = read_u16(ent)?;
        if tag == 0x0112 {
            let val = read_u16(ent + 8)?;
            if (1..=8).contains(&val) {
                return Some(val);
            }
        }
    }
    None
}

fn decode_png_image(raw: &[u8]) -> Option<PreparedPdfImage> {
    let mut decoder = png::Decoder::new(Cursor::new(raw));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let pixels = &buf[..info.buffer_size()];

    let width = info.width;
    let height = info.height;
    let (color_space, rgb_or_gray, alpha_opt) = match info.color_type {
        png::ColorType::Rgb => ("DeviceRGB", pixels.to_vec(), None),
        png::ColorType::Grayscale => ("DeviceGray", pixels.to_vec(), None),
        png::ColorType::Rgba => {
            let n_px = (width as usize) * (height as usize);
            let mut rgb = Vec::with_capacity(n_px * 3);
            let mut alpha = Vec::with_capacity(n_px);
            let mut has_transparency = false;
            for ch in pixels.chunks_exact(4) {
                rgb.extend_from_slice(&ch[..3]);
                alpha.push(ch[3]);
                if ch[3] < 255 {
                    has_transparency = true;
                }
            }
            ("DeviceRGB", rgb, has_transparency.then_some(alpha))
        }
        png::ColorType::GrayscaleAlpha => {
            let n_px = (width as usize) * (height as usize);
            let mut gray = Vec::with_capacity(n_px);
            let mut alpha = Vec::with_capacity(n_px);
            let mut has_transparency = false;
            for ch in pixels.chunks_exact(2) {
                gray.push(ch[0]);
                alpha.push(ch[1]);
                if ch[1] < 255 {
                    has_transparency = true;
                }
            }
            ("DeviceGray", gray, has_transparency.then_some(alpha))
        }
        _ => return None,
    };

    let data = zlib_compress(&rgb_or_gray)?;
    let smask_flate = match alpha_opt {
        Some(a) => zlib_compress(&a),
        None => None,
    };

    Some(PreparedPdfImage {
        width,
        height,
        color_space,
        filter: "FlateDecode",
        data,
        smask_flate,
        exif_orientation: 1,
        invert_cmyk: false,
    })
}

fn zlib_compress(data: &[u8]) -> Option<Vec<u8>> {
    let mut enc = ZlibEncoder::new(Vec::with_capacity(data.len() / 2), Compression::fast());
    enc.write_all(data).ok()?;
    enc.finish().ok()
}

/// Retourne la matrice PDF `cm` (`[a, b, c, d, e, f]`) plaçant l'image unité [0..1]×[0..1]
/// dans le rectangle `(x, y, w, h)` en tenant compte de l'orientation EXIF `1..=8`.
pub fn exif_placement_ctm(x: f32, y: f32, w: f32, h: f32, orientation: u16) -> [f32; 6] {
    match orientation {
        2 => [-w, 0.0, 0.0, h, x + w, y],
        3 => [-w, 0.0, 0.0, -h, x + w, y + h],
        4 => [w, 0.0, 0.0, -h, x, y + h],
        5 => [0.0, -h, -w, 0.0, x + w, y + h],
        6 => [0.0, -h, w, 0.0, x, y + h],
        7 => [0.0, h, w, 0.0, x, y],
        8 => [0.0, h, -w, 0.0, x + w, y],
        _ => [w, 0.0, 0.0, h, x, y],
    }
}
