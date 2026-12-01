//! Cross-platform **Mac (`macOS`)**, **iPad (`iPadOS`)**, and **Samsung Galaxy Tab (`Android`)**
//! touch metrics, Apple Pencil & S-Pen stylus/palm-rejection state, multi-finger canvas/timeline
//! gesture recognizer (**2-finger tap Undo**, **3-finger tap Redo**, **2-finger pan & pinch zoom**),
//! safe-area insets, and pure byte-buffer document/plugin ingestion router.
//!
//! 100% pure Safe Rust (`#![forbid(unsafe_code)]`), compiling identically across `aarch64-apple-darwin`,
//! `aarch64-apple-ios`, `aarch64-linux-android`, `x86_64-pc-windows-msvc`, `x86_64-unknown-linux-gnu`,
//! and `wasm32-unknown-unknown`.

use std::collections::BTreeMap;

use egui::{Pos2, TouchId, TouchPhase, Vec2};
use serde::{Deserialize, Serialize};

/// Maximum duration (seconds) for a 2-finger Undo or 3-finger Redo quick tap.
const MULTI_TAP_MAX_DURATION_SEC: f64 = 0.34;
/// Maximum finger travel (logical points) before a multi-touch sequence becomes a pan/pinch instead of a tap.
const MULTI_TAP_MAX_TRAVEL_PT: f32 = 18.0;
/// Grace window (seconds) after an Apple Pencil / S-Pen contact during which stray single-finger palm touches are ignored.
const PALM_REJECT_WINDOW_SEC: f64 = 0.28;

/// Target device form factor for adaptive density, hit targets, and gesture defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceFormFactor {
    /// Apple Silicon / Intel Mac (`macOS` ??Trackpad pinch/pan, Sidecar Apple Pencil, CFBundle plugins).
    MacDesktop,
    /// Apple iPad (`iPadOS` ??Apple HIG `44pt` hit targets, Apple Pencil Pro, `UIDocumentPicker` streams).
    IPadOs,
    /// Android tablet / Samsung Galaxy Tab (`Android` ??Material 3 `48dp` hit targets, S-Pen EMR, SAF streams).
    AndroidTablet,
    /// Desktop Windows / Linux workstation.
    DesktopOther,
    /// Browser (`wasm32-unknown-unknown` ??iPad Safari / Galaxy Tab Chrome / desktop web).
    Web,
}

impl DeviceFormFactor {
    /// Detects the compiled host form factor at runtime/compile-time without OS FFI.
    pub const fn detect_host() -> Self {
        if cfg!(target_os = "ios") {
            Self::IPadOs
        } else if cfg!(target_os = "android") {
            Self::AndroidTablet
        } else if cfg!(target_os = "macos") {
            Self::MacDesktop
        } else if cfg!(target_arch = "wasm32") {
            Self::Web
        } else {
            Self::DesktopOther
        }
    }

    /// Returns `true` when the primary OS interaction model is finger/stylus touch (`iPadOS` & `Android`).
    pub const fn is_touch_first(self) -> bool {
        matches!(self, Self::IPadOs | Self::AndroidTablet)
    }

    /// Human-readable badge shown in Preferences / Titlebar (`"iPadOS"`, `"Galaxy Tab / Android"`, `"macOS"`, ??.
    pub const fn label(self) -> &'static str {
        match self {
            Self::MacDesktop => "macOS",
            Self::IPadOs => "iPadOS",
            Self::AndroidTablet => "Galaxy Tab / Android",
            Self::DesktopOther => "Desktop",
            Self::Web => "Web",
        }
    }
}

/// User preference for **Tablet Touch Mode** (`Auto`, `Desktop`, or `TabletTouch`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabletModePref {
    /// Automatically enables touch-sized controls on `iPadOS` & `AndroidTablet` (or once multi-touch input arrives).
    #[default]
    Auto,
    /// Compact desktop layout (e.g. Mac, Windows, iPad with Magic Keyboard, or Galaxy Tab in Samsung DeX).
    Desktop,
    /// Forces touch-sized hit targets (`44pt`/`48dp`), enlarged faders/scrubbers, and gesture HUD on any OS.
    TabletTouch,
}

impl TabletModePref {
    pub const fn resolve(self, form: DeviceFormFactor, saw_touch: bool) -> bool {
        match self {
            Self::Auto => form.is_touch_first() || (matches!(form, DeviceFormFactor::Web) && saw_touch),
            Self::Desktop => false,
            Self::TabletTouch => true,
        }
    }
}

