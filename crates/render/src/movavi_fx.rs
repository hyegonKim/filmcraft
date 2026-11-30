//! Real-time linear-light premultiplied `f32` implementations of the **Movavi Suite** built-in
//! timeline video effects (`vertical_backdrop`, `highlight_conceal`, and `capture_overlays`).

use filmcraft_color::srgb_to_linear;
use filmcraft_project::EffectInstance;

use crate::effects::{FxCtx, b, choice, color, f, point, text};
use crate::image::Image;

#[inline]
fn set_px(img: &mut Image, x: usize, y: usize, px: [f32; 4]) {
    let i = (y * img.w + x) * 4;
    img.px[i..i + 4].copy_from_slice(&px);
}

/// Applies one of the built-in Movavi Suite video effects; returns `true` if `e.effect` matched.
pub fn apply(img: &mut Image, e: &EffectInstance, cx: &FxCtx) -> bool {
    match e.effect.as_str() {
        "vertical_backdrop" => {
            apply_vertical_backdrop(img, e, cx);
            true
        }
        "highlight_conceal" => {
            apply_highlight_conceal(img, e, cx);
            true
        }
        "capture_overlays" => {
            apply_capture_overlays(img, e, cx);
            true
        }
        _ => false,
    }
}

fn apply_vertical_backdrop(img: &mut Image, e: &EffectInstance, cx: &FxCtx) {
    let (seq_w, seq_h) = cx.env.map_or((1920u32, 1080u32), |env| env.sequence_size());
    let target_ar = match choice(e, "target_aspect") {
        1 => 16.0 / 9.0,
        2 => 9.0 / 16.0,
        3 => 1.0,
        _ => (seq_w.max(1) as f32) / (seq_h.max(1) as f32),
    };
    let cur_ar = (img.w.max(1) as f32) / (img.h.max(1) as f32);
    let src = img.clone();

    // Determine output canvas dimensions preserving longest working side
    let (ow, oh) = if (cur_ar - target_ar).abs() < 0.03 {
        (img.w, img.h)
    } else if target_ar >= cur_ar {
        let h = img.h.max(1);
        let w = ((h as f32 * target_ar).round() as usize).clamp(1, 16_384);
        (w, h)
    } else {
        let w = img.w.max(1);
        let h = ((w as f32 / target_ar.max(0.05)).round() as usize).clamp(1, 16_384);
        (w, h)
    };

    let mut canvas = sample_cover_linear(&src, ow, oh);
    let rad = ((f(e, "blur_radius", cx) * cx.px_scale.max(0.25)).round() as usize).clamp(1, 96);
    separable_box_blur(&mut canvas, rad);
    separable_box_blur(&mut canvas, (rad / 2).max(1));

    let keep = (1.0 - (f(e, "darken", cx) / 100.0).clamp(0.0, 0.90)).clamp(0.08, 1.0);
    let vig = (f(e, "vignette", cx) / 100.0).clamp(0.0, 0.85);
    darken_and_vignette(&mut canvas, keep, vig);

    let shadow_strength = (f(e, "shadow", cx) / 100.0).clamp(0.0, 1.0);
    composite_fit_linear(&mut canvas, &src, shadow_strength);
    *img = canvas;
}

fn sample_cover_linear(src: &Image, ow: usize, oh: usize) -> Image {
    let mut out = Image::new(ow, oh);
    let sw = src.w.max(1) as f32;
    let sh = src.h.max(1) as f32;
    let scale = ((ow as f32) / sw).max((oh as f32) / sh);
    let crop_w = ((ow as f32) / scale).min(sw);
    let crop_h = ((oh as f32) / scale).min(sh);
    let ox = (sw - crop_w) * 0.5;
    let oy = (sh - crop_h) * 0.5;

    for y in 0..oh {
        let sy = oy + ((y as f32 + 0.5) / (oh as f32)) * crop_h;
        for x in 0..ow {
            let sx = ox + ((x as f32 + 0.5) / (ow as f32)) * crop_w;
            let mut px = src.sample_bilinear_clamped(sx, sy);
            px[3] = 1.0;
            set_px(&mut out, x, y, px);
        }
    }
    out
}

