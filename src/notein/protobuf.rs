use serde_json::Value;

use super::models::{
    apply_mat3, argb32_to_rgba, colorlong_to_rgba, mat3_mul, mat3_scale_factor, Mat3, StrokeData,
    StrokePoint, IDENTITY_MAT3,
};

#[inline]
pub fn decode_varint(buf: &[u8], pos: &mut usize) -> Result<u64, &'static str> {
    let mut result: u64 = 0;
    let mut shift: u32 = 0;
    let len = buf.len();
    loop {
        if *pos >= len {
            return Err("Truncated protobuf varint");
        }
        let byte = buf[*pos];
        *pos += 1;
        result |= ((byte & 0x7F) as u64) << shift;
        if (byte & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
        if shift > 63 {
            return Err("Invalid protobuf varint (> 10 bytes)");
        }
    }
}

#[inline]
fn read_f32_le(slice: &[u8]) -> f32 {
    f32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])
}

#[inline]
fn read_mat3_le(slice: &[u8]) -> Mat3 {
    let mut m = IDENTITY_MAT3;
    for (i, chunk) in slice.chunks_exact(4).take(9).enumerate() {
        m[i] = read_f32_le(chunk);
    }
    m
}

fn parse_brush_prop_entry(slice: &[u8]) -> Option<(&str, f32)> {
    let mut pos = 0usize;
    let end = slice.len();
    let mut key: Option<&str> = None;
    let mut val: Option<f32> = None;
    while pos < end {
        let tag = decode_varint(slice, &mut pos).ok()?;
        let field_num = tag >> 3;
        let wire_type = tag & 0x07;
        match wire_type {
            0 => {
                let _ = decode_varint(slice, &mut pos).ok()?;
            }
            1 => {
                if pos + 8 > end {
                    return None;
                }
                pos += 8;
            }
            2 => {
                let sz = decode_varint(slice, &mut pos).ok()? as usize;
                if pos + sz > end {
                    return None;
                }
                if field_num == 1 {
                    key = std::str::from_utf8(&slice[pos..pos + sz]).ok();
                }
                pos += sz;
            }
            5 => {
                if pos + 4 > end {
                    return None;
                }
                if field_num == 2 {
                    val = Some(read_f32_le(&slice[pos..pos + 4]));
                }
                pos += 4;
            }
            _ => return None,
        }
    }
    Some((key?, val?))
}

/// Décodeur wire-format Protobuf zero-copy pour `StrokeEntity.ink_stroke_blob`.
pub fn decode_ink_stroke_blob(blob: &[u8], has_sql_bbox: bool) -> Option<StrokeData> {
    let mut pos = 0usize;
    let end = blob.len();

    let mut brush_size: f32 = 4.0;
    let mut rgba = (0.0f32, 0.0f32, 0.0f32, 1.0f32);
    let mut brush_type: &str = "notein-fountain-v2";
    let mut line_style: i32 = 0;
    let mut xy_slice: &[u8] = &[];
    let mut attr_slice: &[u8] = &[];
    let mut m12: Mat3 = IDENTITY_MAT3;
    let mut m13: Mat3 = IDENTITY_MAT3;

    while pos < end {
        let tag = decode_varint(blob, &mut pos).ok()?;
        let field_num = tag >> 3;
        let wire_type = tag & 0x07;
        if field_num == 0 {
            return None;
        }
        match wire_type {
            0 => {
                let val = decode_varint(blob, &mut pos).ok()?;
                if field_num == 5 {
                    rgba = colorlong_to_rgba(val);
                }
            }
            1 => {
                if pos + 8 > end {
                    return None;
                }
                pos += 8;
            }
            2 => {
                let size = decode_varint(blob, &mut pos).ok()? as usize;
                if pos + size > end {
                    return None;
                }
                let slice = &blob[pos..pos + size];
                pos += size;
                match field_num {
                    7 => {
                        if let Ok(s) = std::str::from_utf8(slice) {
                            brush_type = s;
                        }
                    }
                    10 => xy_slice = slice,
                    11 => attr_slice = slice,
                    12 if size == 36 => m12 = read_mat3_le(slice),
                    13 if size == 36 => m13 = read_mat3_le(slice),
                    14 => {
                        if let Some(("line_style", v)) = parse_brush_prop_entry(slice) {
                            line_style = v.round() as i32;
                        }
                    }
                    _ => {}
                }
            }
            5 => {
                if pos + 4 > end {
                    return None;
                }
                if field_num == 4 {
                    brush_size = read_f32_le(&blob[pos..pos + 4]);
                }
                pos += 4;
            }
            _ => return None,
        }
    }

    let n_floats = xy_slice.len() / 4;
    let n_pts = n_floats / 2;
    if n_pts == 0 {
        return None;
    }

    let transform = mat3_mul(&m13, &m12);
    let scale = mat3_scale_factor(&transform);
    let has_full_attrs = attr_slice.len() >= n_pts * 20; // 5 * 4 octets par point

    let mut points = Vec::with_capacity(n_pts);
    for i in 0..n_pts {
        let xy_off = i * 8;
        let rx = read_f32_le(&xy_slice[xy_off..xy_off + 4]);
        let ry = read_f32_le(&xy_slice[xy_off + 4..xy_off + 8]);
        let (px, py) = apply_mat3(&transform, rx, ry);
        if !px.is_finite() || !py.is_finite() {
            continue;
        }
        let pressure = if has_full_attrs {
            let p_off = i * 20 + 4; // 2e float = pressure
            read_f32_le(&attr_slice[p_off..p_off + 4]).clamp(0.0, 1.0)
        } else {
            0.5
        };
        points.push(StrokePoint {
            x: px,
            y: py,
            pressure,
        });
    }

    if points.is_empty() {
        return None;
    }

    let bt_lower = brush_type.to_ascii_lowercase();
    let is_highlighter =
        bt_lower.contains("highlight") || bt_lower.contains("marker") || rgba.3 < 0.85;
    let is_pressure_sensitive =
        !is_highlighter && !bt_lower.contains("ball") && !bt_lower.contains("mono");

    Some(StrokeData {
        rgba,
        base_width: (brush_size * scale).max(0.1),
        points,
        is_highlighter,
        is_chisel_highlighter: false,
        is_pressure_sensitive,
        has_sql_bbox,
        line_style,
    })
}

