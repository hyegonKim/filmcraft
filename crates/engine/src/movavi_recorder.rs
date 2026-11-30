//! Movavi Screen Recorder 24.8 workflows:
//! - **`RecordScheduler` & Capture Session Model**: Fullscreen / Custom-Rect capture geometry,
//!   `SystemAudio` + `Microphone` + `WebcamPiP` corner layout, scheduled start/stop state machine,
//!   and post-recording actions (`OpenInEditor`, `SaveOnly`, `SleepSystem`, `ShutdownSystem`)
//! - **`SCUtilCaptureOverlays` Pure-Rust RGBA Frame Overlay Renderer**:
//!   - Cursor highlight halo
//!   - Animated left/right/middle click ripple rings
//!   - Keystroke HUD pill badge (e.g. `Ctrl+Shift+S`)
//!   - Numbered step callouts (`1`, `2`, `3`…)
//!   - Movavi's signature **tapered `Shaped Arrows`**

use std::io::Cursor;

use filmcraft_export::rgba_to_yuv420_8;
use filmcraft_h264enc::{Encoder as H264RawEncoder, EncoderConfig as H264Config, PacketFormat, RateControl, YuvFrame};
use filmcraft_isobmff::{AvcConfig, Brand, Mp4Writer, SampleEntry, TrackConfig, WriteSample, WriterOptions};
use filmcraft_project::{decode_base64, encode_base64};
use filmcraft_time::Tick;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::commands::{CommandSpec, NamedKeys, always, bad, bool_p, f64_p, str_p, u64_p};
use crate::{EngineError, Result, Session};

type Run = fn(&mut Session, &Value) -> Result<Value>;

fn query(id: &'static str, label: &'static str, params: &'static str, run: Run) -> CommandSpec {
    CommandSpec { id, label, menu: &[], shortcut: None, params, enabled: always, run, journal: false, named: NamedKeys::NONE }
}

pub(crate) fn commands() -> Vec<CommandSpec> {
    vec![
        query(
            "recorder.planSession",
            "Plan Screen Capture Session",
            r#"{"width":n?,"height":n?,"fps":n?,"systemAudio":bool?,"microphone":bool?,"webcamPip":bool?,"pipCorner":str?}"#,
            cmd_plan_session,
        ),
        query(
            "recorder.checkSchedule",
            "Evaluate RecordScheduler State",
            r#"{"startEpochMs":n,"durationSec":n,"nowEpochMs":n,"postAction":str?}"#,
            cmd_check_schedule,
        ),
        query(
            "recorder.renderOverlays",
            "Render SCUtilCaptureOverlays onto RGBA8 Frame",
            r#"{"width":n,"height":n,"rgbaBase64":str,"overlay":obj}"#,
            cmd_render_overlays,
        ),
        query(
            "recorder.encodeCaptureMp4",
            "Encode Screen Capture RGBA8 Frames & Overlays to H.264 MP4",
            r#"{"width":n?,"height":n?,"fps":n?,"bitrateKbps":n?,"framesBase64":[str]?,"overlays":[obj]?,"outPath":str?}"#,
            cmd_encode_capture_mp4,
        ),
    ]
}

// ---------------------------------------------------------------------------------------------
// 1. `RecordScheduler` & Capture Session Model
// ---------------------------------------------------------------------------------------------

/// Screen capture region mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CaptureArea {
    FullScreen { display_index: u32, width: u32, height: u32 },
    CustomRect { x: i32, y: i32, width: u32, height: u32 },
}

impl CaptureArea {
    pub fn dimensions(self) -> (u32, u32) {
        match self {
            Self::FullScreen { width, height, .. } | Self::CustomRect { width, height, .. } => (width.max(2) & !1, height.max(2) & !1),
        }
    }
}

/// Corner anchor for the webcam Picture-in-Picture overlay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PipCorner {
    TopLeft,
    TopRight,
    BottomLeft,
    #[default]
    BottomRight,
}

impl PipCorner {
    pub fn from_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().replace(['_', '-', ' '], "").as_str() {
            "topleft" | "tl" => Some(Self::TopLeft),
            "topright" | "tr" => Some(Self::TopRight),
            "bottomleft" | "bl" => Some(Self::BottomLeft),
            "bottomright" | "br" => Some(Self::BottomRight),
            _ => None,
        }
    }
}

/// Webcam Picture-in-Picture configuration during screen capture.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebcamPipConfig {
    pub enabled: bool,
    pub device_name: String,
    pub corner: PipCorner,
    pub width_ratio: f32,
    pub round_mask: bool,
}

impl Default for WebcamPipConfig {
    fn default() -> Self {
        Self { enabled: false, device_name: "Default Webcam".into(), corner: PipCorner::BottomRight, width_ratio: 0.22, round_mask: true }
    }
}