fn darken_and_vignette(img: &mut Image, keep: f32, vig: f32) {
    let (w, h) = (img.w, img.h);
    for y in 0..h {
        let ny = ((y as f32 + 0.5) / (h as f32)) * 2.0 - 1.0;
        for x in 0..w {
            let nx = ((x as f32 + 0.5) / (w as f32)) * 2.0 - 1.0;
            let mul = (keep * (1.0 - vig * (nx * nx + ny * ny) * 0.5)).clamp(0.0, 1.0);
            let i = (y * w + x) * 4;
            img.px[i] *= mul;
            img.px[i + 1] *= mul;
            img.px[i + 2] *= mul;
            img.px[i + 3] = 1.0;
        }
    }
}

fn composite_fit_linear(dst: &mut Image, src: &Image, shadow_strength: f32) {
    let (ow, oh) = (dst.w, dst.h);
    let scale = ((ow as f32) / (src.w.max(1) as f32)).min((oh as f32) / (src.h.max(1) as f32));
    let fw = ((src.w as f32 * scale).round() as usize).clamp(1, ow);
    let fh = ((src.h as f32 * scale).round() as usize).clamp(1, oh);
    let x0 = (ow - fw) / 2;
    let y0 = (oh - fh) / 2;

    if shadow_strength > 0.01 {
        let pad = (ow.min(oh) / 42).clamp(2, 20);
        for y in y0.saturating_sub(pad)..(y0 + fh + pad).min(oh) {
            for x in x0.saturating_sub(pad)..(x0 + fw + pad).min(ow) {
                if x >= x0 && x < x0 + fw && y >= y0 && y < y0 + fh {
                    continue;
                }
                let dx = if x < x0 { x0 - x } else { x.saturating_sub(x0 + fw - 1) };
                let dy = if y < y0 { y0 - y } else { y.saturating_sub(y0 + fh - 1) };
                let d = ((dx * dx + dy * dy) as f32).sqrt() / (pad as f32);
                if d < 1.0 {
                    let shade = (1.0 - 0.55 * shadow_strength * (1.0 - d)).clamp(0.0, 1.0);
                    let i = (y * ow + x) * 4;
                    dst.px[i] *= shade;
                    dst.px[i + 1] *= shade;
                    dst.px[i + 2] *= shade;
                }
            }
        }
    }

    for fy in 0..fh {
        let sy = ((fy as f32 + 0.5) / (fh as f32)) * (src.h as f32);
        for fx in 0..fw {
            let sx = ((fx as f32 + 0.5) / (fw as f32)) * (src.w as f32);
            let fg = src.sample_bilinear_clamped(sx, sy);
            let bg = dst.get(x0 + fx, y0 + fy);
            let fa = fg[3].clamp(0.0, 1.0);
            set_px(
                dst,
                x0 + fx,
                y0 + fy,
                [fg[0] + bg[0] * (1.0 - fa), fg[1] + bg[1] * (1.0 - fa), fg[2] + bg[2] * (1.0 - fa), (fa + bg[3] * (1.0 - fa)).clamp(0.0, 1.0)],
            );
        }
    }
}

fn separable_box_blur(img: &mut Image, radius: usize) {
    let (w, h) = (img.w, img.h);
    if w == 0 || h == 0 || radius == 0 {
        return;
    }
    let mut tmp = img.px.clone();
    for y in 0..h {
        for x in 0..w {
            let xl = x.saturating_sub(radius);
            let xh = (x + radius).min(w - 1);
            let inv = 1.0 / ((xh - xl + 1) as f32);
            let mut sum = [0.0f32; 4];
            for k in xl..=xh {
                let p = img.get(k, y);
                for c in 0..4 {
                    sum[c] += p[c];
                }
            }
            let di = (y * w + x) * 4;
            for c in 0..4 {
                tmp[di + c] = sum[c] * inv;
            }
        }
    }
    for y in 0..h {
        let yl = y.saturating_sub(radius);
        let yh = (y + radius).min(h - 1);
        let inv = 1.0 / ((yh - yl + 1) as f32);
        for x in 0..w {
            let mut sum = [0.0f32; 4];
            for k in yl..=yh {
                let si = (k * w + x) * 4;
                for c in 0..4 {
                    sum[c] += tmp[si + c];
                }
            }
            let di = (y * w + x) * 4;
            for c in 0..4 {
                img.px[di + c] = sum[c] * inv;
            }
        }
    }
}

