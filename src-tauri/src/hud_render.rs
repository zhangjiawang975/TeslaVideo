use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use once_cell::sync::Lazy;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, LinearGradient, Paint, PathBuilder,
    Pixmap, Point, Rect, SpreadMode, Stroke, Transform,
};

use crate::exporter::ExportPiece;
use crate::telemetry::{read_telemetry, TelemetryFrame};

pub const HUD_W: u32 = 580;
pub const HUD_H: u32 = 50;
pub const HUD_FPS: u32 = 10;

static FONT_BYTES: Lazy<Option<Vec<u8>>> = Lazy::new(|| {
    #[cfg(target_os = "windows")]
    {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
        let fonts = PathBuf::from(root).join("Fonts");
        for name in ["seguisb.ttf", "segoeui.ttf", "arialbd.ttf", "arial.ttf"] {
            if let Ok(bytes) = std::fs::read(fonts.join(name)) {
                return Some(bytes);
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        for p in [
            "/System/Library/Fonts/SFNS.ttf",
            "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
            "/System/Library/Fonts/Supplemental/Arial.ttf",
        ] {
            if let Ok(bytes) = std::fs::read(p) {
                return Some(bytes);
            }
        }
        None
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        for p in [
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ] {
            if let Ok(bytes) = std::fs::read(p) {
                return Some(bytes);
            }
        }
        None
    }
});

#[derive(Debug, Clone, PartialEq, Eq)]
struct HudKey {
    speed_kmh: i32,
    gear: u32,
    pedal_pct: i32,
    steer_deg: i32,
    blink_l_lit: bool,
    blink_r_lit: bool,
    brake: bool,
    ap: u32,
}

impl HudKey {
    fn from_frame(f: &TelemetryFrame, out_t: f64) -> Self {
        // Match the app's 0.8s blinker cycle (0.4s on, 0.4s off).
        let blink_phase = ((out_t % 0.8) / 0.4) < 1.0;
        Self {
            speed_kmh: (f.speed * 3.6).round() as i32,
            gear: f.gear,
            pedal_pct: f.pedal.floor().clamp(0.0, 100.0) as i32,
            steer_deg: f.steer.round() as i32,
            blink_l_lit: f.blink_l && blink_phase,
            blink_r_lit: f.blink_r && blink_phase,
            brake: f.brake,
            ap: f.ap,
        }
    }
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w * 0.5).min(h * 0.5);
    let k = 0.5522848 * r;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn circle_path(cx: f32, cy: f32, r: f32) -> Option<tiny_skia::Path> {
    let mut pb = PathBuilder::new();
    pb.push_circle(cx, cy, r);
    pb.finish()
}

fn blend_pixel(pm: &mut Pixmap, x: i32, y: i32, r: u8, g: u8, b: u8, cov: f32) {
    if x < 0 || y < 0 || x >= pm.width() as i32 || y >= pm.height() as i32 {
        return;
    }
    let a_src = cov.clamp(0.0, 1.0);
    if a_src <= 0.001 {
        return;
    }
    let idx = (y as usize * pm.width() as usize + x as usize) * 4;
    let data = pm.data_mut();
    let dst_r = data[idx] as f32;
    let dst_g = data[idx + 1] as f32;
    let dst_b = data[idx + 2] as f32;
    let dst_a = data[idx + 3] as f32 / 255.0;

    let out_a = a_src + dst_a * (1.0 - a_src);
    if out_a <= 0.001 {
        return;
    }
    // tiny-skia stores premultiplied RGBA
    let out_r = r as f32 * a_src + dst_r * (1.0 - a_src);
    let out_g = g as f32 * a_src + dst_g * (1.0 - a_src);
    let out_b = b as f32 * a_src + dst_b * (1.0 - a_src);
    data[idx] = out_r.round().clamp(0.0, 255.0) as u8;
    data[idx + 1] = out_g.round().clamp(0.0, 255.0) as u8;
    data[idx + 2] = out_b.round().clamp(0.0, 255.0) as u8;
    data[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

fn measure_text(font: &FontRef<'_>, text: &str, px: f32) -> f32 {
    let scaled = font.as_scaled(PxScale::from(px));
    let mut w = 0.0;
    let mut prev = None;
    for ch in text.chars() {
        let gid = scaled.glyph_id(ch);
        if let Some(p) = prev {
            w += scaled.kern(p, gid);
        }
        w += scaled.h_advance(gid);
        prev = Some(gid);
    }
    w
}

fn draw_text(
    pm: &mut Pixmap,
    font: &FontRef<'_>,
    text: &str,
    x: f32,
    baseline_y: f32,
    px: f32,
    rgba: [u8; 4],
) {
    let scaled = font.as_scaled(PxScale::from(px));
    let mut cursor = x;
    let mut prev = None;
    let alpha_mul = rgba[3] as f32 / 255.0;
    for ch in text.chars() {
        let gid = scaled.glyph_id(ch);
        if let Some(p) = prev {
            cursor += scaled.kern(p, gid);
        }
        let glyph = gid.with_scale_and_position(
            PxScale::from(px),
            ab_glyph::point(cursor, baseline_y),
        );
        if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            outlined.draw(|gx, gy, cov| {
                blend_pixel(
                    pm,
                    bounds.min.x as i32 + gx as i32,
                    bounds.min.y as i32 + gy as i32,
                    rgba[0],
                    rgba[1],
                    rgba[2],
                    cov * alpha_mul,
                );
            });
        }
        cursor += scaled.h_advance(gid);
        prev = Some(gid);
    }
}

fn draw_blinker(pm: &mut Pixmap, cx: f32, cy: f32, left: bool, lit: bool, base: Transform) {
    let dir = if left { -1.0 } else { 1.0 };
    let mut pb = PathBuilder::new();
    pb.move_to(cx + dir * 9.0, cy);
    pb.line_to(cx + dir * 1.0, cy - 8.0);
    pb.line_to(cx + dir * 1.0, cy - 3.5);
    pb.line_to(cx - dir * 8.5, cy - 3.5);
    pb.line_to(cx - dir * 8.5, cy + 3.5);
    pb.line_to(cx + dir * 1.0, cy + 3.5);
    pb.line_to(cx + dir * 1.0, cy + 8.0);
    pb.close();
    let Some(path) = pb.finish() else { return };

    if lit {
        let mut glow = Paint::default();
        glow.set_color_rgba8(61, 220, 107, 70);
        glow.anti_alias = true;
        let stroke = Stroke {
            width: 4.5,
            line_join: LineJoin::Round,
            ..Default::default()
        };
        pm.stroke_path(&path, &glow, &stroke, base, None);
    }

    let mut paint = Paint::default();
    if lit {
        paint.set_color_rgba8(61, 220, 107, 255);
    } else {
        paint.set_color_rgba8(255, 255, 255, 38);
    }
    paint.anti_alias = true;
    pm.fill_path(&path, &paint, FillRule::Winding, base, None);
}

fn draw_steering_wheel(pm: &mut Pixmap, cx: f32, cy: f32, deg: f32, is_ap: bool, base: Transform) {
    let tf = base.pre_concat(Transform::from_rotate_at(deg, cx, cy));
    let mut paint = Paint::default();
    if is_ap {
        paint.set_color_rgba8(90, 130, 238, 255);
    } else {
        paint.set_color_rgba8(255, 255, 255, 210);
    }
    paint.anti_alias = true;
    let stroke = Stroke {
        width: 2.0,
        line_cap: LineCap::Round,
        ..Default::default()
    };

    if is_ap {
        let mut glow = Paint::default();
        glow.set_color_rgba8(90, 130, 238, 60);
        glow.anti_alias = true;
        if let Some(outer) = circle_path(cx, cy, 10.5) {
            pm.stroke_path(
                &outer,
                &glow,
                &Stroke {
                    width: 5.5,
                    ..Default::default()
                },
                tf,
                None,
            );
        }
    }

    if let Some(outer) = circle_path(cx, cy, 10.2) {
        pm.stroke_path(&outer, &paint, &stroke, tf, None);
    }
    if let Some(hub) = circle_path(cx, cy, 2.4) {
        pm.stroke_path(
            &hub,
            &paint,
            &Stroke {
                width: 1.7,
                ..Default::default()
            },
            tf,
            None,
        );
    }
    let mut pb = PathBuilder::new();
    pb.move_to(cx - 9.8, cy - 1.2);
    pb.line_to(cx - 2.4, cy - 1.2);
    pb.move_to(cx + 2.4, cy - 1.2);
    pb.line_to(cx + 9.8, cy - 1.2);
    pb.move_to(cx, cy + 2.4);
    pb.line_to(cx, cy + 10.0);
    if let Some(spokes) = pb.finish() {
        pm.stroke_path(&spokes, &paint, &stroke, tf, None);
    }
}

fn draw_pedal_icon(pm: &mut Pixmap, x: f32, y: f32, base: Transform) {
    let mut paint = Paint::default();
    paint.set_color_rgba8(148, 154, 165, 220);
    paint.anti_alias = true;
    let stroke = Stroke {
        width: 1.5,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    };
    let tf = base.pre_concat(Transform::from_rotate_at(-16.0, x + 5.0, y + 7.0));
    if let Some(body) = rounded_rect_path(x + 1.5, y, 7.5, 13.0, 2.0) {
        pm.stroke_path(&body, &paint, &stroke, tf, None);
    }
    let mut pb = PathBuilder::new();
    pb.move_to(x + 3.2, y + 4.0);
    pb.line_to(x + 7.3, y + 4.0);
    pb.move_to(x + 3.2, y + 7.0);
    pb.line_to(x + 7.3, y + 7.0);
    if let Some(lines) = pb.finish() {
        pm.stroke_path(&lines, &paint, &stroke, tf, None);
    }
    let mut base_pb = PathBuilder::new();
    base_pb.move_to(x + 1.0, y + 16.0);
    base_pb.line_to(x + 9.5, y + 16.0);
    if let Some(b) = base_pb.finish() {
        pm.stroke_path(&b, &paint, &stroke, base, None);
    }
}

fn draw_brake_icon(pm: &mut Pixmap, cx: f32, cy: f32, on: bool, base: Transform) {
    if on {
        if let Some(bg) = rounded_rect_path(cx - 16.0, cy - 14.0, 32.0, 28.0, 7.0) {
            let mut bp = Paint::default();
            bp.set_color_rgba8(232, 33, 39, 75);
            bp.anti_alias = true;
            pm.fill_path(&bg, &bp, FillRule::Winding, base, None);
        }
    }

    let mut paint = Paint::default();
    if on {
        paint.set_color_rgba8(255, 75, 75, 255);
    } else {
        paint.set_color_rgba8(255, 255, 255, 58);
    }
    paint.anti_alias = true;
    let stroke = Stroke {
        width: 1.9,
        line_cap: LineCap::Round,
        ..Default::default()
    };

    if let Some(c) = circle_path(cx, cy, 7.0) {
        pm.stroke_path(&c, &paint, &stroke, base, None);
    }
    // Side brake arcs
    let mut arcs = PathBuilder::new();
    arcs.move_to(cx - 9.2, cy - 6.6);
    arcs.quad_to(cx - 13.0, cy, cx - 9.2, cy + 6.6);
    arcs.move_to(cx + 9.2, cy - 6.6);
    arcs.quad_to(cx + 13.0, cy, cx + 9.2, cy + 6.6);
    // Exclamation mark
    arcs.move_to(cx, cy - 3.6);
    arcs.line_to(cx, cy + 1.1);
    arcs.move_to(cx, cy + 3.6);
    arcs.line_to(cx, cy + 3.9);
    if let Some(p) = arcs.finish() {
        pm.stroke_path(&p, &paint, &stroke, base, None);
    }
}

fn draw_sep(pm: &mut Pixmap, x: f32, base: Transform) {
    let mut paint = Paint::default();
    paint.set_color_rgba8(255, 255, 255, 28);
    if let Some(r) = Rect::from_xywh(x, 14.0, 1.0, 22.0) {
        pm.fill_rect(r, &paint, base, None);
    }
}

fn render_hud_png(key: &HudKey, scale: f32) -> Option<Vec<u8>> {
    let pw = (HUD_W as f32 * scale).round().max(1.0) as u32;
    let ph = (HUD_H as f32 * scale).round().max(1.0) as u32;
    let base = Transform::from_scale(scale, scale);
    let mut pm = Pixmap::new(pw, ph)?;

    // Main pill background gradient
    if let Some(pill) = rounded_rect_path(1.0, 1.0, HUD_W as f32 - 2.0, HUD_H as f32 - 2.0, 13.0) {
        let mut paint = Paint::default();
        paint.anti_alias = true;
        if let Some(grad) = LinearGradient::new(
            Point::from_xy(0.0, 0.0),
            Point::from_xy(0.0, HUD_H as f32),
            vec![
                tiny_skia::GradientStop::new(0.0, Color::from_rgba8(28, 30, 36, 222)),
                tiny_skia::GradientStop::new(1.0, Color::from_rgba8(18, 19, 24, 222)),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        ) {
            paint.shader = grad;
        } else {
            paint.set_color_rgba8(22, 24, 29, 222);
        }
        pm.fill_path(&pill, &paint, FillRule::Winding, base, None);

        let mut border = Paint::default();
        border.set_color_rgba8(255, 255, 255, 36);
        border.anti_alias = true;
        pm.stroke_path(
            &pill,
            &border,
            &Stroke {
                width: 1.0,
                ..Default::default()
            },
            base,
            None,
        );
    }

    // Segment 1: blinkers + speed
    draw_blinker(&mut pm, 28.0, 25.0, true, key.blink_l_lit, base);
    draw_blinker(&mut pm, 134.0, 25.0, false, key.blink_r_lit, base);
    draw_sep(&mut pm, 152.0, base);

    // Segment 2: gears P R N D
    let gears = [(0u32, "P"), (2, "R"), (3, "N"), (1, "D")];
    for (i, (code, _)) in gears.iter().enumerate() {
        let gx = 162.0 + i as f32 * 25.0;
        if *code == key.gear {
            if let Some(bg) = rounded_rect_path(gx, 13.0, 22.0, 24.0, 6.0) {
                let mut gp = Paint::default();
                gp.set_color_rgba8(255, 255, 255, 42);
                gp.anti_alias = true;
                pm.fill_path(&bg, &gp, FillRule::Winding, base, None);
            }
        }
    }
    draw_sep(&mut pm, 268.0, base);

    // Segment 3: steering wheel + AP badge
    let is_ap = key.ap == 1 || key.ap == 2;
    let ap_text = match key.ap {
        1 => Some("FSD"),
        2 => Some("AP"),
        3 => Some("TACC"),
        _ => None,
    };
    let steer_cx = if ap_text.is_some() { 294.0 } else { 316.0 };
    draw_steering_wheel(&mut pm, steer_cx, 25.0, key.steer_deg as f32, is_ap, base);
    if ap_text.is_some() {
        if let Some(bg) = rounded_rect_path(358.0, 14.5, 40.0, 21.0, 5.5) {
            let mut bp = Paint::default();
            bp.set_color_rgba8(62, 106, 225, 76);
            bp.anti_alias = true;
            pm.fill_path(&bg, &bp, FillRule::Winding, base, None);
            let mut bstroke = Paint::default();
            bstroke.set_color_rgba8(90, 130, 238, 150);
            bstroke.anti_alias = true;
            pm.stroke_path(
                &bg,
                &bstroke,
                &Stroke {
                    width: 1.0,
                    ..Default::default()
                },
                base,
                None,
            );
        }
    }
    draw_sep(&mut pm, 409.0, base);

    // Segment 4: pedal icon + meter bar
    draw_pedal_icon(&mut pm, 420.0, 17.0, base);
    if let Some(track) = rounded_rect_path(438.0, 22.0, 48.0, 6.0, 3.0) {
        let mut tp = Paint::default();
        tp.set_color_rgba8(255, 255, 255, 34);
        tp.anti_alias = true;
        pm.fill_path(&track, &tp, FillRule::Winding, base, None);
    }
    if key.pedal_pct > 0 {
        let fw = (48.0 * key.pedal_pct as f32 / 100.0).max(4.0);
        if let Some(fill) = rounded_rect_path(438.0, 22.0, fw, 6.0, 3.0) {
            let mut fp = Paint::default();
            fp.anti_alias = true;
            if let Some(grad) = LinearGradient::new(
                Point::from_xy(438.0, 22.0),
                Point::from_xy(486.0, 22.0),
                vec![
                    tiny_skia::GradientStop::new(0.0, Color::from_rgba8(127, 162, 255, 255)),
                    tiny_skia::GradientStop::new(1.0, Color::from_rgba8(62, 106, 225, 255)),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            ) {
                fp.shader = grad;
            } else {
                fp.set_color_rgba8(62, 106, 225, 255);
            }
            pm.fill_path(&fill, &fp, FillRule::Winding, base, None);
        }
    }
    draw_sep(&mut pm, 530.0, base);

    // Segment 5: brake indicator
    draw_brake_icon(&mut pm, 554.0, 25.0, key.brake, base);

    // Text overlays via ab_glyph (rendered natively at scaled resolution for razor-sharp edges)
    if let Some(font_bytes) = FONT_BYTES.as_ref() {
        if let Ok(font) = FontRef::try_from_slice(font_bytes) {
            // Speed + unit
            let speed_str = key.speed_kmh.to_string();
            let sw = measure_text(&font, &speed_str, 26.0);
            let uw = measure_text(&font, "km/h", 11.5);
            let total_w = sw + 3.5 + uw;
            let sx = 81.0 - total_w * 0.5;
            draw_text(
                &mut pm,
                &font,
                &speed_str,
                sx * scale,
                33.5 * scale,
                26.0 * scale,
                [242, 244, 247, 255],
            );
            draw_text(
                &mut pm,
                &font,
                "km/h",
                (sx + sw + 3.5) * scale,
                32.5 * scale,
                11.5 * scale,
                [148, 154, 165, 255],
            );

            // Gears
            for (i, (code, label)) in gears.iter().enumerate() {
                let gx = 162.0 + i as f32 * 25.0;
                let lw = measure_text(&font, label, 14.0);
                let color = if *code == key.gear {
                    [255, 255, 255, 255]
                } else {
                    [255, 255, 255, 78]
                };
                draw_text(
                    &mut pm,
                    &font,
                    label,
                    (gx + 11.0 - lw * 0.5) * scale,
                    30.0 * scale,
                    14.0 * scale,
                    color,
                );
            }

            // Steering degrees
            let deg_str = if key.steer_deg > 0 {
                format!("+{}°", key.steer_deg)
            } else {
                format!("{}°", key.steer_deg)
            };
            let dw = measure_text(&font, &deg_str, 12.5);
            let deg_right = if ap_text.is_some() { 352.0 } else { 368.0 };
            draw_text(
                &mut pm,
                &font,
                &deg_str,
                (deg_right - dw) * scale,
                29.5 * scale,
                12.5 * scale,
                [160, 166, 176, 255],
            );

            // AP badge text
            if let Some(label) = ap_text {
                let aw = measure_text(&font, label, 11.5);
                draw_text(
                    &mut pm,
                    &font,
                    label,
                    (378.0 - aw * 0.5) * scale,
                    29.0 * scale,
                    11.5 * scale,
                    [180, 203, 255, 255],
                );
            }

            // Pedal percent
            let pct_str = format!("{}%", key.pedal_pct);
            let pw = measure_text(&font, &pct_str, 13.0);
            draw_text(
                &mut pm,
                &font,
                &pct_str,
                (522.0 - pw) * scale,
                29.5 * scale,
                13.0 * scale,
                [230, 233, 238, 255],
            );
        }
    }

    pm.encode_png().ok()
}

/// Renders a 10fps concatenated PNG stream (`image2pipe`) for the entire exported timeline,
/// scaled natively as vector graphics to match `target_video_w`.
/// Returns `false` if no segment contains vehicle telemetry.
pub fn build_hud_stream(pieces: &[ExportPiece], out_file: &Path, target_video_w: u32) -> bool {
    let scale = (target_video_w as f32 * 0.56 / HUD_W as f32).clamp(1.0, 2.6);
    let pw = (HUD_W as f32 * scale).round().max(1.0) as u32;
    let ph = (HUD_H as f32 * scale).round().max(1.0) as u32;
    let mut seg_tels = Vec::with_capacity(pieces.len());
    let mut any_tel = false;
    for p in pieces {
        let mut tel = read_telemetry(Path::new(&p.file), Some((p.start, p.end)));
        if tel.is_none() {
            if let Some(tf) = p.tel_file.as_deref().filter(|tf| *tf != p.file) {
                tel = read_telemetry(Path::new(tf), Some((p.start, p.end)));
            }
        }
        if tel.is_none() {
            for fb in &p.fallback_files {
                if fb != &p.file && p.tel_file.as_deref() != Some(fb.as_str()) {
                    tel = read_telemetry(Path::new(fb), Some((p.start, p.end)));
                    if tel.is_some() {
                        break;
                    }
                }
            }
        }
        if tel.as_ref().map(|t| !t.t.is_empty()).unwrap_or(false) {
            any_tel = true;
        }
        seg_tels.push(tel);
    }
    if !any_tel {
        return false;
    }

    let total_dur: f64 = pieces.iter().map(|p| (p.end - p.start).max(0.0)).sum();
    let total_frames = ((total_dur * HUD_FPS as f64).ceil() as usize).max(1);
    let Ok(file) = File::create(out_file) else {
        return false;
    };
    let mut writer = BufWriter::new(file);
    let mut last_key: Option<HudKey> = None;
    let mut last_png: Vec<u8> = Vec::new();
    let blank_png = Pixmap::new(pw, ph).and_then(|p| p.encode_png().ok());

    for i in 0..total_frames {
        let out_t = i as f64 / HUD_FPS as f64;
        // Locate segment and local time
        let mut acc = 0.0;
        let mut frame_opt: Option<&TelemetryFrame> = None;
        for (idx, p) in pieces.iter().enumerate() {
            let dur = (p.end - p.start).max(0.0);
            if out_t <= acc + dur + 1e-6 || idx + 1 == pieces.len() {
                if let Some(ref tel) = seg_tels[idx] {
                    let local = p.start + (out_t - acc).clamp(0.0, dur);
                    let mut lo = 0usize;
                    let mut hi = tel.t.len().saturating_sub(1);
                    while lo < hi {
                        let mid = (lo + hi + 1) >> 1;
                        if tel.t[mid] <= local + 0.001 {
                            lo = mid;
                        } else {
                            hi = mid - 1;
                        }
                    }
                    frame_opt = tel.frames.get(lo);
                }
                break;
            }
            acc += dur;
        }

        if let Some(f) = frame_opt {
            let key = HudKey::from_frame(f, out_t);
            if last_key.as_ref() != Some(&key) {
                if let Some(png) = render_hud_png(&key, scale) {
                    last_png = png;
                    last_key = Some(key);
                }
            }
            if !last_png.is_empty() && writer.write_all(&last_png).is_err() {
                return false;
            }
        } else if let Some(ref bp) = blank_png {
            last_key = None;
            if writer.write_all(bp).is_err() {
                return false;
            }
        }
    }

    writer.flush().is_ok()
}