impl WebcamPipConfig {
    /// Computes `(x, y, width, height)` in canvas pixels for the webcam PiP box.
    pub fn compute_rect(&self, canvas_w: u32, canvas_h: u32, margin_px: u32) -> Option<(u32, u32, u32, u32)> {
        if !self.enabled || canvas_w < 64 || canvas_h < 64 {
            return None;
        }
        let ratio = self.width_ratio.clamp(0.10, 0.50);
        let pw = (((canvas_w as f32) * ratio).round() as u32).clamp(64, canvas_w / 2) & !1;
        let ph = if self.round_mask { pw } else { ((pw * 9 / 16).max(48)) & !1 };
        let m = margin_px.min(canvas_w / 8).min(canvas_h / 8);
        let (x, y) = match self.corner {
            PipCorner::TopLeft => (m, m),
            PipCorner::TopRight => (canvas_w.saturating_sub(pw + m), m),
            PipCorner::BottomLeft => (m, canvas_h.saturating_sub(ph + m)),
            PipCorner::BottomRight => (canvas_w.saturating_sub(pw + m), canvas_h.saturating_sub(ph + m)),
        };
        Some((x, y, pw, ph))
    }
}

/// Post-capture completion action in Movavi's `RecordScheduler`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PostRecordAction {
    #[default]
    OpenInEditor,
    SaveOnly,
    SleepSystem,
    ShutdownSystem,
}

impl PostRecordAction {
    pub fn from_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().replace(['_', '-', ' '], "").as_str() {
            "openineditor" | "editor" | "edit" => Some(Self::OpenInEditor),
            "saveonly" | "save" | "none" => Some(Self::SaveOnly),
            "sleepsystem" | "sleep" => Some(Self::SleepSystem),
            "shutdownsystem" | "shutdown" => Some(Self::ShutdownSystem),
            _ => None,
        }
    }
}

/// Scheduled unattended screen capture timer (`RecordScheduler`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordSchedule {
    pub enabled: bool,
    pub start_epoch_ms: u64,
    pub duration_sec: u64,
    pub post_action: PostRecordAction,
}

/// Live state of a [`RecordSchedule`] at a given wall-clock timestamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum SchedulePhase {
    Disabled,
    Waiting { starts_in_ms: u64 },
    Recording { elapsed_ms: u64, remaining_ms: u64 },
    Completed { post_action: PostRecordAction },
}

impl RecordSchedule {
    pub fn evaluate(&self, now_epoch_ms: u64) -> SchedulePhase {
        if !self.enabled || self.duration_sec == 0 {
            return SchedulePhase::Disabled;
        }
        let dur_ms = self.duration_sec.saturating_mul(1000);
        let end_ms = self.start_epoch_ms.saturating_add(dur_ms);
        if now_epoch_ms < self.start_epoch_ms {
            SchedulePhase::Waiting { starts_in_ms: self.start_epoch_ms - now_epoch_ms }
        } else if now_epoch_ms < end_ms {
            SchedulePhase::Recording { elapsed_ms: now_epoch_ms - self.start_epoch_ms, remaining_ms: end_ms - now_epoch_ms }
        } else {
            SchedulePhase::Completed { post_action: self.post_action }
        }
    }
}

/// Complete Movavi Screen Recorder 24.8 capture session specification.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureSessionConfig {
    pub area: CaptureArea,
    pub fps: u32,
    pub system_audio: bool,
    pub microphone: bool,
    pub webcam_pip: WebcamPipConfig,
    pub schedule: Option<RecordSchedule>,
}

impl CaptureSessionConfig {
    pub fn validate(&self) -> std::result::Result<(), String> {
        let (w, h) = self.area.dimensions();
        if w < 64 || h < 64 || w > 16384 || h > 16384 {
            return Err(format!("capture dimensions {w}x{h} must be within 64..=16384"));
        }
        if !(5..=240).contains(&self.fps) {
            return Err(format!("capture fps {} must be within 5..=240", self.fps));
        }
        Ok(())
    }

    pub fn audio_track_count(&self) -> usize {
        usize::from(self.system_audio) + usize::from(self.microphone)
    }
}

// ---------------------------------------------------------------------------------------------
// 2. `SCUtilCaptureOverlays` RGBA8 Frame Overlay Renderer
// ---------------------------------------------------------------------------------------------

/// Mouse button for click-ripple color coding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClickButton {
    Left,
    Right,
    Middle,
}

impl ClickButton {
    pub fn default_color(self) -> [u8; 4] {
        match self {
            Self::Left => [255, 92, 92, 235],   // Coral red ring for primary click
            Self::Right => [72, 168, 255, 235], // Sky blue ring for secondary click
            Self::Middle => [120, 230, 140, 235],
        }
    }
}

/// Animated expanding click ripple ring.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClickRipple {
    pub x: f32,
    pub y: f32,
    pub button: ClickButton,
    pub age_sec: f32,
    pub duration_sec: f32,
    pub max_radius_px: f32,
}

/// Numbered step callout badge (`1`, `2`, `3`…) for tutorial recordings.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NumberedStepBadge {
    pub x: f32,
    pub y: f32,
    pub number: u32,
    pub radius_px: f32,
    pub color: [u8; 4],
}

/// Movavi Screen Recorder's signature **tapered `Shaped Arrow`** annotation.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShapedArrow {
    pub start_x: f32,
    pub start_y: f32,
    pub end_x: f32,
    pub end_y: f32,
    pub tail_width_px: f32,
    pub head_width_px: f32,
    pub color: [u8; 4],
}

