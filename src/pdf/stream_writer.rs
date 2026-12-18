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

    // 1. Surligneurs (mode Multiply : /GSH1 si pastel opaque, /GSM si semi-transparent)
    let mut active_gs: &[u8] = b"";
    for stroke in &page.strokes {
        if stroke.is_highlighter {
            let desired: &[u8] = if stroke.rgba.3 >= 0.85 { b"/GSH1" } else { b"/GSM" };
            if active_gs != desired {
                buf.extend_from_slice(desired);
                buf.extend_from_slice(b" gs\n");
                active_gs = desired;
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

#[inline]
fn push_move(buf: &mut Vec<u8>, mapper: &CoordMapper, nx: f32, ny: f32) {
    let (px, py) = mapper.map(nx, ny);
    push_f2(buf, px);
    buf.push(b' ');
    push_f2(buf, py);
    buf.extend_from_slice(b" m\n");
}

#[inline]
fn push_line(buf: &mut Vec<u8>, mapper: &CoordMapper, nx: f32, ny: f32) {
    let (px, py) = mapper.map(nx, ny);
    push_f2(buf, px);
    buf.push(b' ');
    push_f2(buf, py);
    buf.extend_from_slice(b" l\n");
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn push_cubic(
    buf: &mut Vec<u8>,
    mapper: &CoordMapper,
    c1x: f32,
    c1y: f32,
    c2x: f32,
    c2y: f32,
    ex: f32,
    ey: f32,
) {
    let (p1x, p1y) = mapper.map(c1x, c1y);
    let (p2x, p2y) = mapper.map(c2x, c2y);
    let (pex, pey) = mapper.map(ex, ey);
    push_f2(buf, p1x);
    buf.push(b' ');
    push_f2(buf, p1y);
    buf.push(b' ');
    push_f2(buf, p2x);
    buf.push(b' ');
    push_f2(buf, p2y);
    buf.push(b' ');
    push_f2(buf, pex);
    buf.push(b' ');
    push_f2(buf, pey);
    buf.extend_from_slice(b" c\n");
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EllipseArc {
    Full,
    UpperBack,
    LowerFront,
}

fn push_ellipse_arc(
    buf: &mut Vec<u8>,
    mapper: &CoordMapper,
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
    arc: EllipseArc,
    emit_move: bool,
) {
    const K: f32 = 0.552_284_8;
    let kx = rx * K;
    let ky = ry * K;
    match arc {
        EllipseArc::Full => {
            if emit_move {
                push_move(buf, mapper, cx + rx, cy);
            }
            push_cubic(buf, mapper, cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry);
            push_cubic(buf, mapper, cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy);
            push_cubic(buf, mapper, cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry);
            push_cubic(buf, mapper, cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy);
        }
        EllipseArc::UpperBack => {
            // In Notein coordinates (y down), upper half goes (cx - rx, cy) -> top (cx, cy - ry) -> (cx + rx, cy)
            if emit_move {
                push_move(buf, mapper, cx - rx, cy);
            }
            push_cubic(buf, mapper, cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry);
            push_cubic(buf, mapper, cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy);
        }
        EllipseArc::LowerFront => {
            // Lower half goes (cx + rx, cy) -> bottom (cx, cy + ry) -> (cx - rx, cy)
            if emit_move {
                push_move(buf, mapper, cx + rx, cy);
            }
            push_cubic(buf, mapper, cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry);
            push_cubic(buf, mapper, cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy);
        }
    }
}

fn push_dash_pattern(buf: &mut Vec<u8>, line_style: i32, width_pt: f32, active_dash: &mut i32) {
    let target = match line_style {
        1 | 2 | 19 => line_style,
        _ => 0,
    };
    if *active_dash == target {
        return;
    }
    *active_dash = target;
    match target {
        1 => {
            buf.push(b'[');
            push_f2(buf, 3.0 * width_pt);
            buf.push(b' ');
            push_f2(buf, 2.0 * width_pt);
            buf.extend_from_slice(b"] 0 d\n");
        }
        2 => {
            buf.extend_from_slice(b"[0.01 ");
            push_f2(buf, 3.0 * width_pt);
            buf.extend_from_slice(b"] 0 d\n");
        }
        19 => {
            buf.push(b'[');
            push_f2(buf, 5.0 * width_pt);
            buf.push(b' ');
            push_f2(buf, 5.0 * width_pt);
            buf.extend_from_slice(b"] 0 d\n");
        }
        _ => buf.extend_from_slice(b"[] 0 d\n"),
    }
}

fn points_bbox(pts: &[(f32, f32)]) -> (f32, f32, f32, f32, f32, f32) {
    let mut x0 = f32::INFINITY;
    let mut y0 = f32::INFINITY;
    let mut x1 = f32::NEG_INFINITY;
    let mut y1 = f32::NEG_INFINITY;
    for &(x, y) in pts {
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
    }
    (x0, y0, x1, y1, (x1 - x0).max(0.5), (y1 - y0).max(0.5))
}

#[allow(clippy::too_many_arguments)]
fn draw_filled_arrowhead(
    buf: &mut Vec<u8>,
    mapper: &CoordMapper,
    from_x: f32,
    from_y: f32,
    tip_x: f32,
    tip_y: f32,
    ah_len: f32,
    ah_hw: f32,
) {
    let dx = tip_x - from_x;
    let dy = tip_y - from_y;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 1e-3 {
        return;
    }
    let ux = dx / len;
    let uy = dy / len;
    let bx = tip_x - ah_len * ux;
    let by = tip_y - ah_len * uy;
    let nx = -uy * ah_hw;
    let ny = ux * ah_hw;
    push_move(buf, mapper, tip_x, tip_y);
    push_line(buf, mapper, bx + nx, by + ny);
    push_line(buf, mapper, bx - nx, by - ny);
    buf.extend_from_slice(b"h f\n");
}

fn draw_shape(buf: &mut Vec<u8>, sh: &ShapeData, mapper: &CoordMapper) {
    if sh.points.len() < 2 || sh.rgba.3 <= 0.01 {
        return;
    }
    let (r, g, b, _) = sh.rgba;
    let width_pt = (sh.width * mapper.s_avg).max(0.3);
    let (x0, y0, x1, y1, w, h) = points_bbox(&sh.points);
    let should_fill = sh.style != 0 && sh.fill_opacity > 0.01;
    let mut active_dash = 0i32;
    let hidden_dash = if sh.line_style == 2 { 2 } else { 1 };

    // 1. Passe de remplissage éventuelle (contour extérieur fermé uniquement)
    if should_fill
        && !matches!(sh.shape_type, 0 | 7 | 19 | 20 | 21 | 22 | 23 | 24)
    {
        let fill_gs: Option<&[u8]> = if sh.fill_opacity >= 0.85 {
            None
        } else if sh.fill_opacity >= 0.50 {
            Some(b"/GSG gs\n")
        } else {
            Some(b"/GSF3 gs\n")
        };
        if let Some(gs_cmd) = fill_gs {
            buf.extend_from_slice(gs_cmd);
        }
        push_rgb_fill(buf, r, g, b);

        match sh.shape_type {
            6 | 8 | 16 => {
                push_ellipse_arc(
                    buf,
                    mapper,
                    x0 + w * 0.5,
                    y0 + h * 0.5,
                    w * 0.5,
                    h * 0.5,
                    EllipseArc::Full,
                    true,
                );
                buf.extend_from_slice(b"h f\n");
            }
            10 => {
                push_move(buf, mapper, x0 + 0.5 * w, y0 + 0.168 * h);
                push_cubic(
                    buf,
                    mapper,
                    x0 + 0.15 * w,
                    y0 - 0.352 * h,
                    x0 - 0.40 * w,
                    y0 + 0.448 * h,
                    x0 + 0.5 * w,
                    y1,
                );
                push_cubic(
                    buf,
                    mapper,
                    x0 + 1.40 * w,
                    y0 + 0.448 * h,
                    x0 + 0.85 * w,
                    y0 - 0.352 * h,
                    x0 + 0.5 * w,
                    y0 + 0.168 * h,
                );
                buf.extend_from_slice(b"h f\n");
            }
            11 => {
                let d = 0.261_203_88 * w.min(h);
                push_move(buf, mapper, x0, y0 + d);
                push_line(buf, mapper, x0 + d, y0);
                push_line(buf, mapper, x1, y0);
                push_line(buf, mapper, x1, y1 - d);
                push_line(buf, mapper, x1 - d, y1);
                push_line(buf, mapper, x0, y1);
                buf.extend_from_slice(b"h f\n");
            }
            12 => {
                push_move(buf, mapper, x0 + 0.5 * w, y0);
                push_line(buf, mapper, x0, y0 + 0.895 * h);
                push_line(buf, mapper, x0 + 0.5 * w, y1);
                push_line(buf, mapper, x1, y0 + 0.895 * h);
                buf.extend_from_slice(b"h f\n");
            }
            13 => {
                let ym = y0 + 0.25 * h;
                let xb = x0 + 0.75 * w;
                push_move(buf, mapper, x0, ym);
                push_line(buf, mapper, xb, y0);
                push_line(buf, mapper, x1, ym);
                push_line(buf, mapper, x1, y1);
                push_line(buf, mapper, x0, y1);
                buf.extend_from_slice(b"h f\n");
            }
            14 => {
                let rx = w * 0.5;
                let ry = (w / 6.0).min(h * 0.25);
                let cx = x0 + rx;
                let yt = y0 + ry;
                let yb = y1 - ry;
                push_ellipse_arc(buf, mapper, cx, yt, rx, ry, EllipseArc::UpperBack, true);
                push_line(buf, mapper, x1, yb);
                push_ellipse_arc(buf, mapper, cx, yb, rx, ry, EllipseArc::LowerFront, false);
                push_line(buf, mapper, x0, yt);
                buf.extend_from_slice(b"h f\n");
            }
            15 => {
                let rx = w * 0.5;
                let ry = (w / 6.0).min(h / 3.0);
                let cx = x0 + rx;
                let yb = y1 - ry;
                push_move(buf, mapper, cx, y0);
                push_line(buf, mapper, x1, yb);
                push_ellipse_arc(buf, mapper, cx, yb, rx, ry, EllipseArc::LowerFront, false);
                buf.extend_from_slice(b"h f\n");
            }
            17 => {
                let cx = x0 + w * 0.5;
                let rx = w * 0.5;
                let yt = y0 + 0.375 * h;
                let yb = y0 + 0.625 * h;
                let dome_ry = 0.375 * h;
                let eq_ry = h / 12.0;
                push_ellipse_arc(buf, mapper, cx, yt, rx, dome_ry, EllipseArc::UpperBack, true);
                push_ellipse_arc(buf, mapper, cx, yt, rx, eq_ry, EllipseArc::LowerFront, false);
                buf.extend_from_slice(b"h f\n");
                push_ellipse_arc(buf, mapper, cx, yb, rx, eq_ry, EllipseArc::UpperBack, true);
                push_ellipse_arc(buf, mapper, cx, yb, rx, dome_ry, EllipseArc::LowerFront, false);
                buf.extend_from_slice(b"h f\n");
            }
            _ => {
                if sh.points.len() >= 3 {
                    push_move(buf, mapper, sh.points[0].0, sh.points[0].1);
                    for &(px, py) in &sh.points[1..] {
                        push_line(buf, mapper, px, py);
                    }
                    buf.extend_from_slice(b"h f\n");
                }
            }
        }

        if fill_gs.is_some() {
            buf.extend_from_slice(b"/GSN gs\n");
        }
    }

    // 2. Passe de contour (et arêtes cachées des volumes 3D)
    push_rgb_stroke(buf, r, g, b);
    push_f2(buf, width_pt);
    buf.extend_from_slice(b" w\n");

    match sh.shape_type {
        // Courbe quadratique à 3 points élevée en cubique exacte
        0 => {
            push_dash_pattern(buf, sh.line_style, width_pt, &mut active_dash);
            let p0 = sh.points[0];
            if sh.points.len() >= 3 {
                let p1 = sh.points[1];
                let p2 = sh.points[sh.points.len() - 1];
                let qx = 2.0 * p1.0 - 0.5 * (p0.0 + p2.0);
                let qy = 2.0 * p1.1 - 0.5 * (p0.1 + p2.1);
                let c1x = p0.0 + (2.0 / 3.0) * (qx - p0.0);
                let c1y = p0.1 + (2.0 / 3.0) * (qy - p0.1);
                let c2x = p2.0 + (2.0 / 3.0) * (qx - p2.0);
                let c2y = p2.1 + (2.0 / 3.0) * (qy - p2.1);
                push_move(buf, mapper, p0.0, p0.1);
                push_cubic(buf, mapper, c1x, c1y, c2x, c2y, p2.0, p2.1);
            } else {
                let p1 = sh.points[1];
                push_move(buf, mapper, p0.0, p0.1);
                push_line(buf, mapper, p1.0, p1.1);
            }
            buf.extend_from_slice(b"S\n");
        }
        // Cercle (6) et Ellipse (8)
        6 | 8 => {
            push_dash_pattern(buf, sh.line_style, width_pt, &mut active_dash);
            push_ellipse_arc(
                buf,
                mapper,
                x0 + w * 0.5,
                y0 + h * 0.5,
                w * 0.5,
                h * 0.5,
                EllipseArc::Full,
                true,
            );
            buf.extend_from_slice(b"s\n");
        }
        // Ligne droite (7)
        7 => {
            push_dash_pattern(buf, sh.line_style, width_pt, &mut active_dash);
            let p0 = sh.points[0];
            let p1 = sh.points[sh.points.len() - 1];
            push_move(buf, mapper, p0.0, p0.1);
            push_line(buf, mapper, p1.0, p1.1);
            buf.extend_from_slice(b"S\n");
        }
        // Cœur (10)
        10 => {
            push_dash_pattern(buf, sh.line_style, width_pt, &mut active_dash);
            push_move(buf, mapper, x0 + 0.5 * w, y0 + 0.168 * h);
            push_cubic(
                buf,
                mapper,
                x0 + 0.15 * w,
                y0 - 0.352 * h,
                x0 - 0.40 * w,
                y0 + 0.448 * h,
                x0 + 0.5 * w,
                y1,
            );
            push_cubic(
                buf,
                mapper,
                x0 + 1.40 * w,
                y0 + 0.448 * h,
                x0 + 0.85 * w,
                y0 - 0.352 * h,
                x0 + 0.5 * w,
                y0 + 0.168 * h,
            );
            buf.extend_from_slice(b"s\n");
        }
        // Cube 3D / Parallélépipède (11)
        11 => {
            let d = 0.261_203_88 * w.min(h);
            push_dash_pattern(buf, sh.line_style, width_pt, &mut active_dash);
            // Face avant
            push_move(buf, mapper, x0, y0 + d);
            push_line(buf, mapper, x1 - d, y0 + d);
            push_line(buf, mapper, x1 - d, y1);
            push_line(buf, mapper, x0, y1);
            buf.extend_from_slice(b"h ");
            // Arêtes visibles du dessus et de droite
            push_move(buf, mapper, x0, y0 + d);
            push_line(buf, mapper, x0 + d, y0);
            push_line(buf, mapper, x1, y0);
            push_line(buf, mapper, x1 - d, y0 + d);
            push_move(buf, mapper, x1, y0);
            push_line(buf, mapper, x1, y1 - d);
            push_line(buf, mapper, x1 - d, y1);
            buf.extend_from_slice(b"S\n");
            // Arêtes cachées
            push_dash_pattern(buf, hidden_dash, width_pt, &mut active_dash);
            push_move(buf, mapper, x0 + d, y0);
            push_line(buf, mapper, x0 + d, y1 - d);
            push_line(buf, mapper, x1, y1 - d);
            push_move(buf, mapper, x0 + d, y1 - d);
            push_line(buf, mapper, x0, y1);
            buf.extend_from_slice(b"S\n");
        }
        // Pyramide 3D (12)
        12 => {
            let ax = x0 + 0.5 * w;
            let ly = y0 + 0.895 * h;
            push_dash_pattern(buf, sh.line_style, width_pt, &mut active_dash);
            push_move(buf, mapper, ax, y0);
            push_line(buf, mapper, x0, ly);
            push_line(buf, mapper, ax, y1);
            push_line(buf, mapper, x1, ly);
            buf.extend_from_slice(b"h ");
            push_move(buf, mapper, ax, y0);
            push_line(buf, mapper, ax, y1);
            buf.extend_from_slice(b"S\n");
            push_dash_pattern(buf, hidden_dash, width_pt, &mut active_dash);
            push_move(buf, mapper, x0, ly);
            push_line(buf, mapper, x1, ly);
            buf.extend_from_slice(b"S\n");
        }
        // Prisme triangulaire 3D (13)
        13 => {
            let ym = y0 + 0.25 * h;
            let xb = x0 + 0.75 * w;
            let yb = y0 + 0.75 * h;
            push_dash_pattern(buf, sh.line_style, width_pt, &mut active_dash);
            push_move(buf, mapper, x0, ym);
            push_line(buf, mapper, x1, ym);
            push_line(buf, mapper, xb, y0);
            buf.extend_from_slice(b"h ");
            push_move(buf, mapper, x0, ym);
            push_line(buf, mapper, x0, y1);
            push_line(buf, mapper, x1, y1);
            push_line(buf, mapper, x1, ym);
            buf.extend_from_slice(b"S\n");
            push_dash_pattern(buf, hidden_dash, width_pt, &mut active_dash);
            push_move(buf, mapper, xb, y0);
            push_line(buf, mapper, xb, yb);
            push_line(buf, mapper, x0, y1);
            push_move(buf, mapper, xb, yb);
            push_line(buf, mapper, x1, y1);
            buf.extend_from_slice(b"S\n");
        }
        // Cylindre 3D (14)
        14 => {
            let rx = w * 0.5;
            let ry = (w / 6.0).min(h * 0.25);
            let cx = x0 + rx;
            let yt = y0 + ry;
            let yb = y1 - ry;
            push_dash_pattern(buf, sh.line_style, width_pt, &mut active_dash);
            push_ellipse_arc(buf, mapper, cx, yt, rx, ry, EllipseArc::Full, true);
            buf.extend_from_slice(b"h ");
            push_move(buf, mapper, x0, yt);
            push_line(buf, mapper, x0, yb);
            push_move(buf, mapper, x1, yt);
            push_line(buf, mapper, x1, yb);
            push_ellipse_arc(buf, mapper, cx, yb, rx, ry, EllipseArc::LowerFront, true);
            buf.extend_from_slice(b"S\n");
            push_dash_pattern(buf, hidden_dash, width_pt, &mut active_dash);
            push_ellipse_arc(buf, mapper, cx, yb, rx, ry, EllipseArc::UpperBack, true);
            buf.extend_from_slice(b"S\n");
        }
        // Cône 3D (15)
        15 => {
            let rx = w * 0.5;
            let ry = (w / 6.0).min(h / 3.0);
            let cx = x0 + rx;
            let yb = y1 - ry;
            push_dash_pattern(buf, sh.line_style, width_pt, &mut active_dash);
            push_move(buf, mapper, x0, yb);
            push_line(buf, mapper, cx, y0);
            push_line(buf, mapper, x1, yb);
            push_ellipse_arc(buf, mapper, cx, yb, rx, ry, EllipseArc::LowerFront, true);
            buf.extend_from_slice(b"S\n");
            push_dash_pattern(buf, hidden_dash, width_pt, &mut active_dash);
            push_ellipse_arc(buf, mapper, cx, yb, rx, ry, EllipseArc::UpperBack, true);
            buf.extend_from_slice(b"S\n");
        }
        // Sphère 3D (16)
        16 => {
            let cx = x0 + w * 0.5;
            let cy = y0 + h * 0.5;
            let rx = w * 0.5;
            let ry = h * 0.5;
            let eq_ry = h * 0.125;
            push_dash_pattern(buf, sh.line_style, width_pt, &mut active_dash);
            push_ellipse_arc(buf, mapper, cx, cy, rx, ry, EllipseArc::Full, true);
            buf.extend_from_slice(b"h ");
            push_ellipse_arc(buf, mapper, cx, cy, rx, eq_ry, EllipseArc::LowerFront, true);
            buf.extend_from_slice(b"S\n");
            push_dash_pattern(buf, hidden_dash, width_pt, &mut active_dash);
            push_ellipse_arc(buf, mapper, cx, cy, rx, eq_ry, EllipseArc::UpperBack, true);
            buf.extend_from_slice(b"S\n");
        }
        // Double Hémisphère 3D (17)
        17 => {
            let cx = x0 + w * 0.5;
            let rx = w * 0.5;
            let yt = y0 + 0.375 * h;
            let yb = y0 + 0.625 * h;
            let dome_ry = 0.375 * h;
            let eq_ry = h / 12.0;
            push_dash_pattern(buf, sh.line_style, width_pt, &mut active_dash);
            push_ellipse_arc(buf, mapper, cx, yt, rx, dome_ry, EllipseArc::UpperBack, true);
            push_ellipse_arc(buf, mapper, cx, yt, rx, eq_ry, EllipseArc::LowerFront, true);
            push_ellipse_arc(buf, mapper, cx, yb, rx, eq_ry, EllipseArc::Full, true);
            buf.extend_from_slice(b"h ");
            push_ellipse_arc(buf, mapper, cx, yb, rx, dome_ry, EllipseArc::LowerFront, true);
            buf.extend_from_slice(b"S\n");
            push_dash_pattern(buf, hidden_dash, width_pt, &mut active_dash);
            push_ellipse_arc(buf, mapper, cx, yt, rx, eq_ry, EllipseArc::UpperBack, true);
            buf.extend_from_slice(b"S\n");
        }
        // Ligne pointillée / tiretée dédiée (19)
        19 => {
            let dash_code = if sh.line_style == 2 { 2 } else { 19 };
            push_dash_pattern(buf, dash_code, width_pt, &mut active_dash);
            let p0 = sh.points[0];
            let p1 = sh.points[sh.points.len() - 1];
            push_move(buf, mapper, p0.0, p0.1);
            push_line(buf, mapper, p1.0, p1.1);
            buf.extend_from_slice(b"S\n");
        }
        // Ligne ondulée (20)
        20 => {
            push_dash_pattern(buf, sh.line_style, width_pt, &mut active_dash);
            let p0 = sh.points[0];
            let p1 = sh.points[sh.points.len() - 1];
            let dx = p1.0 - p0.0;
            let dy = p1.1 - p0.1;
            let len = (dx * dx + dy * dy).sqrt();
            if len > 1e-3 {
                let ux = dx / len;
                let uy = dy / len;
                let nx = uy;
                let ny = -ux;
                let step = (5.0 * sh.width).max(6.0);
                let count = ((len / step).floor() as usize).max(1);
                push_move(buf, mapper, p0.0, p0.1);
                for k in 0..count {
                    let s = if k % 2 == 0 { 1.0 } else { -1.0 };
                    let a_d = (k as f32) * step;
                    let b_d = if k + 1 == count { len } else { ((k + 1) as f32) * step };
                    let seg_len = b_d - a_d;
                    let ax = p0.0 + a_d * ux;
                    let ay = p0.1 + a_d * uy;
                    let bx = p0.0 + b_d * ux;
                    let by = p0.1 + b_d * uy;
                    let amp = (seg_len / 3.0) * s;
                    push_cubic(
                        buf,
                        mapper,
                        ax + (seg_len / 3.0) * ux + amp * nx,
                        ay + (seg_len / 3.0) * uy + amp * ny,
                        ax + (2.0 * seg_len / 3.0) * ux + amp * nx,
                        ay + (2.0 * seg_len / 3.0) * uy + amp * ny,
                        bx,
                        by,
                    );
                }
                buf.extend_from_slice(b"S\n");
            }
        }
        // Flèche simple (21) ou double (22)
        21 | 22 => {
            push_dash_pattern(buf, sh.line_style, width_pt, &mut active_dash);
            let p0 = sh.points[0];
            let p1 = sh.points[sh.points.len() - 1];
            let dx = p1.0 - p0.0;
            let dy = p1.1 - p0.1;
            let len = (dx * dx + dy * dy).sqrt();
            if len > 1e-3 {
                let ux = dx / len;
                let uy = dy / len;
                let ah_len = (9.29 * sh.width).clamp(12.0, 0.35 * len);
                let ah_hw = ah_len * 0.364;
                let start_trim = if sh.shape_type == 22 { 0.90 * ah_len } else { 0.0 };
                let end_trim = 0.90 * ah_len;
                if len > start_trim + end_trim {
                    push_move(buf, mapper, p0.0 + start_trim * ux, p0.1 + start_trim * uy);
                    push_line(buf, mapper, p1.0 - end_trim * ux, p1.1 - end_trim * uy);
                    buf.extend_from_slice(b"S\n");
                }
                push_rgb_fill(buf, r, g, b);
                draw_filled_arrowhead(buf, mapper, p0.0, p0.1, p1.0, p1.1, ah_len, ah_hw);
                if sh.shape_type == 22 {
                    draw_filled_arrowhead(buf, mapper, p1.0, p1.1, p0.0, p0.1, ah_len, ah_hw);
                }
            }
        }
        // Repère 2D (axes orthogonaux avec flèches) (23)
        23 => {
            push_dash_pattern(buf, sh.line_style, width_pt, &mut active_dash);
            let cx = x0 + 0.5 * w;
            let cy = y0 + 0.5 * h;
            let ah_len = (8.13 * sh.width).clamp(10.0, 0.25 * w.min(h));
            let ah_hw = ah_len * 0.364;
            let trim = 0.90 * ah_len;
            push_move(buf, mapper, x0, cy);
            push_line(buf, mapper, (x1 - trim).max(x0), cy);
            push_move(buf, mapper, cx, y1);
            push_line(buf, mapper, cx, (y0 + trim).min(y1));
            buf.extend_from_slice(b"S\n");
            push_rgb_fill(buf, r, g, b);
            draw_filled_arrowhead(buf, mapper, x0, cy, x1, cy, ah_len, ah_hw);
            draw_filled_arrowhead(buf, mapper, cx, y1, cx, y0, ah_len, ah_hw);
        }
        // Accolade `{` (24)
        24 => {
            push_dash_pattern(buf, sh.line_style, width_pt, &mut active_dash);
            let p0 = sh.points[0];
            let p1 = sh.points[sh.points.len() - 1];
            let dx = p1.0 - p0.0;
            let dy = p1.1 - p0.1;
            let len = (dx * dx + dy * dy).sqrt();
            if len > 1e-3 {
                let ux = dx / len;
                let uy = dy / len;
                let nx = -uy;
                let ny = ux;
                let r_brace = 15.0_f32.min(len * 0.25);
                let mx = 0.5 * (p0.0 + p1.0);
                let my = 0.5 * (p0.1 + p1.1);
                let third = r_brace / 3.0;
                push_move(buf, mapper, p0.0 - r_brace * nx, p0.1 - r_brace * ny);
                push_cubic(
                    buf,
                    mapper,
                    p0.0 - third * nx,
                    p0.1 - third * ny,
                    p0.0 + third * ux,
                    p0.1 + third * uy,
                    p0.0 + r_brace * ux,
                    p0.1 + r_brace * uy,
                );
                push_line(buf, mapper, mx - r_brace * ux, my - r_brace * uy);
                push_cubic(
                    buf,
                    mapper,
                    mx - third * ux,
                    my - third * uy,
                    mx + third * nx,
                    my + third * ny,
                    mx + r_brace * nx,
                    my + r_brace * ny,
                );
                push_cubic(
                    buf,
                    mapper,
                    mx + third * nx,
                    my + third * ny,
                    mx + third * ux,
                    my + third * uy,
                    mx + r_brace * ux,
                    my + r_brace * uy,
                );
                push_line(buf, mapper, p1.0 - r_brace * ux, p1.1 - r_brace * uy);
                push_cubic(
                    buf,
                    mapper,
                    p1.0 - third * ux,
                    p1.1 - third * uy,
                    p1.0 - third * nx,
                    p1.1 - third * ny,
                    p1.0 - r_brace * nx,
                    p1.1 - r_brace * ny,
                );
                buf.extend_from_slice(b"S\n");
            }
        }
        // Polygones fermés (triangle=1, rectangle=3, hexagone=9, étoile=18, etc.)
        _ => {
            push_dash_pattern(buf, sh.line_style, width_pt, &mut active_dash);
            push_move(buf, mapper, sh.points[0].0, sh.points[0].1);
            for &(px, py) in &sh.points[1..] {
                push_line(buf, mapper, px, py);
            }
            if sh.points.len() >= 3 {
                buf.extend_from_slice(b"s\n");
            } else {
                buf.extend_from_slice(b"S\n");
            }
        }
    }

    push_dash_pattern(buf, 0, width_pt, &mut active_dash);
}

fn push_chisel_segment(
    buf: &mut Vec<u8>,
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    rx: f32,
    ry: f32,
) {
    let dx = bx - ax;
    let dy = by - ay;
    let sx = if dx >= 0.0 { rx } else { -rx };
    let sy = if dy >= 0.0 { ry } else { -ry };
    let verts = if (dx >= 0.0) == (dy >= 0.0) {
        [
            (ax - sx, ay - sy),
            (ax + sx, ay - sy),
            (bx + sx, by - sy),
            (bx + sx, by + sy),
            (bx - sx, by + sy),
            (ax - sx, ay + sy),
        ]
    } else {
        [
            (ax - sx, ay - sy),
            (ax - sx, ay + sy),
            (bx - sx, by + sy),
            (bx + sx, by + sy),
            (bx + sx, by - sy),
            (ax + sx, ay - sy),
        ]
    };
    push_f2(buf, verts[0].0);
    buf.push(b' ');
    push_f2(buf, verts[0].1);
    buf.extend_from_slice(b" m ");
    for &(vx, vy) in &verts[1..] {
        push_f2(buf, vx);
        buf.push(b' ');
        push_f2(buf, vy);
        buf.extend_from_slice(b" l ");
    }
    buf.extend_from_slice(b"h\n");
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

    if stroke.is_chisel_highlighter {
        let w_pt = (stroke.base_width * mapper.s_avg).max(0.35);
        let rx = w_pt / 6.0;
        let ry = w_pt * 0.5;
        push_rgb_fill(buf, r, g, b);
        for seg in segments {
            if seg.len() == 1 {
                let (px, py) = mapper.map(seg[0].0, seg[0].1);
                push_f2(buf, px - rx);
                buf.push(b' ');
                push_f2(buf, py - ry);
                buf.push(b' ');
                push_f2(buf, 2.0 * rx);
                buf.push(b' ');
                push_f2(buf, 2.0 * ry);
                buf.extend_from_slice(b" re\n");
            } else {
                let (mut px0, mut py0) = mapper.map(seg[0].0, seg[0].1);
                for &(x, y, _) in &seg[1..] {
                    let (px1, py1) = mapper.map(x, y);
                    push_chisel_segment(buf, px0, py0, px1, py1, rx, ry);
                    px0 = px1;
                    py0 = py1;
                }
            }
        }
        buf.extend_from_slice(b"f\n");
        return;
    }

    if stroke.is_highlighter || !stroke.is_pressure_sensitive || stroke.line_style != 0 {
        let width_pt = (stroke.base_width * mapper.s_avg).max(0.35);
        push_rgb_stroke(buf, r, g, b);
        push_f2(buf, width_pt);
        buf.extend_from_slice(b" w\n");

        let mut active_dash = 0i32;
        if stroke.line_style != 0 {
            push_dash_pattern(buf, stroke.line_style, width_pt, &mut active_dash);
        }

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

        push_dash_pattern(buf, 0, width_pt, &mut active_dash);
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