/// Logical safe-area margins (iPadOS status bar + Home indicator, Android camera cutout + gesture bar).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SafeAreaInsets {
    pub top: f32,
    pub bottom: f32,
    pub left: f32,
    pub right: f32,
}

impl SafeAreaInsets {
    pub const fn default_for(form: DeviceFormFactor) -> Self {
        match form {
            DeviceFormFactor::IPadOs => Self { top: 24.0, bottom: 20.0, left: 0.0, right: 0.0 },
            DeviceFormFactor::AndroidTablet => Self { top: 24.0, bottom: 16.0, left: 0.0, right: 0.0 },
            DeviceFormFactor::MacDesktop | DeviceFormFactor::DesktopOther | DeviceFormFactor::Web => Self { top: 0.0, bottom: 0.0, left: 0.0, right: 0.0 },
        }
    }
}

/// Ergonomic spacing and hit-target metrics for desktop vs. iPad (`44pt` Apple HIG) vs. Galaxy Tab (`48dp` Material 3).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TouchMetrics {
    pub min_hit_target_pt: f32,
    pub interact_height_pt: f32,
    pub button_padding: [f32; 2],
    pub item_spacing: [f32; 2],
    pub slider_rail_height: f32,
    pub scroll_bar_width: f32,
    pub safe_area: SafeAreaInsets,
}

impl TouchMetrics {
    pub const fn for_device(form: DeviceFormFactor, touch_enabled: bool) -> Self {
        if !touch_enabled {
            return Self {
                min_hit_target_pt: 24.0,
                interact_height_pt: 24.0,
                button_padding: [8.0, 3.0],
                item_spacing: [6.0, 4.0],
                slider_rail_height: 4.0,
                scroll_bar_width: 8.0,
                safe_area: SafeAreaInsets { top: 0.0, bottom: 0.0, left: 0.0, right: 0.0 },
            };
        }
        let min_hit = match form {
            DeviceFormFactor::AndroidTablet => 48.0,
            _ => 44.0,
        };
        Self {
            min_hit_target_pt: min_hit,
            interact_height_pt: min_hit * 0.86,
            button_padding: [12.0, 8.0],
            item_spacing: [8.0, 6.0],
            slider_rail_height: 8.0,
            scroll_bar_width: 12.0,
            safe_area: SafeAreaInsets::default_for(form),
        }
    }
}

/// Applies touch-ergonomic widget sizing (`44pt` iPadOS / `48dp` Galaxy Tab) or restores desktop sizing on `ctx`.
pub fn apply_touch_style(ctx: &egui::Context, form: DeviceFormFactor, touch_enabled: bool) -> TouchMetrics {
    let m = TouchMetrics::for_device(form, touch_enabled);
    ctx.global_style_mut(|s| {
        s.spacing.interact_size = egui::vec2(m.min_hit_target_pt, m.interact_height_pt);
        s.spacing.button_padding = egui::vec2(m.button_padding[0], m.button_padding[1]);
        s.spacing.item_spacing = egui::vec2(m.item_spacing[0], m.item_spacing[1]);
        s.spacing.slider_rail_height = m.slider_rail_height;
        s.spacing.scroll.bar_width = m.scroll_bar_width;
    });
    m
}

/// Active stylus hardware family.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StylusVendor {
    ApplePencil,
    SamsungSPen,
    GenericPen,
}

/// Normalized Apple Pencil / Samsung S-Pen sample for pressure-sensitive brushes, masks, and timeline trim.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StylusSample {
    pub pos: Pos2,
    pub pressure: f32,
    pub tilt_deg: [f32; 2],
    pub barrel_button: bool,
    pub eraser: bool,
    pub vendor: StylusVendor,
}

impl StylusSample {
    pub fn default_vendor_for(form: DeviceFormFactor) -> StylusVendor {
        match form {
            DeviceFormFactor::IPadOs | DeviceFormFactor::MacDesktop => StylusVendor::ApplePencil,
            DeviceFormFactor::AndroidTablet => StylusVendor::SamsungSPen,
            DeviceFormFactor::DesktopOther | DeviceFormFactor::Web => StylusVendor::GenericPen,
        }
    }
}