/// Frame-level overlay set rendered by [`render_capture_overlays_rgba`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureOverlayFrameSpec {
    pub cursor_pos: Option<(f32, f32)>,
    pub cursor_halo_radius: f32,
    pub cursor_halo_color: [u8; 4],
    pub click_ripples: Vec<ClickRipple>,
    pub keystroke_hud: Option<String>,
    pub step_badges: Vec<NumberedStepBadge>,
    pub shaped_arrows: Vec<ShapedArrow>,
}

/// Renders cursor highlight halo, click ripples, tapered `Shaped Arrows`, numbered step callouts,
/// and keystroke HUD pill badges directly onto an RGBA8 video frame (`SCUtilCaptureOverlays` parity).
pub fn render_capture_overlays_rgba(rgba: &mut [u8], width: u32, height: u32, spec: &CaptureOverlayFrameSpec) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || rgba.len() < w.saturating_mul(h).saturating_mul(4) {
        return;
    }

    // 1. Cursor highlight halo + crisp pointer dot
    if let Some((cx, cy)) = spec.cursor_pos
        && spec.cursor_halo_radius > 1.0
    {
        draw_cursor_halo(rgba, w, h, cx, cy, spec.cursor_halo_radius, spec.cursor_halo_color);
    }

    // 2. Animated click ripple rings
    for ripple in &spec.click_ripples {
        draw_click_ripple(rgba, w, h, ripple);
    }

    // 3. Tapered `Shaped Arrows`
    for arrow in &spec.shaped_arrows {
        draw_tapered_shaped_arrow(rgba, w, h, arrow);
    }

    // 4. Numbered step badges (`1`, `2`, `3`…)
    for badge in &spec.step_badges {
        draw_step_badge(rgba, w, h, badge);
    }

    // 5. Keystroke HUD badge (e.g. `Ctrl+Shift+S`)
    if let Some(ref keys) = spec.keystroke_hud
        && !keys.trim().is_empty()
    {
        draw_keystroke_hud(rgba, w, h, keys.trim());
    }
}

fn blend_px(rgba: &mut [u8], w: usize, x: usize, y: usize, color: [u8; 4], coverage: f32) {
    let a = ((f32::from(color[3]) / 255.0) * coverage.clamp(0.0, 1.0)).clamp(0.0, 1.0);
    if a <= 1e-4 {
        return;
    }
    let i = (y * w + x) * 4;
    rgba[i] = (f32::from(rgba[i]) * (1.0 - a) + f32::from(color[0]) * a).round() as u8;
    rgba[i + 1] = (f32::from(rgba[i + 1]) * (1.0 - a) + f32::from(color[1]) * a).round() as u8;
    rgba[i + 2] = (f32::from(rgba[i + 2]) * (1.0 - a) + f32::from(color[2]) * a).round() as u8;
    rgba[i + 3] = rgba[i + 3].max((a * 255.0).round() as u8);
}

fn draw_cursor_halo(rgba: &mut [u8], w: usize, h: usize, cx: f32, cy: f32, radius: f32, color: [u8; 4]) {
    let r = radius.clamp(4.0, 256.0);
    let x0 = ((cx - r - 2.0).floor().max(0.0) as usize).min(w);
    let x1 = ((cx + r + 2.0).ceil().max(0.0) as usize).min(w);
    let y0 = ((cy - r - 2.0).floor().max(0.0) as usize).min(h);
    let y1 = ((cy + r + 2.0).ceil().max(0.0) as usize).min(h);
    for y in y0..y1 {
        for x in x0..x1 {
            let dx = (x as f32 + 0.5) - cx;
            let dy = (y as f32 + 0.5) - cy;
            let d = (dx * dx + dy * dy).sqrt();
            if d <= r + 1.0 {
                let edge_aa = (r + 0.5 - d).clamp(0.0, 1.0);
                let falloff = 1.0 - 0.35 * (d / r).clamp(0.0, 1.0);
                blend_px(rgba, w, x, y, color, edge_aa * falloff);
            }
        }
    }
}

fn draw_click_ripple(rgba: &mut [u8], w: usize, h: usize, ripple: &ClickRipple) {
    let dur = ripple.duration_sec.max(0.05);
    if ripple.age_sec < 0.0 || ripple.age_sec >= dur {
        return;
    }
    let p = (ripple.age_sec / dur).clamp(0.0, 1.0);
    let cur_r = (4.0 + (ripple.max_radius_px.max(12.0) - 4.0) * p).clamp(3.0, 512.0);
    let fade = (1.0 - p) * (1.0 - p * 0.4);
    let thickness = 2.6_f32;
    let color = ripple.button.default_color();

    let x0 = ((ripple.x - cur_r - 4.0).floor().max(0.0) as usize).min(w);
    let x1 = ((ripple.x + cur_r + 4.0).ceil().max(0.0) as usize).min(w);
    let y0 = ((ripple.y - cur_r - 4.0).floor().max(0.0) as usize).min(h);
    let y1 = ((ripple.y + cur_r + 4.0).ceil().max(0.0) as usize).min(h);
    for y in y0..y1 {
        for x in x0..x1 {
            let dx = (x as f32 + 0.5) - ripple.x;
            let dy = (y as f32 + 0.5) - ripple.y;
            let ring_dist = ((dx * dx + dy * dy).sqrt() - cur_r).abs();
            if ring_dist < thickness {
                let cov = (1.0 - ring_dist / thickness) * fade;
                blend_px(rgba, w, x, y, color, cov);
            }
        }
    }
}