/// Décode un tracé JSON (`StrokeEntity.record_json` ou `ink_stroke_json`).
pub fn decode_record_json_stroke(json_str: &str, has_sql_bbox: bool) -> Option<StrokeData> {
    let v: Value = serde_json::from_str(json_str).ok()?;
    let raw_pts = v.get("points")?.as_array()?;
    if raw_pts.is_empty() {
        return None;
    }

    let stroke_type = v.get("type").and_then(Value::as_i64).unwrap_or(0);
    let color_int = v.get("color").and_then(Value::as_i64).unwrap_or(-16_777_216);
    let rgba = argb32_to_rgba(color_int);
    let width = v.get("width").and_then(Value::as_f64).unwrap_or(4.0) as f32;

    let is_highlighter = matches!(stroke_type, 2 | 3 | 9) || rgba.3 < 0.85;

    let mut points = Vec::with_capacity(raw_pts.len());
    for pt in raw_pts {
        let x = pt.get("x").and_then(Value::as_f64).unwrap_or(0.0) as f32;
        let y = pt.get("y").and_then(Value::as_f64).unwrap_or(0.0) as f32;
        let p = pt.get("p").and_then(Value::as_f64).unwrap_or(1.0) as f32;
        if x.is_finite() && y.is_finite() {
            points.push(StrokePoint {
                x,
                y,
                pressure: p.clamp(0.0, 1.0),
            });
        }
    }

    if points.is_empty() {
        return None;
    }

    Some(StrokeData {
        rgba,
        base_width: width.max(0.1),
        points,
        is_highlighter,
        is_chisel_highlighter: stroke_type == 9,
        is_pressure_sensitive: !is_highlighter,
        has_sql_bbox,
        line_style: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_colorlong_black() {
        let rgba = colorlong_to_rgba(0xFF00_0000_0000_0000);
        assert_eq!(rgba, (0.0, 0.0, 0.0, 1.0));
    }

    #[test]
    fn test_record_json_highlighter() {
        let js = r#"{"type":9,"color":-466044,"width":26.17,"points":[{"x":10.0,"y":20.0,"p":1.0},{"x":50.0,"y":20.0,"p":1.0}]}"#;
        let st = decode_record_json_stroke(js, true).unwrap();
        assert!(st.is_highlighter);
        assert!(st.is_chisel_highlighter);
        assert!(!st.is_pressure_sensitive);
        assert!((st.rgba.3 - 1.0).abs() < 1e-4);
        assert_eq!(st.points.len(), 2);
    }
}