/// High-level semantic gesture recognized from multi-touch / trackpad / stylus input.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TabletGestureAction {
    /// **2-finger quick tap** -> Undo (`edit.undo`).
    Undo,
    /// **3-finger quick tap** -> Redo (`edit.redo`).
    Redo,
    /// Two-finger pinch or trackpad magnify (`factor > 1.0` zooms in, `< 1.0` zooms out).
    PinchZoom { factor: f32, center: Option<Pos2> },
    /// Two-finger canvas / timeline pan delta in logical points.
    TwoFingerPan { delta: Vec2 },
}

#[derive(Clone, Copy, Debug)]
struct TouchPointTrack {
    start_pos: Pos2,
    curr_pos: Pos2,
}

/// Stateful multi-touch & stylus gesture recognizer shared by FilmCraft, PhotoCraft, SoundCraft, and Craft-Launcher.
#[derive(Clone, Debug)]
pub struct TabletGestureRecognizer {
    form_factor: DeviceFormFactor,
    pref: TabletModePref,
    active_touches: BTreeMap<u64, TouchPointTrack>,
    seq_start_time: f64,
    seq_max_fingers: usize,
    seq_max_travel: f32,
    prev_two_finger_span: Option<f32>,
    prev_two_finger_mid: Option<Pos2>,
    last_stylus_time: f64,
    last_stylus: Option<StylusSample>,
    saw_touch_input: bool,
}

impl Default for TabletGestureRecognizer {
    fn default() -> Self {
        Self::new(DeviceFormFactor::detect_host())
    }
}

impl TabletGestureRecognizer {
    pub fn new(form_factor: DeviceFormFactor) -> Self {
        Self {
            form_factor,
            pref: TabletModePref::Auto,
            active_touches: BTreeMap::new(),
            seq_start_time: 0.0,
            seq_max_fingers: 0,
            seq_max_travel: 0.0,
            prev_two_finger_span: None,
            prev_two_finger_mid: None,
            last_stylus_time: f64::NEG_INFINITY,
            last_stylus: None,
            saw_touch_input: false,
        }
    }

    pub const fn form_factor(&self) -> DeviceFormFactor {
        self.form_factor
    }

    pub const fn mode_pref(&self) -> TabletModePref {
        self.pref
    }

    pub fn set_mode_pref(&mut self, pref: TabletModePref) {
        self.pref = pref;
    }

    /// Returns `true` when touch-first metrics & gesture affordances should be active.
    pub const fn is_touch_mode_active(&self) -> bool {
        self.pref.resolve(self.form_factor, self.saw_touch_input)
    }

    pub const fn last_stylus(&self) -> Option<StylusSample> {
        self.last_stylus
    }

    /// Records a high-precision native Apple Pencil (`UITouch.type == .pencil`) or Samsung S-Pen
    /// (`MotionEvent.TOOL_TYPE_STYLUS`) sample and arms palm rejection against stray single-finger touches.
    pub fn record_stylus_sample(&mut self, mut sample: StylusSample, time_sec: f64) {
        sample.pressure = if sample.pressure.is_finite() { sample.pressure.clamp(0.0, 1.0) } else { 0.5 };
        self.last_stylus = Some(sample);
        self.last_stylus_time = time_sec;
    }

    /// Returns `true` when single-finger touch input should be rejected as resting-palm contact.
    pub fn should_reject_single_finger_palm(&self, time_sec: f64) -> bool {
        self.active_touches.len() <= 1 && (time_sec - self.last_stylus_time) >= 0.0 && (time_sec - self.last_stylus_time) <= PALM_REJECT_WINDOW_SEC
    }

    /// Processes one frame of `egui::Event`s and returns any semantic multi-finger gestures
    /// (**2-finger tap -> Undo**, **3-finger tap -> Redo**, **2-finger pinch zoom**, **2-finger pan**).
    pub fn ingest_egui_events(&mut self, events: &[egui::Event], time_sec: f64) -> Vec<TabletGestureAction> {
        let mut actions = Vec::new();
        for ev in events {
            match *ev {
                egui::Event::Touch { id, phase, pos, force, .. } => {
                    self.saw_touch_input = true;
                    if let Some(f) = force
                        && f > 0.0
                        && self.active_touches.len() <= 1
                    {
                        self.last_stylus = Some(StylusSample {
                            pos,
                            pressure: f.clamp(0.0, 1.0),
                            tilt_deg: [0.0, 0.0],
                            barrel_button: false,
                            eraser: false,
                            vendor: StylusSample::default_vendor_for(self.form_factor),
                        });
                    }
                    self.handle_touch(id, phase, pos, time_sec, &mut actions);
                }
                egui::Event::Zoom(factor) if factor.is_finite() && (factor - 1.0).abs() > 1e-3 => {
                    actions.push(TabletGestureAction::PinchZoom { factor, center: None });
                }
                _ => {}
            }
        }
        actions
    }