fn draw_tapered_shaped_arrow(rgba: &mut [u8], w: usize, h: usize, arrow: &ShapedArrow) {
    let vx = arrow.end_x - arrow.start_x;
    let vy = arrow.end_y - arrow.start_y;
    let len = (vx * vx + vy * vy).sqrt();
    if len < 4.0 {
        return;
    }
    let ux = vx / len;
    let uy = vy / len;
    let head_w = arrow.head_width_px.clamp(8.0, 160.0);
    let head_len = (head_w * 1.15).min(len * 0.55).max(4.0);
    let neck_pos = (len - head_len).max(1.0);
    let tail_half = (arrow.tail_width_px.clamp(1.5, head_w) * 0.5).max(0.75);
    let neck_half = (head_w * 0.24).max(tail_half);
    let head_half = head_w * 0.5;

    let pad = head_half + 3.0;
    let min_x = ((arrow.start_x.min(arrow.end_x) - pad).floor().max(0.0) as usize).min(w);
    let max_x = ((arrow.start_x.max(arrow.end_x) + pad).ceil().max(0.0) as usize).min(w);
    let min_y = ((arrow.start_y.min(arrow.end_y) - pad).floor().max(0.0) as usize).min(h);
    let max_y = ((arrow.start_y.max(arrow.end_y) + pad).ceil().max(0.0) as usize).min(h);

    for y in min_y..max_y {
        for x in min_x..max_x {
            let px = (x as f32 + 0.5) - arrow.start_x;
            let py = (y as f32 + 0.5) - arrow.start_y;
            let along = px * ux + py * uy;
            let perp = (px * (-uy) + py * ux).abs();
            if along < -1.0 || along > len + 1.0 {
                continue;
            }
            let half_allowed = if along <= neck_pos {
                let t = (along / neck_pos).clamp(0.0, 1.0);
                tail_half + (neck_half - tail_half) * t
            } else {
                let t = ((along - neck_pos) / head_len.max(1.0)).clamp(0.0, 1.0);
                head_half * (1.0 - t)
            };
            let end_cap = along.min(len - along) + 1.0;
            let cov = (half_allowed + 0.6 - perp).min(end_cap).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_px(rgba, w, x, y, arrow.color, cov);
            }
        }
    }
}

fn draw_step_badge(rgba: &mut [u8], w: usize, h: usize, badge: &NumberedStepBadge) {
    let r = badge.radius_px.clamp(8.0, 96.0);
    let x0 = ((badge.x - r - 3.0).floor().max(0.0) as usize).min(w);
    let x1 = ((badge.x + r + 3.0).ceil().max(0.0) as usize).min(w);
    let y0 = ((badge.y - r - 3.0).floor().max(0.0) as usize).min(h);
    let y1 = ((badge.y + r + 3.0).ceil().max(0.0) as usize).min(h);
    for y in y0..y1 {
        for x in x0..x1 {
            let dx = (x as f32 + 0.5) - badge.x;
            let dy = (y as f32 + 0.5) - badge.y;
            let d = (dx * dx + dy * dy).sqrt();
            if d <= r + 1.0 {
                let fill_cov = (r - 1.5 - d).clamp(0.0, 1.0);
                if fill_cov > 0.0 {
                    blend_px(rgba, w, x, y, badge.color, fill_cov);
                }
                let ring = 1.0 - ((d - (r - 1.0)).abs() / 1.4).clamp(0.0, 1.0);
                if ring > 0.0 {
                    blend_px(rgba, w, x, y, [255, 255, 255, 245], ring);
                }
            }
        }
    }
    let label = badge.number.to_string();
    let scale = ((r / 7.5).round() as usize).clamp(1, 6);
    let text_w = label.len() * 6 * scale - scale;
    let text_h = 7 * scale;
    let tx = (badge.x.round() as isize) - (text_w as isize) / 2;
    let ty = (badge.y.round() as isize) - (text_h as isize) / 2;
    draw_bitmap_text(rgba, w, h, tx, ty, &label, scale, [255, 255, 255, 255]);
}

