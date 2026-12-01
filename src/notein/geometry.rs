use std::f32::consts::PI;

use super::models::{StrokeData, StrokePoint};

#[inline]
pub fn compute_fountain_radius(base_width: f32, pressure: f32) -> f32 {
    if pressure <= 0.005 {
        return 0.0;
    }
    let factor = (0.42 * pressure).clamp(0.11, 0.48);
    base_width * factor
}

/// Nettoie un tracé (filtrage des queues de levée p <= 0.005, déduplication, lissage)
/// et retourne les sous-segments `(x, y, radius)`.
pub fn split_active_segments(stroke: &StrokeData) -> Vec<Vec<(f32, f32, f32)>> {
    let pts = &stroke.points;
    if pts.is_empty() {
        return Vec::new();
    }

    let max_p = pts.iter().fold(0.0f32, |acc, pt| acc.max(pt.pressure));

    if stroke.is_pressure_sensitive && max_p <= 0.005 {
        if !stroke.has_sql_bbox {
            return Vec::new();
        }
        let const_r = stroke.base_width * 0.24;
        return vec![pts.iter().map(|pt| (pt.x, pt.y, const_r)).collect()];
    }

    let mut segments: Vec<Vec<(f32, f32, f32)>> = Vec::new();
    let mut start_idx: Option<usize> = None;

    for (idx, pt) in pts.iter().enumerate() {
        let is_hover = stroke.is_pressure_sensitive && pt.pressure <= 0.005;
        if is_hover {
            if let Some(s) = start_idx.take() {
                if let Some(seg) = build_segment_from_slice(&pts[s..idx], stroke) {
                    segments.push(seg);
                }
            }
        } else if start_idx.is_none() {
            start_idx = Some(idx);
        }
    }
    if let Some(s) = start_idx {
        if let Some(seg) = build_segment_from_slice(&pts[s..], stroke) {
            segments.push(seg);
        }
    }

    segments
}

fn build_segment_from_slice(
    grp: &[StrokePoint],
    stroke: &StrokeData,
) -> Option<Vec<(f32, f32, f32)>> {
    if grp.is_empty() {
        return None;
    }

    let mut dedup: Vec<StrokePoint> = Vec::with_capacity(grp.len());
    dedup.push(grp[0]);
    for &pt in &grp[1..] {
        let prev = *dedup.last().unwrap();
        let dx = pt.x - prev.x;
        let dy = pt.y - prev.y;
        if (dx * dx + dy * dy) >= 0.0225 {
            // hypot >= 0.15
            dedup.push(pt);
        } else if pt.pressure > prev.pressure {
            *dedup.last_mut().unwrap() = pt;
        }
    }

    let n = dedup.len();
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let lo = i.saturating_sub(1);
        let hi = (i + 2).min(n);
        let mut sum_p = 0.0f32;
        for item in &dedup[lo..hi] {
            sum_p += item.pressure;
        }
        let smoothed_p = sum_p / ((hi - lo) as f32);
        let r = if stroke.is_pressure_sensitive {
            compute_fountain_radius(stroke.base_width, smoothed_p)
        } else {
            stroke.base_width * 0.5
        };
        out.push((dedup[i].x, dedup[i].y, r.max(0.08)));
    }

    Some(out)
}

/// Construit le contour polygonal fermé d'un ruban vectoriel à largeur variable.
pub fn build_ribbon_polygon(points_xyr: &[(f32, f32, f32)], cap_steps: usize) -> Vec<(f32, f32)> {
    let n = points_xyr.len();
    if n == 0 {
        return Vec::new();
    }

    if n == 1 {
        let (cx, cy, r) = points_xyr[0];
        let steps = (cap_steps * 2).max(8);
        let mut circle = Vec::with_capacity(steps);
        for k in 0..steps {
            let ang = 2.0 * PI * (k as f32) / (steps as f32);
            circle.push((cx + r * ang.cos(), cy + r * ang.sin()));
        }
        return circle;
    }

    let mut tangents: Vec<(f32, f32)> = Vec::with_capacity(n);
    for i in 0..n {
        let (mut dx, mut dy) = if i == 0 {
            (points_xyr[1].0 - points_xyr[0].0, points_xyr[1].1 - points_xyr[0].1)
        } else if i == n - 1 {
            (
                points_xyr[n - 1].0 - points_xyr[n - 2].0,
                points_xyr[n - 1].1 - points_xyr[n - 2].1,
            )
        } else {
            let dx1 = points_xyr[i].0 - points_xyr[i - 1].0;
            let dy1 = points_xyr[i].1 - points_xyr[i - 1].1;
            let l1 = dx1.hypot(dy1);
            let dx2 = points_xyr[i + 1].0 - points_xyr[i].0;
            let dy2 = points_xyr[i + 1].1 - points_xyr[i].1;
            let l2 = dx2.hypot(dy2);
            if l1 > 1e-9 && l2 > 1e-9 {
                (dx1 / l1 + dx2 / l2, dy1 / l1 + dy2 / l2)
            } else if l2 > 1e-9 {
                (dx2, dy2)
            } else {
                (dx1, dy1)
            }
        };

        let mut norm = dx.hypot(dy);
        if norm < 1e-9 {
            dx = if i > 0 { points_xyr[i].0 - points_xyr[i - 1].0 } else { 1.0 };
            dy = if i > 0 { points_xyr[i].1 - points_xyr[i - 1].1 } else { 0.0 };
            norm = dx.hypot(dy);
            if norm < 1e-9 {
                norm = 1.0;
            }
        }
        tangents.push((dx / norm, dy / norm));
    }

    let total_verts = 2 * n + 2 * cap_steps.saturating_sub(1);
    let mut poly = Vec::with_capacity(total_verts);

    // Bord gauche (aller)
    for (&(x, y, r), &(tx, ty)) in points_xyr.iter().zip(tangents.iter()) {
        let (nx, ny) = (-ty, tx);
        poly.push((x + nx * r, y + ny * r));
    }

    // Embout semi-circulaire de fin
    let (ex, ey, er) = points_xyr[n - 1];
    let (etx, ety) = tangents[n - 1];
    let end_angle = etx.atan2(-ety);
    for k in 1..cap_steps {
        let ang = end_angle - PI * (k as f32) / (cap_steps as f32);
        poly.push((ex + er * ang.cos(), ey + er * ang.sin()));
    }

    // Bord droit (retour)
    for (&(x, y, r), &(tx, ty)) in points_xyr.iter().zip(tangents.iter()).rev() {
        let (nx, ny) = (-ty, tx);
        poly.push((x - nx * r, y - ny * r));
    }

    // Embout semi-circulaire de début
    let (sx, sy, sr) = points_xyr[0];
    let (stx, sty) = tangents[0];
    let start_angle = (-stx).atan2(sty);
    for k in 1..cap_steps {
        let ang = start_angle - PI * (k as f32) / (cap_steps as f32);
        poly.push((sx + sr * ang.cos(), sy + sr * ang.sin()));
    }

    poly
}
