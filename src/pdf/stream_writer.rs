use std::io::Write;

use flate2::write::ZlibEncoder;
use flate2::Compression;

use crate::notein::geometry::{build_ribbon_polygon, split_active_segments};
use crate::notein::models::{NotePage, QuoteData, ShapeData, StrokeData, STANDARD_PX_TO_PT};
use crate::pdf::images::exif_placement_ctm;

#[derive(Debug, Default)]
pub struct PageImageRefs {
    pub bg_image: Option<(String, u16)>,
    pub overlays: Vec<(String, (f32, f32, f32, f32), f32, u16)>,
}

/// Formate rapidement un flottant à 2 décimales dans un tampon ASCII sans std::fmt.
#[inline]
fn push_f2(buf: &mut Vec<u8>, val: f32) {
    if !val.is_finite() {
        buf.extend_from_slice(b"0");
        return;
    }
    let scaled = (val as f64 * 100.0).round() as i64;
    if scaled < 0 {
        buf.push(b'-');
    }
    let abs = scaled.unsigned_abs();
    let int_part = abs / 100;
    let frac_part = (abs % 100) as u8;
    push_u64(buf, int_part);
    if frac_part != 0 {
        buf.push(b'.');
        buf.push(b'0' + (frac_part / 10));
        let rem = frac_part % 10;
        if rem != 0 {
            buf.push(b'0' + rem);
        }
    }
}

/// Formate une composante couleur [0..1] à 3 décimales.
#[inline]
fn push_c3(buf: &mut Vec<u8>, val: f32) {
    let clamped = val.clamp(0.0, 1.0);
    let scaled = (clamped * 1000.0).round() as u64;
    if scaled >= 1000 {
        buf.push(b'1');
    } else if scaled == 0 {
        buf.push(b'0');
    } else {
        buf.extend_from_slice(b"0.");
        buf.push(b'0' + ((scaled / 100) % 10) as u8);
        buf.push(b'0' + ((scaled / 10) % 10) as u8);
        buf.push(b'0' + (scaled % 10) as u8);
    }
}