fn draw_keystroke_hud(rgba: &mut [u8], w: usize, h: usize, text: &str) {
    let scale = (h / 320).clamp(1, 4);
    let char_count = text.chars().count().min(32);
    if char_count == 0 {
        return;
    }
    let text_w = char_count * 6 * scale - scale;
    let text_h = 7 * scale;
    let pad_x = 8 * scale;
    let pad_y = 5 * scale;
    let box_w = (text_w + pad_x * 2).min(w);
    let box_h = (text_h + pad_y * 2).min(h);
    let bx0 = (w.saturating_sub(box_w)) / 2;
    let by0 = h.saturating_sub(box_h + (h / 14).max(8));
    let corner_r = (box_h as f32) * 0.35;

    for y in by0..(by0 + box_h).min(h) {
        for x in bx0..(bx0 + box_w).min(w) {
            let lx = (x - bx0) as f32 + 0.5;
            let ly = (y - by0) as f32 + 0.5;
            let qx = (lx - (box_w as f32) * 0.5).abs() - ((box_w as f32) * 0.5 - corner_r);
            let qy = (ly - (box_h as f32) * 0.5).abs() - ((box_h as f32) * 0.5 - corner_r);
            let sdf = (qx.max(0.0).hypot(qy.max(0.0))) + qx.min(0.0).max(qy.min(0.0)) - corner_r;
            if sdf < 0.8 {
                let cov = (0.6 - sdf).clamp(0.0, 1.0);
                blend_px(rgba, w, x, y, [22, 26, 34, 224], cov);
            }
        }
    }
    let tx = (bx0 + pad_x) as isize;
    let ty = (by0 + pad_y) as isize;
    let truncated: String = text.chars().take(32).collect();
    draw_bitmap_text(rgba, w, h, tx, ty, &truncated, scale, [248, 250, 252, 255]);
}

#[allow(clippy::too_many_arguments)]
fn draw_bitmap_text(rgba: &mut [u8], w: usize, h: usize, x0: isize, y0: isize, text: &str, scale: usize, color: [u8; 4]) {
    let mut cx = x0;
    for ch in text.chars() {
        let rows = glyph_5x7(ch.to_ascii_uppercase());
        for (ry, &bits) in rows.iter().enumerate() {
            for rx in 0..5usize {
                if (bits & (1 << (4 - rx))) == 0 {
                    continue;
                }
                for sy in 0..scale {
                    for sx in 0..scale {
                        let px = cx + ((rx * scale + sx) as isize);
                        let py = y0 + ((ry * scale + sy) as isize);
                        if px >= 0 && py >= 0 && (px as usize) < w && (py as usize) < h {
                            blend_px(rgba, w, px as usize, py as usize, color, 1.0);
                        }
                    }
                }
            }
        }
        cx += (6 * scale) as isize;
    }
}

fn glyph_5x7(c: char) -> [u8; 7] {
    match c {
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110],
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        '+' => [0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000],
        '-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        ' ' => [0; 7],
        _ => [0b11111, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11111],
    }
}

/// Pure-Rust screen capture encoder: burns [`CaptureOverlayFrameSpec`] annotations (`SCUtilCaptureOverlays`)
/// onto each RGBA8 frame, converts to BT.709 limited-range `YUV420p`, encodes H.264/AVC packets via
/// [`filmcraft_h264enc`], and muxes a fast-start ISO-BMFF `.mp4` container via [`filmcraft_isobmff`].
pub fn encode_capture_frames_h264_mp4(
    frames_rgba: &[Vec<u8>],
    (width, height): (u32, u32),
    fps: u32,
    bitrate_kbps: u32,
    overlays: &[CaptureOverlayFrameSpec],
) -> std::result::Result<Vec<u8>, String> {
    if frames_rgba.is_empty() {
        return Err("at least one RGBA8 frame is required to encode capture MP4".into());
    }
    let w = (width.max(16) + 1) & !1;
    let h = (height.max(16) + 1) & !1;
    if w > 8192 || h > 8192 {
        return Err(format!("capture dimensions {w}x{h} exceed 8192x8192 encoder limit"));
    }
    let expected_len = (w as usize).saturating_mul(h as usize).saturating_mul(4);
    let safe_fps = fps.clamp(1, 240);
    let mut cfg = H264Config::new(w, h, safe_fps, 1);
    cfg.format = PacketFormat::LengthPrefixed;
    cfg.keyint = (safe_fps * 2).max(1);
    cfg.rate = RateControl::Vbr { target_kbps: bitrate_kbps.clamp(128, 100_000), max_kbps: bitrate_kbps.clamp(128, 100_000).saturating_mul(3) / 2 };

    let mut enc = H264RawEncoder::new(cfg).map_err(|e| format!("H.264 encoder init failed: {e}"))?;
    let cw = (w as usize).div_ceil(2);
    let (mut y_plane, mut u_plane, mut v_plane) = (Vec::new(), Vec::new(), Vec::new());
    let mut packets = Vec::new();

    for (idx, raw) in frames_rgba.iter().enumerate() {
        if raw.len() < expected_len {
            return Err(format!("frame {idx} has {} bytes, expected at least {expected_len} for {w}x{h} RGBA8", raw.len()));
        }
        let mut work = raw[..expected_len].to_vec();
        if let Some(ov) = overlays.get(idx).or_else(|| overlays.last()) {
            render_capture_overlays_rgba(&mut work, w, h, ov);
        }
        rgba_to_yuv420_8(&work, w as usize, h as usize, &mut y_plane, &mut u_plane, &mut v_plane);
        let yuv = YuvFrame { y: &y_plane, u: &u_plane, v: &v_plane, y_stride: w as usize, uv_stride: cw };
        let encoded = enc.try_encode(&yuv, idx as i64).map_err(|e| format!("H.264 encode frame {idx} failed: {e}"))?;
        packets.extend(encoded);
    }
    packets.extend(enc.flush());

    let avcc = AvcConfig::parse(&enc.avcc()).unwrap_or_else(|_| {
        let (sps, pps) = enc.sps_pps();
        AvcConfig::new(vec![sps], vec![pps], 4)
    });
    let sample_entry = SampleEntry::avc(avcc, w as u16, h as u16);
    let cursor = Cursor::new(Vec::new());
    let mut mux = Mp4Writer::new(cursor, WriterOptions::new(Brand::Mp4)).map_err(|e| format!("MP4 muxer init failed: {e}"))?;
    let mut track_cfg = TrackConfig::new(sample_entry, safe_fps);
    if enc.delay() > 0 {
        track_cfg.media_start = Some(1);
    }
    let track_id = mux.add_track(track_cfg).map_err(|e| format!("MP4 add_track failed: {e}"))?;
    for pkt in &packets {
        mux.write_sample(track_id, WriteSample { data: &pkt.data, duration: 1, composition_offset: (pkt.pts - pkt.dts) as i32, is_sync: pkt.keyframe })
            .map_err(|e| format!("MP4 write_sample failed: {e}"))?;
    }
    let finished = mux.finish_faststart().map_err(|e| format!("MP4 finish_faststart failed: {e}"))?;
    Ok(finished.into_inner())
}