fn apply_highlight_conceal(img: &mut Image, e: &EffectInstance, cx: &FxCtx) {
    let (w, h) = (img.w, img.h);
    if w == 0 || h == 0 {
        return;
    }
    let mode = choice(e, "mode");
    let is_rect = choice(e, "shape") == 1;
    let center = point(e, "center", cx, img);
    let hx = ((f(e, "width", cx) / 100.0).clamp(0.02, 1.0) * (w as f32)) * 0.5;
    let hy = ((f(e, "height", cx) / 100.0).clamp(0.02, 1.0) * (h as f32)) * 0.5;
    let strength = (f(e, "strength", cx) / 100.0).clamp(0.05, 1.0);
    let feather = (f(e, "feather", cx) / 100.0).clamp(0.0, 0.5);
    let col_srgb = color(e, "outline_color", cx);
    let outline_lin = [srgb_to_linear(col_srgb[0]), srgb_to_linear(col_srgb[1]), srgb_to_linear(col_srgb[2]), col_srgb[3].clamp(0.0, 1.0)];

    let alt_img = match mode {
        0 => {
            let block = ((strength * 32.0 * cx.px_scale.max(0.25)).round() as usize).clamp(2, 64);
            Some(pixelate_image(img, block))
        }
        1 => {
            let mut copy = img.clone();
            let rad = ((strength * 24.0 * cx.px_scale.max(0.25)).round() as usize).clamp(2, 64);
            separable_box_blur(&mut copy, rad);
            Some(copy)
        }
        _ => None,
    };

    let (cx_px, cy_px) = (center.x as f32, center.y as f32);
    for y in 0..h {
        for x in 0..w {
            let dx = ((x as f32 + 0.5) - cx_px).abs() / hx.max(1.0);
            let dy = ((y as f32 + 0.5) - cy_px).abs() / hy.max(1.0);
            let dist = if is_rect { dx.max(dy) } else { (dx * dx + dy * dy).sqrt() };
            let inside = smooth_step_inside(dist, feather);
            let cur = img.get(x, y);
            match mode {
                0 | 1 => {
                    if inside > 0.0
                        && let Some(ref alt) = alt_img
                    {
                        let ap = alt.get(x, y);
                        set_px(img, x, y, lerp4(cur, ap, inside));
                    }
                }
                2 => {
                    let dim = (1.0 - strength * 0.85 * (1.0 - inside)).clamp(0.0, 1.0);
                    set_px(img, x, y, [cur[0] * dim, cur[1] * dim, cur[2] * dim, cur[3]]);
                }
                _ => {
                    let stroke_norm = ((2.0 + strength * 6.0) * cx.px_scale.max(0.25)) / hx.min(hy).max(2.0);
                    let ring = (1.0 - ((dist - 1.0).abs() / stroke_norm.max(0.01)).clamp(0.0, 1.0)) * outline_lin[3];
                    if ring > 0.0 {
                        set_px(img, x, y, over_premul(cur, outline_lin, ring));
                    }
                }
            }
        }
    }
}

fn pixelate_image(src: &Image, block: usize) -> Image {
    let mut out = src.clone();
    let (w, h) = (src.w, src.h);
    let mut by = 0usize;
    while by < h {
        let ye = (by + block).min(h);
        let mut bx = 0usize;
        while bx < w {
            let xe = (bx + block).min(w);
            let mut sum = [0.0f32; 4];
            let mut cnt = 0.0f32;
            for y in by..ye {
                for x in bx..xe {
                    let p = src.get(x, y);
                    for c in 0..4 {
                        sum[c] += p[c];
                    }
                    cnt += 1.0;
                }
            }
            let inv = 1.0 / cnt.max(1.0);
            let avg = [sum[0] * inv, sum[1] * inv, sum[2] * inv, sum[3] * inv];
            for y in by..ye {
                for x in bx..xe {
                    set_px(&mut out, x, y, avg);
                }
            }
            bx += block;
        }
        by += block;
    }
    out
}