#[inline]
fn push_u64(buf: &mut Vec<u8>, mut n: u64) {
    if n == 0 {
        buf.push(b'0');
        return;
    }
    let mut tmp = [0u8; 20];
    let mut i = 20;
    while n > 0 {
        i -= 1;
        tmp[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    buf.extend_from_slice(&tmp[i..]);
}

#[inline]
fn push_rgb_fill(buf: &mut Vec<u8>, r: f32, g: f32, b: f32) {
    push_c3(buf, r);
    buf.push(b' ');
    push_c3(buf, g);
    buf.push(b' ');
    push_c3(buf, b);
    buf.extend_from_slice(b" rg\n");
}

#[inline]
fn push_rgb_stroke(buf: &mut Vec<u8>, r: f32, g: f32, b: f32) {
    push_c3(buf, r);
    buf.push(b' ');
    push_c3(buf, g);
    buf.push(b' ');
    push_c3(buf, b);
    buf.extend_from_slice(b" RG\n");
}

#[derive(Clone, Copy)]
struct CoordMapper {
    x0: f32,
    y_top: f32,
    sx: f32,
    sy: f32,
    ox: f32,
    oy: f32,
    s_avg: f32,
}

impl CoordMapper {
    fn new(pdf_x0: f32, pdf_y0: f32, pdf_w: f32, pdf_h: f32, page: &NotePage) -> Self {
        let total_nw = page.width + page.padding.0 + page.padding.2;
        let total_nh = page.height + page.padding.1 + page.padding.3;
        let sx = if total_nw > 0.0 {
            pdf_w / total_nw
        } else {
            STANDARD_PX_TO_PT
        };
        let sy = if total_nh > 0.0 {
            pdf_h / total_nh
        } else {
            STANDARD_PX_TO_PT
        };
        let ox = page.padding.0 * sx;
        let oy = page.padding.1 * sy;
        Self {
            x0: pdf_x0,
            y_top: pdf_y0 + pdf_h,
            sx,
            sy,
            ox,
            oy,
            s_avg: 0.5 * (sx + sy),
        }
    }

    #[inline]
    fn map(&self, nx: f32, ny: f32) -> (f32, f32) {
        (self.x0 + self.ox + nx * self.sx, self.y_top - (self.oy + ny * self.sy))
    }
}

/// Génère et compresse (`FlateDecode`) le flux PDF d'une page (fond optionnel + annotations).
/// Retourne `None` si la page n'a strictement rien à dessiner (ex. page PDF sans annotation).
pub fn render_compressed_page_stream(
    page: &NotePage,
    pdf_x0: f32,
    pdf_y0: f32,
    pdf_w: f32,
    pdf_h: f32,
    is_pdf_backed: bool,
    render_background: bool,
    image_refs: &PageImageRefs,
) -> Option<Vec<u8>> {
    let has_bg_img = image_refs.bg_image.is_some();
    let has_overlay_imgs = !image_refs.overlays.is_empty();
    let need_bg = !is_pdf_backed && (render_background || has_bg_img);
    if !need_bg
        && !has_overlay_imgs
        && page.quotes.is_empty()
        && page.strokes.is_empty()
        && page.shapes.is_empty()
    {
        return None;
    }

    // Estimation de capacité pour éviter les réallocations sur les pages denses
    let est_cap = 512 + page.strokes.len() * 320 + page.quotes.len() * 96;
    let mut buf = Vec::with_capacity(est_cap);
    let mapper = CoordMapper::new(pdf_x0, pdf_y0, pdf_w, pdf_h, page);

    buf.extend_from_slice(b"q\n1 J 1 j\n");

    if need_bg {
        draw_paper_background(
            &mut buf,
            page,
            pdf_x0,
            pdf_y0,
            pdf_w,
            pdf_h,
            &mapper,
            render_background,
            image_refs.bg_image.as_ref(),
        );
    }

    if has_overlay_imgs {
        draw_overlay_images(&mut buf, &image_refs.overlays, &mapper);
    }

    if !page.quotes.is_empty() {
        draw_quotes(&mut buf, &page.quotes, &mapper);
    }

    // 1. Surligneurs (mode Multiply semi-transparent /GSM)
    let mut active_gs: &[u8] = b"";
    for stroke in &page.strokes {
        if stroke.is_highlighter {
            if active_gs != b"/GSM" {
                buf.extend_from_slice(b"/GSM gs\n");
                active_gs = b"/GSM";
            }
            draw_stroke(&mut buf, stroke, &mapper);
        }
    }

    // 2. Formes géométriques (mode normal /GSN)
    if !page.shapes.is_empty() {
        if active_gs != b"/GSN" {
            buf.extend_from_slice(b"/GSN gs\n");
            active_gs = b"/GSN";
        }
        for sh in &page.shapes {
            draw_shape(&mut buf, sh, &mapper);
        }
    }

    // 3. Tracés d'encre principaux (mode normal /GSN)
    for stroke in &page.strokes {
        if !stroke.is_highlighter {
            if active_gs != b"/GSN" {
                buf.extend_from_slice(b"/GSN gs\n");
                active_gs = b"/GSN";
            }
            draw_stroke(&mut buf, stroke, &mapper);
        }
    }

    buf.extend_from_slice(b"Q\n");

    let mut encoder = ZlibEncoder::new(Vec::with_capacity(buf.len() / 3), Compression::fast());
    encoder.write_all(&buf).ok()?;
    encoder.finish().ok()
}

fn push_cm_and_do(buf: &mut Vec<u8>, m: [f32; 6], name: &str) {
    buf.extend_from_slice(b"q\n");
    for (idx, val) in m.iter().enumerate() {
        if idx > 0 {
            buf.push(b' ');
        }
        push_f2(buf, *val);
    }
    buf.extend_from_slice(b" cm\n/");
    buf.extend_from_slice(name.as_bytes());
    buf.extend_from_slice(b" Do\nQ\n");
}

fn draw_overlay_images(
    buf: &mut Vec<u8>,
    overlays: &[(String, (f32, f32, f32, f32), f32, u16)],
    mapper: &CoordMapper,
) {
    buf.extend_from_slice(b"/GSN gs\n");
    for (name, (l, t, r, b), rot_deg, exif_orient) in overlays {
        let (x0, y_top) = mapper.map(*l, *t);
        let (x1, y_bot) = mapper.map(*r, *b);
        let rw = (x1 - x0).abs();
        let rh = (y_top - y_bot).abs();
        if rw < 0.5 || rh < 0.5 {
            continue;
        }
        let bx = x0.min(x1);
        let by = y_bot.min(y_top);

        if rot_deg.abs() > 0.05 {
            let cx = bx + rw * 0.5;
            let cy = by + rh * 0.5;
            let rad = -rot_deg.to_radians();
            let c = rad.cos();
            let s = rad.sin();
            buf.extend_from_slice(b"q\n");
            push_f2(buf, c);
            buf.push(b' ');
            push_f2(buf, s);
            buf.push(b' ');
            push_f2(buf, -s);
            buf.push(b' ');
            push_f2(buf, c);
            buf.push(b' ');
            push_f2(buf, cx - c * cx + s * cy);
            buf.push(b' ');
            push_f2(buf, cy - s * cx - c * cy);
            buf.extend_from_slice(b" cm\n");
            let m = exif_placement_ctm(bx, by, rw, rh, *exif_orient);
            push_cm_and_do(buf, m, name);
            buf.extend_from_slice(b"Q\n");
        } else {
            let m = exif_placement_ctm(bx, by, rw, rh, *exif_orient);
            push_cm_and_do(buf, m, name);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_paper_background(
    buf: &mut Vec<u8>,
    page: &NotePage,
    pdf_x0: f32,
    pdf_y0: f32,
    pdf_w: f32,
    pdf_h: f32,
    mapper: &CoordMapper,
    render_background: bool,
    bg_image: Option<&(String, u16)>,
) {
    let (r, g, b, a) = page.bg_rgba;
    buf.extend_from_slice(b"/GSN gs\n");
    if render_background && a > 0.01 && (r < 0.999 || g < 0.999 || b < 0.999) {
        push_rgb_fill(buf, r, g, b);
        push_f2(buf, pdf_x0);
        buf.push(b' ');
        push_f2(buf, pdf_y0);
        buf.push(b' ');
        push_f2(buf, pdf_w);
        buf.push(b' ');
        push_f2(buf, pdf_h);
        buf.extend_from_slice(b" re f\n");
    }

    if let Some((img_name, exif_orient)) = bg_image {
        let (ix0, iy_top) = mapper.map(0.0, 0.0);
        let (ix1, iy_bot) = mapper.map(page.width, page.height);
        let iw = (ix1 - ix0).abs().max(1.0);
        let ih = (iy_top - iy_bot).abs().max(1.0);
        let m = exif_placement_ctm(ix0.min(ix1), iy_bot.min(iy_top), iw, ih, *exif_orient);
        push_cm_and_do(buf, m, img_name);
    }

    if !render_background {
        return;
    }

    let ps = &page.paper_style;
    let space = ps.required_item_space;
    if space <= 1.0 {
        return;
    }

    let style_name = ps.style_type.rsplit('.').next().unwrap_or(&ps.style_type);
    let x0 = ps.left_padding;
    let x1 = (page.width - ps.right_padding).max(x0);
    let y0 = ps.top_padding;
    let y1 = (page.height - ps.bottom_padding).max(y0);

    let (lr, lg, lb) = if (r + g + b) > 1.5 {
        (0.80, 0.81, 0.83)
    } else {
        (0.35, 0.35, 0.38)
    };

    buf.extend_from_slice(b"/GSG gs\n");

    let is_grid = style_name.contains("Square") || style_name.contains("Grid");
    let is_line = style_name.contains("Line");
    let is_dot = style_name.contains("Dot");

    if is_grid || is_line {
        push_rgb_stroke(buf, lr, lg, lb);
        buf.extend_from_slice(b"0.45 w\n");

        if is_grid {
            let mut x = x0;
            while x <= x1 + 0.5 {
                let (px0, py0) = mapper.map(x, y0);
                let (px1, py1) = mapper.map(x, y1);
                push_f2(buf, px0);
                buf.push(b' ');
                push_f2(buf, py0);
                buf.extend_from_slice(b" m ");
                push_f2(buf, px1);
                buf.push(b' ');
                push_f2(buf, py1);
                buf.extend_from_slice(b" l\n");
                x += space;
            }
        }

        let mut y = y0;
        while y <= y1 + 0.5 {
            let (px0, py0) = mapper.map(x0, y);
            let (px1, py1) = mapper.map(x1, y);
            push_f2(buf, px0);
            buf.push(b' ');
            push_f2(buf, py0);
            buf.extend_from_slice(b" m ");
            push_f2(buf, px1);
            buf.push(b' ');
            push_f2(buf, py1);
            buf.extend_from_slice(b" l\n");
            y += space;
        }
        buf.extend_from_slice(b"S\n");
    } else if is_dot {
        push_rgb_fill(buf, lr, lg, lb);
        let mut y = y0;
        while y <= y1 + 0.5 {
            let mut x = x0;
            while x <= x1 + 0.5 {
                let (px, py) = mapper.map(x, y);
                push_f2(buf, px - 0.65);
                buf.push(b' ');
                push_f2(buf, py - 0.65);
                buf.extend_from_slice(b" 1.3 1.3 re\n");
                x += space;
            }
            y += space;
        }
        buf.extend_from_slice(b"f\n");
    }
}

fn draw_quotes(buf: &mut Vec<u8>, quotes: &[QuoteData], mapper: &CoordMapper) {
    for q in quotes {
        let (br, bg, bb, ba) = q.bg_rgba;
        if ba > 0.01 {
            buf.extend_from_slice(b"/GSH gs\n");
            push_rgb_fill(buf, br, bg, bb);
            for &(l, t, r, b) in &q.rects {
                let (x0, y_top) = mapper.map(l, t);
                let (x1, y_bot) = mapper.map(r, b);
                let rw = x1 - x0;
                let rh = y_top - y_bot;
                push_f2(buf, x0);
                buf.push(b' ');
                push_f2(buf, y_bot);
                buf.push(b' ');
                push_f2(buf, rw);
                buf.push(b' ');
                push_f2(buf, rh);
                buf.extend_from_slice(b" re\n");
            }
            buf.extend_from_slice(b"f\n");
        }

        let (ur, ug, ub, ua) = q.underline_rgba;
        if ua > 0.01 {
            buf.extend_from_slice(b"/GSN gs\n1.1 w\n");
            push_rgb_stroke(buf, ur, ug, ub);
            for &(l, _t, r, b) in &q.rects {
                let (x0, yb) = mapper.map(l, b);
                let (x1, _) = mapper.map(r, b);
                push_f2(buf, x0);
                buf.push(b' ');
                push_f2(buf, yb);
                buf.extend_from_slice(b" m ");
                push_f2(buf, x1);
                buf.push(b' ');
                push_f2(buf, yb);
                buf.extend_from_slice(b" l\n");
            }
            buf.extend_from_slice(b"S\n");
        }
    }
}

fn draw_shape(buf: &mut Vec<u8>, sh: &ShapeData, mapper: &CoordMapper) {
    if sh.points.len() < 2 || sh.rgba.3 <= 0.01 {
        return;
    }
    let (r, g, b, _) = sh.rgba;
    let width_pt = (sh.width * mapper.s_avg).max(0.3);

    push_rgb_stroke(buf, r, g, b);
    push_f2(buf, width_pt);
    buf.extend_from_slice(b" w\n");

    match sh.style {
        1 => buf.extend_from_slice(b"[4 3] 0 d\n"),
        2 => buf.extend_from_slice(b"[1.5 2.5] 0 d\n"),
        _ => buf.extend_from_slice(b"[] 0 d\n"),
    }

    let (p0x, p0y) = mapper.map(sh.points[0].0, sh.points[0].1);
    push_f2(buf, p0x);
    buf.push(b' ');
    push_f2(buf, p0y);
    buf.extend_from_slice(b" m\n");

    for &(x, y) in &sh.points[1..] {
        let (px, py) = mapper.map(x, y);
        push_f2(buf, px);
        buf.push(b' ');
        push_f2(buf, py);
        buf.extend_from_slice(b" l\n");
    }

    let is_closed = sh.points.len() >= 3 && !matches!(sh.shape_type, 7 | 8);
    if is_closed && sh.fill_opacity > 0.01 {
        push_rgb_fill(buf, r, g, b);
        buf.extend_from_slice(b"b\n");
    } else if is_closed {
        buf.extend_from_slice(b"s\n");
    } else {
        buf.extend_from_slice(b"S\n");
    }

    if sh.style != 0 {
        buf.extend_from_slice(b"[] 0 d\n");
    }
}

fn draw_stroke(buf: &mut Vec<u8>, stroke: &StrokeData, mapper: &CoordMapper) {
    let (r, g, b, a) = stroke.rgba;
    if a <= 0.01 {
        return;
    }
    let segments = split_active_segments(stroke);
    if segments.is_empty() {
        return;
    }

    if stroke.is_highlighter || !stroke.is_pressure_sensitive {
        let width_pt = (stroke.base_width * mapper.s_avg).max(0.35);
        push_rgb_stroke(buf, r, g, b);
        push_f2(buf, width_pt);
        buf.extend_from_slice(b" w\n");

        for seg in segments {
            if seg.len() == 1 {
                push_rgb_fill(buf, r, g, b);
                let (px, py) = mapper.map(seg[0].0, seg[0].1);
                let hw = width_pt * 0.5;
                push_f2(buf, px - hw);
                buf.push(b' ');
                push_f2(buf, py - hw);
                buf.push(b' ');
                push_f2(buf, width_pt);
                buf.push(b' ');
                push_f2(buf, width_pt);
                buf.extend_from_slice(b" re f\n");
            } else {
                let (p0x, p0y) = mapper.map(seg[0].0, seg[0].1);
                push_f2(buf, p0x);
                buf.push(b' ');
                push_f2(buf, p0y);
                buf.extend_from_slice(b" m\n");
                for &(x, y, _) in &seg[1..] {
                    let (px, py) = mapper.map(x, y);
                    push_f2(buf, px);
                    buf.push(b' ');
                    push_f2(buf, py);
                    buf.extend_from_slice(b" l\n");
                }
                buf.extend_from_slice(b"S\n");
            }
        }
        return;
    }

    // Stylo-plume sensible à la pression : polygone vectoriel rempli
    push_rgb_fill(buf, r, g, b);
    let mut scaled_pts: Vec<(f32, f32, f32)> = Vec::new();
    for seg in segments {
        scaled_pts.clear();
        scaled_pts.reserve(seg.len());
        for (x, y, rad) in seg {
            let (px, py) = mapper.map(x, y);
            scaled_pts.push((px, py, (rad * mapper.s_avg).max(0.12)));
        }
        let poly = build_ribbon_polygon(&scaled_pts, 4);
        if poly.len() < 3 {
            continue;
        }
        push_f2(buf, poly[0].0);
        buf.push(b' ');
        push_f2(buf, poly[0].1);
        buf.extend_from_slice(b" m\n");
        for &(px, py) in &poly[1..] {
            push_f2(buf, px);
            buf.push(b' ');
            push_f2(buf, py);
            buf.extend_from_slice(b" l\n");
        }
        buf.extend_from_slice(b"f\n");
    }
}