// ---------------------------------------------------------------------------------------------
// Engine Command Handlers
// ---------------------------------------------------------------------------------------------

fn cmd_plan_session(_: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "recorder.planSession";
    let w = u64_p(p, "width").unwrap_or(1920) as u32;
    let h = u64_p(p, "height").unwrap_or(1080) as u32;
    let area = if let (Some(x), Some(y)) = (p.get("x").and_then(Value::as_i64), p.get("y").and_then(Value::as_i64)) {
        CaptureArea::CustomRect { x: x as i32, y: y as i32, width: w, height: h }
    } else {
        CaptureArea::FullScreen { display_index: u64_p(p, "display").unwrap_or(0) as u32, width: w, height: h }
    };
    let corner = str_p(p, "pipCorner").and_then(PipCorner::from_name).unwrap_or_default();
    let pip = WebcamPipConfig {
        enabled: bool_p(p, "webcamPip").unwrap_or(false),
        device_name: str_p(p, "webcamDevice").unwrap_or("Default Webcam").into(),
        corner,
        width_ratio: f64_p(p, "pipRatio").unwrap_or(0.22) as f32,
        round_mask: bool_p(p, "pipRound").unwrap_or(true),
    };
    let cfg = CaptureSessionConfig {
        area,
        fps: u64_p(p, "fps").unwrap_or(60) as u32,
        system_audio: bool_p(p, "systemAudio").unwrap_or(true),
        microphone: bool_p(p, "microphone").unwrap_or(true),
        webcam_pip: pip,
        schedule: None,
    };
    cfg.validate().map_err(|e| bad(CMD, e))?;
    let (cw, ch) = cfg.area.dimensions();
    let pip_rect = cfg.webcam_pip.compute_rect(cw, ch, 24);
    Ok(json!({
        "config": cfg,
        "canvasSize": [cw, ch],
        "audioTracks": cfg.audio_track_count(),
        "pipRect": pip_rect,
    }))
}

fn cmd_check_schedule(_: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "recorder.checkSchedule";
    let start = u64_p(p, "startEpochMs").ok_or_else(|| bad(CMD, "need `startEpochMs`"))?;
    let dur = u64_p(p, "durationSec").ok_or_else(|| bad(CMD, "need `durationSec`"))?;
    let now = u64_p(p, "nowEpochMs").ok_or_else(|| bad(CMD, "need `nowEpochMs`"))?;
    let post_action = str_p(p, "postAction").and_then(PostRecordAction::from_name).unwrap_or_default();
    let sched = RecordSchedule { enabled: true, start_epoch_ms: start, duration_sec: dur, post_action };
    serde_json::to_value(sched.evaluate(now)).map_err(|e| EngineError::Other(e.to_string()))
}

fn cmd_render_overlays(_: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "recorder.renderOverlays";
    let w = u64_p(p, "width").ok_or_else(|| bad(CMD, "need `width`"))? as u32;
    let h = u64_p(p, "height").ok_or_else(|| bad(CMD, "need `height`"))? as u32;
    let b64 = str_p(p, "rgbaBase64").ok_or_else(|| bad(CMD, "need `rgbaBase64`"))?;
    let mut rgba = decode_base64(b64).map_err(|e| bad(CMD, format!("invalid `rgbaBase64`: {e}")))?;
    let overlay_val = p.get("overlay").cloned().unwrap_or_else(|| json!({}));
    let spec: CaptureOverlayFrameSpec = serde_json::from_value(overlay_val).map_err(|e| bad(CMD, format!("invalid `overlay`: {e}")))?;
    render_capture_overlays_rgba(&mut rgba, w, h, &spec);
    Ok(json!({
        "width": w,
        "height": h,
        "rgbaBase64": encode_base64(&rgba),
    }))
}