    fn handle_touch(&mut self, id: TouchId, phase: TouchPhase, pos: Pos2, time_sec: f64, out: &mut Vec<TabletGestureAction>) {
        match phase {
            TouchPhase::Start => {
                if self.active_touches.is_empty() {
                    self.seq_start_time = time_sec;
                    self.seq_max_fingers = 0;
                    self.seq_max_travel = 0.0;
                    self.prev_two_finger_span = None;
                    self.prev_two_finger_mid = None;
                }
                self.active_touches.insert(id.0, TouchPointTrack { start_pos: pos, curr_pos: pos });
                self.seq_max_fingers = self.seq_max_fingers.max(self.active_touches.len());
                self.refresh_two_finger_baseline();
            }
            TouchPhase::Move => {
                if let Some(t) = self.active_touches.get_mut(&id.0) {
                    t.curr_pos = pos;
                    let travel = pos.distance(t.start_pos);
                    if travel > self.seq_max_travel {
                        self.seq_max_travel = travel;
                    }
                }
                if self.active_touches.len() == 2 && self.seq_max_travel > MULTI_TAP_MAX_TRAVEL_PT {
                    self.emit_two_finger_pan_and_pinch(out);
                }
            }
            TouchPhase::End => {
                self.active_touches.remove(&id.0);
                self.prev_two_finger_span = None;
                self.prev_two_finger_mid = None;
                if self.active_touches.is_empty() {
                    let dt = (time_sec - self.seq_start_time).max(0.0);
                    if dt <= MULTI_TAP_MAX_DURATION_SEC && self.seq_max_travel <= MULTI_TAP_MAX_TRAVEL_PT {
                        if self.seq_max_fingers == 2 {
                            out.push(TabletGestureAction::Undo);
                        } else if self.seq_max_fingers == 3 {
                            out.push(TabletGestureAction::Redo);
                        }
                    }
                    self.seq_max_fingers = 0;
                    self.seq_max_travel = 0.0;
                }
            }
            TouchPhase::Cancel => {
                self.active_touches.clear();
                self.seq_max_fingers = 0;
                self.seq_max_travel = 0.0;
                self.prev_two_finger_span = None;
                self.prev_two_finger_mid = None;
            }
        }
    }

    fn refresh_two_finger_baseline(&mut self) {
        if self.active_touches.len() == 2 {
            let mut it = self.active_touches.values();
            if let (Some(a), Some(b)) = (it.next(), it.next()) {
                self.prev_two_finger_span = Some(a.curr_pos.distance(b.curr_pos).max(1.0));
                self.prev_two_finger_mid = Some(Pos2::new(0.5 * (a.curr_pos.x + b.curr_pos.x), 0.5 * (a.curr_pos.y + b.curr_pos.y)));
            }
        }
    }

    fn emit_two_finger_pan_and_pinch(&mut self, out: &mut Vec<TabletGestureAction>) {
        let mut it = self.active_touches.values();
        let (Some(a), Some(b)) = (it.next(), it.next()) else { return };
        let span = a.curr_pos.distance(b.curr_pos).max(1.0);
        let mid = Pos2::new(0.5 * (a.curr_pos.x + b.curr_pos.x), 0.5 * (a.curr_pos.y + b.curr_pos.y));
        if let Some(prev_mid) = self.prev_two_finger_mid {
            let delta = mid - prev_mid;
            if delta.length_sq() > 0.25 {
                out.push(TabletGestureAction::TwoFingerPan { delta });
            }
        }
        if let Some(prev_span) = self.prev_two_finger_span
            && prev_span > 4.0
        {
            let factor = (span / prev_span).clamp(0.5, 2.0);
            if (factor - 1.0).abs() > 0.008 {
                out.push(TabletGestureAction::PinchZoom { factor, center: Some(mid) });
            }
        }
        self.prev_two_finger_span = Some(span);
        self.prev_two_finger_mid = Some(mid);
    }
}