fn apply_capture_overlays(img: &mut Image, e: &EffectInstance, cx: &FxCtx) {
    let scale = cx.px_scale.max(0.25);
    let cursor = point(e, "cursor_pos", cx, img);
    let (cx_px, cy_px) = (cursor.x as f32, cursor.y as f32);

    // 1. Cursor highlight halo
    let halo_r = f(e, "halo_radius", cx) * scale;
    if halo_r > 1.0 {
        let hc = srgb_col_to_linear(color(e, "halo_color", cx));
        paint_filled_circle(img, cx_px, cy_px, halo_r, hc);
    }

    // 2. Click ripple ring
    let ripple_pct = (f(e, "click_ripple", cx) / 100.0).clamp(0.0, 1.0);
    if ripple_pct > 0.01 && ripple_pct < 0.999 {
        let btn_col = match choice(e, "click_button") {
            1 => [0.28, 0.66, 1.0, 0.92],
            2 => [0.47, 0.90, 0.55, 0.92],
            _ => [1.0, 0.36, 0.36, 0.92],
        };
        let r = (8.0 + 44.0 * ripple_pct) * scale;
        let alpha = (1.0 - ripple_pct).clamp(0.0, 1.0);
        paint_ring(img, cx_px, cy_px, r, 2.5 * scale, srgb_col_to_linear([btn_col[0], btn_col[1], btn_col[2], btn_col[3] * alpha]));
    }

    // 3. Tapered Shaped Arrow pointing to cursor_pos
    if b(e, "show_arrow") {
        let start = point(e, "arrow_start", cx, img);
        let ac = srgb_col_to_linear(color(e, "arrow_color", cx));
        paint_tapered_arrow(img, start.x as f32, start.y as f32, cx_px, cy_px, scale, ac);
    }

    // 4. Numbered step badge
    let step_num = f(e, "step_badge", cx).round() as u32;
    if step_num > 0 {
        paint_step_badge(img, cx_px + 22.0 * scale, cy_px - 22.0 * scale, 14.0 * scale, step_num);
    }

    // 5. Keystroke HUD pill at bottom-center
    let ks = text(e, "keystroke").trim();
    if !ks.is_empty() {
        paint_keystroke_hud(img, ks, scale);
    }
}

fn paint_filled_circle(img: &mut Image, cx: f32, cy: f32, r: f32, col: [f32; 4]) {
    let x0 = ((cx - r - 1.0).floor().max(0.0)) as usize;
    let x1 = ((cx + r + 1.0).ceil() as usize).min(img.w);
    let y0 = ((cy - r - 1.0).floor().max(0.0)) as usize;
    let y1 = ((cy + r + 1.0).ceil() as usize).min(img.h);
    for y in y0..y1 {
        for x in x0..x1 {
            let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
            let cov = (r + 0.5 - d).clamp(0.0, 1.0) * col[3];
            if cov > 0.0 {
                set_px(img, x, y, over_premul(img.get(x, y), col, cov));
            }
        }
    }
}

fn paint_ring(img: &mut Image, cx: f32, cy: f32, r: f32, half_thick: f32, col: [f32; 4]) {
    let outer = r + half_thick + 1.0;
    let x0 = ((cx - outer).floor().max(0.0)) as usize;
    let x1 = ((cx + outer).ceil() as usize).min(img.w);
    let y0 = ((cy - outer).floor().max(0.0)) as usize;
    let y1 = ((cy + outer).ceil() as usize).min(img.h);
    for y in y0..y1 {
        for x in x0..x1 {
            let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
            let cov = (half_thick + 0.5 - (d - r).abs()).clamp(0.0, 1.0) * col[3];
            if cov > 0.0 {
                set_px(img, x, y, over_premul(img.get(x, y), col, cov));
            }
        }
    }
}

fn paint_tapered_arrow(img: &mut Image, sx: f32, sy: f32, ex: f32, ey: f32, scale: f32, col: [f32; 4]) {
    let dx = ex - sx;
    let dy = ey - sy;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 4.0 {
        return;
    }
    let (ux, uy) = (dx / len, dy / len);
    let (px, py) = (-uy, ux);
    let head_len = (22.0 * scale).min(len * 0.45);
    let head_half = 11.0 * scale;
    let shaft_len = (len - head_len).max(1.0);

    let min_x = (sx.min(ex) - head_half - 4.0).floor().max(0.0) as usize;
    let max_x = ((sx.max(ex) + head_half + 4.0).ceil() as usize).min(img.w);
    let min_y = (sy.min(ey) - head_half - 4.0).floor().max(0.0) as usize;
    let max_y = ((sy.max(ey) + head_half + 4.0).ceil() as usize).min(img.h);

    for y in min_y..max_y {
        for x in min_x..max_x {
            let rx = (x as f32 + 0.5) - sx;
            let ry = (y as f32 + 0.5) - sy;
            let along = rx * ux + ry * uy;
            let perp = (rx * px + ry * py).abs();
            let half_w = if along >= 0.0 && along <= shaft_len {
                let t = along / shaft_len;
                (1.5 + 4.5 * t) * scale
            } else if along > shaft_len && along <= len {
                let t = (len - along) / head_len.max(1.0);
                head_half * t
            } else {
                -1.0
            };
            if half_w > 0.0 {
                let cov = (half_w + 0.5 - perp).clamp(0.0, 1.0) * col[3];
                if cov > 0.0 {
                    set_px(img, x, y, over_premul(img.get(x, y), col, cov));
                }
            }
        }
    }
}