fn cmd_encode_capture_mp4(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "recorder.encodeCaptureMp4";
    let fps = u64_p(p, "fps").unwrap_or(30).clamp(1, 240) as u32;
    let kbps = u64_p(p, "bitrateKbps").unwrap_or(4_000).clamp(128, 100_000) as u32;
    let overlays: Vec<CaptureOverlayFrameSpec> =
        p.get("overlays").and_then(Value::as_array).map(|arr| arr.iter().filter_map(|v| serde_json::from_value(v.clone()).ok()).collect()).unwrap_or_default();

    let (w, h, frames) = if let Some(arr) = p.get("framesBase64").and_then(Value::as_array) {
        let fw = u64_p(p, "width").ok_or_else(|| bad(CMD, "need `width` with `framesBase64`"))? as u32;
        let fh = u64_p(p, "height").ok_or_else(|| bad(CMD, "need `height` with `framesBase64`"))? as u32;
        let mut decoded = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().take(1800).enumerate() {
            let b64 = item.as_str().ok_or_else(|| bad(CMD, format!("frame {idx} must be a base64 string")))?;
            decoded.push(decode_base64(b64).map_err(|e| bad(CMD, format!("frame {idx} base64 error: {e}")))?);
        }
        (fw, fh, decoded)
    } else if let Some(seq) = s.active_sequence() {
        let rate = seq.settings.frame_rate;
        let fd = rate.frame_duration().0.max(1);
        let n_frames = (u64_p(p, "maxFrames").unwrap_or(24) as usize).clamp(1, 300).min(((seq.duration().0 / fd) as usize).max(1));
        let mut rendered = Vec::with_capacity(n_frames);
        let (mut rw, mut rh) = (0u32, 0u32);
        for fi in 0..n_frames {
            if let Some(img) = s.render_program_at(0.25, Tick(fi as i64 * fd))
                && img.w >= 16
                && img.h >= 16
            {
                let ew = (img.w as u32) & !1;
                let eh = (img.h as u32) & !1;
                if rw == 0 {
                    rw = ew;
                    rh = eh;
                }
                if ew == rw && eh == rh {
                    let full = img.over_black_rgba8();
                    let mut cropped = Vec::with_capacity((rw * rh * 4) as usize);
                    for y in 0..(rh as usize) {
                        let row = y * img.w * 4;
                        cropped.extend_from_slice(&full[row..row + (rw as usize) * 4]);
                    }
                    rendered.push(cropped);
                }
            }
        }
        if rendered.is_empty() {
            return Err(bad(CMD, "could not render frames from active sequence"));
        }
        (rw, rh, rendered)
    } else {
        return Err(bad(CMD, "supply `framesBase64` or open an active sequence"));
    };

    let mp4_bytes = encode_capture_frames_h264_mp4(&frames, (w, h), fps, kbps, &overlays).map_err(|e| bad(CMD, e))?;
    if let Some(out_path) = str_p(p, "outPath") {
        s.services.write_file(out_path, &mp4_bytes).map_err(|e| bad(CMD, format!("cannot write `{out_path}`: {e}")))?;
        return Ok(json!({
            "outPath": out_path,
            "bytes": mp4_bytes.len(),
            "frames": frames.len(),
            "width": w,
            "height": h,
        }));
    }
    Ok(json!({
        "bytes": mp4_bytes.len(),
        "frames": frames.len(),
        "width": w,
        "height": h,
        "base64": encode_base64(&mp4_bytes),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_scheduler_and_capture_pip_layout_evaluate_correctly() {
        let sched = RecordSchedule { enabled: true, start_epoch_ms: 10_000, duration_sec: 30, post_action: PostRecordAction::OpenInEditor };
        assert_eq!(sched.evaluate(7_500), SchedulePhase::Waiting { starts_in_ms: 2_500 });
        assert_eq!(sched.evaluate(25_000), SchedulePhase::Recording { elapsed_ms: 15_000, remaining_ms: 15_000 });
        assert_eq!(sched.evaluate(45_000), SchedulePhase::Completed { post_action: PostRecordAction::OpenInEditor });

        let cfg = CaptureSessionConfig {
            area: CaptureArea::CustomRect { x: 100, y: 80, width: 1920, height: 1080 },
            fps: 60,
            system_audio: true,
            microphone: true,
            webcam_pip: WebcamPipConfig { enabled: true, corner: PipCorner::BottomRight, width_ratio: 0.20, round_mask: false, ..Default::default() },
            schedule: Some(sched),
        };
        cfg.validate().expect("valid capture session");
        assert_eq!(cfg.audio_track_count(), 2);
        let (px, py, pw, ph) = cfg.webcam_pip.compute_rect(1920, 1080, 24).expect("pip rect");
        assert_eq!(pw, 384);
        assert_eq!(ph, 216);
        assert_eq!(px, 1920 - 384 - 24);
        assert_eq!(py, 1080 - 216 - 24);
    }

    #[test]
    fn scutil_capture_overlays_render_halo_ripples_shaped_arrows_steps_and_hud() {
        let w = 160u32;
        let h = 120u32;
        let mut frame = vec![16u8; (w * h * 4) as usize];
        for px in frame.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        let spec = CaptureOverlayFrameSpec {
            cursor_pos: Some((40.0, 35.0)),
            cursor_halo_radius: 14.0,
            cursor_halo_color: [255, 230, 64, 160],
            click_ripples: vec![ClickRipple { x: 40.0, y: 35.0, button: ClickButton::Left, age_sec: 0.15, duration_sec: 0.4, max_radius_px: 26.0 }],
            keystroke_hud: Some("Ctrl+Shift+S".into()),
            step_badges: vec![NumberedStepBadge { x: 120.0, y: 30.0, number: 1, radius_px: 12.0, color: [235, 64, 52, 255] }],
            shaped_arrows: vec![ShapedArrow {
                start_x: 20.0,
                start_y: 70.0,
                end_x: 110.0,
                end_y: 70.0,
                tail_width_px: 3.0,
                head_width_px: 18.0,
                color: [46, 204, 113, 255],
            }],
        };

        render_capture_overlays_rgba(&mut frame, w, h, &spec);

        // Cursor halo center brightened in yellow
        let halo_px = &frame[((35 * w + 40) * 4) as usize..((35 * w + 40) * 4 + 3) as usize];
        assert!(halo_px[0] > 150 && halo_px[1] > 130, "cursor halo rendered: {halo_px:?}");

        // Tapered Shaped Arrow midpoint (x=65, y=70) painted emerald green
        let arrow_px = &frame[((70 * w + 65) * 4) as usize..((70 * w + 65) * 4 + 3) as usize];
        assert!(arrow_px[1] > 180 && arrow_px[0] < 80, "tapered shaped arrow rendered: {arrow_px:?}");

        // Numbered step badge `1` center/fill painted
        let badge_edge = &frame[((30 * w + 114) * 4) as usize..((30 * w + 114) * 4 + 3) as usize];
        assert!(badge_edge[0] > 180, "step badge rendered: {badge_edge:?}");

        // Bottom HUD pill rendered above bottom edge
        let hud_y = 104u32;
        let any_hud_ink = (50..110).any(|x| {
            let i = ((hud_y * w + x) * 4) as usize;
            frame[i] != 16 || frame[i + 1] != 16 || frame[i + 2] != 16
        });
        assert!(any_hud_ink, "keystroke HUD pill rendered");
    }

    #[test]
    fn capture_h264_mp4_encoder_and_lossless_tkhd_rotation_roundtrip() {
        use crate::movavi_converter::{RotationDegrees, patch_mp4_tkhd_rotation_bytes};

        let (w, h) = (64u32, 48u32);
        let mut frames = Vec::new();
        for fi in 0..6u8 {
            let mut rgba = vec![0u8; (w * h * 4) as usize];
            for px in rgba.as_chunks_mut::<4>().0 {
                *px = [30 + fi * 20, 80, 190, 255];
            }
            frames.push(rgba);
        }
        let overlays = vec![CaptureOverlayFrameSpec {
            cursor_pos: Some((32.0, 24.0)),
            cursor_halo_radius: 10.0,
            cursor_halo_color: [255, 220, 40, 180],
            keystroke_hud: Some("Ctrl+R".into()),
            ..Default::default()
        }];

        let mp4 = encode_capture_frames_h264_mp4(&frames, (w, h), 30, 1_500, &overlays).expect("encode H.264 MP4");
        assert!(mp4.len() > 256);
        assert_eq!(&mp4[4..8], b"ftyp", "fast-start ISO-BMFF starts with ftyp");
        assert!(mp4.windows(4).any(|w4| w4 == b"moov"), "contains moov box");
        assert!(mp4.windows(4).any(|w4| w4 == b"avc1"), "contains H.264 avc1 sample entry");

        // Lossless SuperSpeed 90° tkhd rotation on the real H.264 MP4 container
        let (rotated_mp4, patched_tracks) = patch_mp4_tkhd_rotation_bytes(&mp4, RotationDegrees::Deg90).expect("patch tkhd 90°");
        assert_eq!(patched_tracks, 1);
        assert_eq!(rotated_mp4.len(), mp4.len(), "zero-re-encode stream copy keeps exact byte length");
        assert_ne!(rotated_mp4, mp4, "tkhd matrix bytes changed");

        // Engine command round-trip (`recorder.encodeCaptureMp4` + `converter.losslessRotateMp4`)
        let mut s = Session::default();
        s.execute("file.openDemoProject", json!({})).expect("open demo");
        let enc_res = s.execute("recorder.encodeCaptureMp4", json!({"maxFrames": 3, "fps": 24})).expect("cmd encodeCaptureMp4");
        let b64 = enc_res["base64"].as_str().expect("mp4 base64");
        let rot_res = s.execute("converter.losslessRotateMp4", json!({"rotation": 180, "base64": b64})).expect("cmd losslessRotateMp4");
        assert_eq!(rot_res["patchedTracks"], 1);
    }
}