/// Semantic category of an in-memory file buffer delivered by iPadOS `Files.app` / AirDrop or
/// Samsung Galaxy Tab Android SAF (`content://`) document pickers (where host filesystem paths may not exist).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MobileDroppedPayloadKind {
    FilmCraftProject,
    MovaviEffectsPack,
    PhotoDocument,
    SoundSession,
    PortablePluginPackage,
    MediaAsset,
}

/// Classifies an incoming mobile/tablet file (`file_name` + raw `bytes`) without touching `std::fs`.
pub fn classify_mobile_payload(file_name: &str, bytes: &[u8]) -> MobileDroppedPayloadKind {
    let lower = file_name.trim().rsplit(['/', '\\']).next().unwrap_or(file_name).to_ascii_lowercase();
    if lower.ends_with(".mpack") {
        return MobileDroppedPayloadKind::MovaviEffectsPack;
    }
    if lower.ends_with(".fcproj")
        || lower.ends_with(".mepx")
        || lower.ends_with(".mepb")
        || lower.ends_with(".mepj")
        || lower.ends_with(".prproj")
        || lower.ends_with(".fcpxml")
        || lower.ends_with(".otio")
    {
        return MobileDroppedPayloadKind::FilmCraftProject;
    }
    if lower.ends_with(".craftpkg")
        || lower.ends_with(".8bf")
        || lower.ends_with(".8bi")
        || lower.ends_with(".prm")
        || lower.ends_with(".aex")
        || lower.ends_with(".aip")
        || lower.ends_with(".ofx")
        || lower.ends_with(".frei0r")
        || lower.ends_with(".vst3")
        || lower.ends_with(".clap")
        || lower.ends_with(".dctl")
        || lower.ends_with(".drfx")
        || lower.ends_with(".wasm")
        || lower.ends_with(".plugin.zip")
        || lower.ends_with(".vst3.zip")
        || lower.ends_with(".clap.zip")
        || lower.ends_with(".ofx.zip")
    {
        return MobileDroppedPayloadKind::PortablePluginPackage;
    }
    if bytes.starts_with(b"PK\x03\x04") && (bytes.windows(14).any(|w| w == b"Contents/MacOS") || bytes.windows(17).any(|w| w == b"Contents/Binaries")) {
        return MobileDroppedPayloadKind::PortablePluginPackage;
    }
    if lower.ends_with(".scraft") || lower.ends_with(".sesx") || lower.ends_with(".aaf") {
        return MobileDroppedPayloadKind::SoundSession;
    }
    if lower.ends_with(".psd")
        || lower.ends_with(".psb")
        || lower.ends_with(".xcf")
        || lower.ends_with(".kra")
        || lower.ends_with(".ora")
        || lower.ends_with(".dng")
        || lower.ends_with(".heic")
        || lower.ends_with(".avif")
        || lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".webp")
        || lower.ends_with(".tif")
        || lower.ends_with(".tiff")
    {
        return MobileDroppedPayloadKind::PhotoDocument;
    }
    MobileDroppedPayloadKind::MediaAsset
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch_ev(id: u64, phase: TouchPhase, x: f32, y: f32) -> egui::Event {
        egui::Event::Touch { device_id: egui::TouchDeviceId(0), id: TouchId(id), phase, pos: egui::pos2(x, y), force: Some(0.5) }
    }

    #[test]
    fn ipad_and_galaxy_tab_metrics_follow_apple_hig_44pt_and_material_48dp() {
        let ipad = TouchMetrics::for_device(DeviceFormFactor::IPadOs, true);
        assert_eq!(ipad.min_hit_target_pt, 44.0);
        assert!(ipad.safe_area.bottom >= 20.0);

        let galaxy = TouchMetrics::for_device(DeviceFormFactor::AndroidTablet, true);
        assert_eq!(galaxy.min_hit_target_pt, 48.0);
        assert!(galaxy.safe_area.top >= 24.0);

        let mac = TouchMetrics::for_device(DeviceFormFactor::MacDesktop, false);
        assert_eq!(mac.min_hit_target_pt, 24.0);
        assert_eq!(mac.safe_area.top, 0.0);

        let ctx = egui::Context::default();
        let applied = apply_touch_style(&ctx, DeviceFormFactor::AndroidTablet, true);
        assert_eq!(applied.min_hit_target_pt, 48.0);
        assert_eq!(ctx.global_style().spacing.interact_size.x, 48.0);
    }

    #[test]
    fn two_finger_tap_triggers_undo_and_three_finger_tap_triggers_redo() {
        let mut rec = TabletGestureRecognizer::new(DeviceFormFactor::IPadOs);
        assert!(rec.is_touch_mode_active());

        // 2-finger quick tap -> Undo
        let start2 = [touch_ev(1, TouchPhase::Start, 120.0, 200.0), touch_ev(2, TouchPhase::Start, 180.0, 205.0)];
        assert!(rec.ingest_egui_events(&start2, 1.00).is_empty());
        let end2 = [touch_ev(1, TouchPhase::End, 121.0, 201.0), touch_ev(2, TouchPhase::End, 179.0, 204.0)];
        assert_eq!(rec.ingest_egui_events(&end2, 1.12), vec![TabletGestureAction::Undo]);

        // 3-finger quick tap -> Redo
        let start3 =
            [touch_ev(10, TouchPhase::Start, 100.0, 300.0), touch_ev(11, TouchPhase::Start, 150.0, 290.0), touch_ev(12, TouchPhase::Start, 200.0, 305.0)];
        assert!(rec.ingest_egui_events(&start3, 2.00).is_empty());
        let end3 = [touch_ev(10, TouchPhase::End, 102.0, 301.0), touch_ev(11, TouchPhase::End, 150.0, 292.0), touch_ev(12, TouchPhase::End, 199.0, 304.0)];
        assert_eq!(rec.ingest_egui_events(&end3, 2.15), vec![TabletGestureAction::Redo]);
    }

    #[test]
    fn two_finger_spread_emits_pinch_zoom_and_pan_without_false_undo() {
        let mut rec = TabletGestureRecognizer::new(DeviceFormFactor::AndroidTablet);
        let s = [touch_ev(1, TouchPhase::Start, 200.0, 200.0), touch_ev(2, TouchPhase::Start, 300.0, 200.0)];
        let _ = rec.ingest_egui_events(&s, 5.0);

        let mv = [touch_ev(1, TouchPhase::Move, 160.0, 220.0), touch_ev(2, TouchPhase::Move, 360.0, 220.0)];
        let acts = rec.ingest_egui_events(&mv, 5.1);
        assert!(acts.iter().any(|a| matches!(a, TabletGestureAction::PinchZoom { factor, .. } if *factor > 1.2)));
        assert!(acts.iter().any(|a| matches!(a, TabletGestureAction::TwoFingerPan { .. })));

        let end = [touch_ev(1, TouchPhase::End, 160.0, 220.0), touch_ev(2, TouchPhase::End, 360.0, 220.0)];
        let end_acts = rec.ingest_egui_events(&end, 5.2);
        assert!(!end_acts.contains(&TabletGestureAction::Undo));
    }

    #[test]
    fn apple_pencil_and_s_pen_arm_palm_rejection_and_route_mobile_byte_streams() {
        let mut rec = TabletGestureRecognizer::new(DeviceFormFactor::AndroidTablet);
        rec.record_stylus_sample(
            StylusSample {
                pos: egui::pos2(320.0, 240.0),
                pressure: 0.82,
                tilt_deg: [12.0, -5.0],
                barrel_button: false,
                eraser: false,
                vendor: StylusVendor::SamsungSPen,
            },
            10.0,
        );
        assert!(rec.should_reject_single_finger_palm(10.15));
        assert!(!rec.should_reject_single_finger_palm(10.50));

        assert_eq!(classify_mobile_payload("SummerEdit.mepx", b"{}"), MobileDroppedPayloadKind::FilmCraftProject);
        assert_eq!(classify_mobile_payload("VHS_Title_Pack.mpack", b"PK\x03\x04"), MobileDroppedPayloadKind::MovaviEffectsPack);
        assert_eq!(classify_mobile_payload("SwapRB.8bf.craftpkg", b"PK\x03\x04"), MobileDroppedPayloadKind::PortablePluginPackage);
        assert_eq!(classify_mobile_payload("MyMacBundle.zip", b"PK\x03\x04...Contents/MacOS/Glow"), MobileDroppedPayloadKind::PortablePluginPackage);
        assert_eq!(classify_mobile_payload("MasterMix.scraft", b"PK\x03\x04"), MobileDroppedPayloadKind::SoundSession);
        assert_eq!(classify_mobile_payload("Portrait.dng", b"II*\0"), MobileDroppedPayloadKind::PhotoDocument);
    }
}