fn paint_step_badge(img: &mut Image, cx: f32, cy: f32, r: f32, number: u32) {
    let accent = srgb_col_to_linear([0.0, 0.56, 1.0, 1.0]);
    paint_filled_circle(img, cx, cy, r, accent);
    paint_ring(img, cx, cy, r, 1.2, [1.0, 1.0, 1.0, 1.0]);
    let label = number.min(99).to_string();
    let gw = 5usize;
    let total_w = label.len() * (gw + 1) - 1;
    let gx0 = (cx - (total_w as f32) * 0.5).round() as isize;
    let gy0 = (cy - 3.5).round() as isize;
    for (idx, ch) in label.chars().enumerate() {
        draw_5x7_char(img, gx0 + (idx * (gw + 1)) as isize, gy0, ch, 1, [1.0, 1.0, 1.0, 1.0]);
    }
}

fn paint_keystroke_hud(img: &mut Image, label: &str, scale: f32) {
    let cell = (scale.round() as usize).clamp(1, 3);
    let chars: Vec<char> = label.chars().take(24).collect();
    let text_w = chars.len() * 6 * cell;
    let text_h = 7 * cell;
    let pad_x = 8 * cell;
    let pad_y = 5 * cell;
    let box_w = text_w + pad_x * 2;
    let box_h = text_h + pad_y * 2;
    if box_w >= img.w || box_h >= img.h {
        return;
    }
    let x0 = (img.w - box_w) / 2;
    let y0 = img.h.saturating_sub(box_h + 12 * cell);
    let bg = srgb_col_to_linear([0.10, 0.11, 0.15, 0.86]);
    for y in y0..(y0 + box_h).min(img.h) {
        for x in x0..(x0 + box_w).min(img.w) {
            set_px(img, x, y, over_premul(img.get(x, y), bg, bg[3]));
        }
    }
    for (idx, &ch) in chars.iter().enumerate() {
        draw_5x7_char(img, (x0 + pad_x + idx * 6 * cell) as isize, (y0 + pad_y) as isize, ch, cell, [1.0, 1.0, 1.0, 1.0]);
    }
}

fn draw_5x7_char(img: &mut Image, x0: isize, y0: isize, ch: char, scale: usize, col: [f32; 4]) {
    let rows = glyph_5x7(ch.to_ascii_uppercase());
    for (ry, &bits) in rows.iter().enumerate() {
        for rx in 0..5usize {
            if ((bits >> (4 - rx)) & 1) == 0 {
                continue;
            }
            for sy in 0..scale {
                for sx in 0..scale {
                    let px = x0 + (rx * scale + sx) as isize;
                    let py = y0 + (ry * scale + sy) as isize;
                    if px >= 0 && py >= 0 && (px as usize) < img.w && (py as usize) < img.h {
                        set_px(img, px as usize, py as usize, col);
                    }
                }
            }
        }
    }
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x06, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        ' ' => [0; 7],
        _ => [0x1F, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1F],
    }
}

fn srgb_col_to_linear(c: [f32; 4]) -> [f32; 4] {
    [srgb_to_linear(c[0].clamp(0.0, 1.0)), srgb_to_linear(c[1].clamp(0.0, 1.0)), srgb_to_linear(c[2].clamp(0.0, 1.0)), c[3].clamp(0.0, 1.0)]
}

fn smooth_step_inside(dist: f32, feather: f32) -> f32 {
    if dist <= 1.0 - feather {
        1.0
    } else if dist >= 1.0 + feather {
        0.0
    } else {
        ((1.0 + feather - dist) / (2.0 * feather).max(1e-5)).clamp(0.0, 1.0)
    }
}

fn lerp4(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    let k = t.clamp(0.0, 1.0);
    [a[0] + (b[0] - a[0]) * k, a[1] + (b[1] - a[1]) * k, a[2] + (b[2] - a[2]) * k, a[3] + (b[3] - a[3]) * k]
}

fn over_premul(dst: [f32; 4], src_straight_lin: [f32; 4], cov: f32) -> [f32; 4] {
    let a = cov.clamp(0.0, 1.0);
    [
        src_straight_lin[0] * a + dst[0] * (1.0 - a),
        src_straight_lin[1] * a + dst[1] * (1.0 - a),
        src_straight_lin[2] * a + dst[2] * (1.0 - a),
        (a + dst[3] * (1.0 - a)).clamp(0.0, 1.0),
    ]
}
