//! Movavi Suite 27 UI/UX enhancements for FilmCraft (`ui-egui`):
//! - **Effect & Preset Favorites (`★`)**: `BTreeSet<String>` favorite registry, `favorites_only`
//!   filter toggle, and `record_effect_usage` auto-favorite suggestion (`>= 3` uses, inspired by
//!   Movavi's `MigrateFavorites` UX).
//! - **Aspect-Ratio Mismatch Smart Prompt**: detects 9:16 vertical clips placed or imported into a
//!   16:9 sequence and offers 1-click `"Apply Blurred Backdrop (Vertical Fix)"` vs
//!   `"Change Sequence to 9:16"`.
//! - **Quick Movavi Actions**: 1-click UI actions & menu commands for Montage Wizard, Remove
//!   Silence, Detect Beats, SuperSpeed Lossless Trim, and FastTrack HD Proxy toggle.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

use filmcraft_engine::Session;
use filmcraft_engine::movavi_converter::{SmartFitInput, compute_smart_fit, converter_presets};
use filmcraft_engine::movavi_editor::{ProxyTier, detect_aspect_mismatch, montage_themes};
use filmcraft_engine::project::{ItemId, ItemKind};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::FilmcraftApp;

/// Usage count at which an effect or preset is suggested as a Favorite (`★`).
pub const AUTO_FAVORITE_THRESHOLD: u32 = 3;

/// Smart prompt state when a clip's aspect ratio differs significantly from the active sequence
/// (for example, importing or dropping a 9:16 vertical phone clip into a 16:9 sequence).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AspectMismatchPrompt {
    pub item: u64,
    pub clip_width: u32,
    pub clip_height: u32,
    pub seq_width: u32,
    pub seq_height: u32,
    pub is_vertical_in_landscape: bool,
    pub is_landscape_in_vertical: bool,
}

/// Serializable Movavi UX state stored on [`crate::state::UiState`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MovaviUi {
    /// Starred effect, transition, and preset identifiers (`★`).
    pub favorites: BTreeSet<String>,
    /// When true, the Effects panel filters to starred items only.
    pub favorites_only: bool,
    /// Cumulative apply counts per effect/preset id in this session.
    pub usage_counts: BTreeMap<String, u32>,
    /// Effects/presets that crossed [`AUTO_FAVORITE_THRESHOLD`] and await user confirmation.
    pub suggested_favorites: BTreeSet<String>,
    /// Auto-favorite suggestions explicitly dismissed by the user.
    pub dismissed_suggestions: BTreeSet<String>,
    /// Active smart prompt when a 9:16 clip meets a 16:9 sequence (or vice versa).
    pub aspect_mismatch_prompt: Option<AspectMismatchPrompt>,
    /// Last media item onto which `"Apply Blurred Backdrop (Vertical Fix)"` was applied.
    pub last_vertical_fix_item: Option<u64>,
    /// FastTrack HD proxy acceleration toggle.
    pub fasttrack_proxy_enabled: bool,
    /// Active FastTrack HD proxy resolution tier (`"360p"`, `"540p"`, `"720p"`).
    pub fasttrack_tier: String,
    /// SuperSpeed zero-re-encode stream-copy trim mode toggle.
    pub superspeed_trim_enabled: bool,
    /// Selected Montage Wizard (`FilmMaker`) theme id.
    pub montage_theme: String,
    /// Human-readable summary of the most recent Quick Movavi Action.
    pub last_action_summary: String,
    /// Whether the interactive Movavi Suite Studio dialog is open.
    pub studio_open: bool,
    /// Active tab in Movavi Suite Studio (`0 = Montage`, `1 = Converter`, `2 = Capture`).
    pub studio_tab: u8,
    /// Montage Wizard: fit clip durations to sequence audio beats.
    pub montage_fit_to_music: bool,
    /// Montage Wizard: optional opening title card text.
    pub montage_intro_text: String,
    /// Montage Wizard: optional closing title card text.
    pub montage_outro_text: String,
    /// Selected Converter profile id in Movavi Suite Studio.
    pub converter_preset_id: String,
    /// Smart Fit target file size in MB (`1..=500`).
    pub smart_fit_target_mb: u32,
    /// Screen Capture Overlays: cursor halo radius in px.
    pub capture_halo_radius_px: u32,
    /// Screen Capture Overlays: draw Movavi tapered Shaped Arrow.
    pub capture_show_arrow: bool,
    /// Screen Capture Overlays: numbered step callout badge (`0` = off).
    pub capture_step_badge: u32,
    /// Screen Capture Overlays: keystroke HUD label (e.g. `"Ctrl+Shift+S"`).
    pub capture_keystroke: String,
    /// Cross-platform Mac / iPad (`iPadOS`) / Galaxy Tab (`Android`) touch density preference.
    pub tablet_mode: crate::tablet_host::TabletModePref,
}

impl Default for MovaviUi {
    fn default() -> Self {
        Self {
            favorites: BTreeSet::new(),
            favorites_only: false,
            usage_counts: BTreeMap::new(),
            suggested_favorites: BTreeSet::new(),
            dismissed_suggestions: BTreeSet::new(),
            aspect_mismatch_prompt: None,
            last_vertical_fix_item: None,
            fasttrack_proxy_enabled: false,
            fasttrack_tier: "540p".into(),
            superspeed_trim_enabled: false,
            montage_theme: "travel".into(),
            last_action_summary: String::new(),
            studio_open: false,
            studio_tab: 0,
            montage_fit_to_music: true,
            montage_intro_text: String::new(),
            montage_outro_text: String::new(),
            converter_preset_id: "mp4_h264_1080p".into(),
            smart_fit_target_mb: 25,
            capture_halo_radius_px: 28,
            capture_show_arrow: false,
            capture_step_badge: 0,
            capture_keystroke: String::new(),
            tablet_mode: crate::tablet_host::TabletModePref::Auto,
        }
    }
}

impl MovaviUi {
    /// Returns whether `id` is currently starred (`★`).
    pub fn is_favorite(&self, id: &str) -> bool {
        self.favorites.contains(id)
    }

    /// Toggles `id` in [`Self::favorites`], returning its new favorite state.
    pub fn toggle_favorite(&mut self, id: &str) -> bool {
        let key = id.trim();
        if key.is_empty() {
            return false;
        }
        if self.favorites.remove(key) {
            false
        } else {
            self.suggested_favorites.remove(key);
            self.favorites.insert(key.to_string());
            true
        }
    }

    /// Increments usage for `id` and queues an auto-favorite suggestion once usage reaches
    /// [`AUTO_FAVORITE_THRESHOLD`] (`>= 3`), returning `true` when newly suggested.
    pub fn record_effect_usage(&mut self, id: &str) -> bool {
        let key = id.trim();
        if key.is_empty() {
            return false;
        }
        let next = self.usage_counts.get(key).copied().unwrap_or(0).saturating_add(1);
        self.usage_counts.insert(key.to_string(), next);
        if next >= AUTO_FAVORITE_THRESHOLD && !self.favorites.contains(key) && !self.dismissed_suggestions.contains(key) {
            return self.suggested_favorites.insert(key.to_string());
        }
        false
    }

    /// Accepts an auto-favorite suggestion, moving `id` into [`Self::favorites`].
    pub fn accept_suggestion(&mut self, id: &str) -> bool {
        let key = id.trim();
        if key.is_empty() {
            return false;
        }
        self.suggested_favorites.remove(key);
        self.dismissed_suggestions.remove(key);
        self.favorites.insert(key.to_string())
    }

    /// Dismisses an auto-favorite suggestion so it won't re-prompt for `id`.
    pub fn dismiss_suggestion(&mut self, id: &str) {
        let key = id.trim();
        if !key.is_empty() {
            self.suggested_favorites.remove(key);
            self.dismissed_suggestions.insert(key.to_string());
        }
    }

    /// Inspects `item` against the active sequence and updates [`Self::aspect_mismatch_prompt`]
    /// if a significant aspect-ratio mismatch (such as 9:16 in 16:9) is detected.
    pub fn check_item_aspect_mismatch(&mut self, session: &Session, item: ItemId) -> Option<AspectMismatchPrompt> {
        let seq = session.active_sequence()?;
        let (cw, ch) = match &session.project.item(item)?.kind {
            ItemKind::Media(m) => m.info.video.as_ref().map(|v| (v.width, v.height))?,
            ItemKind::Sequence(q) => (q.settings.width, q.settings.height),
            ItemKind::AdjustmentLayer { width, height, .. } => (*width, *height),
            _ => return None,
        };
        let notice = detect_aspect_mismatch(cw, ch, seq.settings.width, seq.settings.height)?;
        let prompt = AspectMismatchPrompt {
            item: item.0,
            clip_width: notice.clip_width,
            clip_height: notice.clip_height,
            seq_width: notice.seq_width,
            seq_height: notice.seq_height,
            is_vertical_in_landscape: notice.is_vertical_in_landscape,
            is_landscape_in_vertical: notice.is_landscape_in_vertical,
        };
        self.aspect_mismatch_prompt = Some(prompt.clone());
        Some(prompt)
    }
}

/// Checkmark state for toggleable Movavi Quick Actions in the menu bar.
pub fn menu_checked(app: &FilmcraftApp, id: &str) -> Option<bool> {
    match id {
        "movavi.quick.fastTrackToggle" => Some(app.ui.movavi.fasttrack_proxy_enabled),
        "movavi.quick.superSpeedTrim" => Some(app.ui.movavi.superspeed_trim_enabled),
        "effects.favorites.toggleFilter" => Some(app.ui.movavi.favorites_only),
        "tablet.toggleTouchMode" => Some(app.ui.movavi.tablet_mode == crate::tablet_host::TabletModePref::TabletTouch),
        _ => None,
    }
}

/// Routes UI-level Movavi & Tablet commands (`movavi.quick.*`, `effects.favorites.*`, `tablet.*`).
pub fn route(app: &mut FilmcraftApp, id: &str, params: &Value) -> Option<Result<Value, String>> {
    match id {
        "effects.favorites.toggleFilter" => Some(Ok(toggle_favorites_filter(app, params))),
        "effects.favorites.toggle" => Some(toggle_favorite_cmd(app, params)),
        "movavi.aspectMismatch.inspect" => Some(inspect_aspect_mismatch_cmd(app, params)),
        "movavi.aspectMismatch.verticalFix" => Some(vertical_fix_cmd(app, params)),
        "movavi.aspectMismatch.changeTo9x16" => Some(change_sequence_9x16_cmd(app, params)),
        "movavi.quick.openStudio" => Some(Ok(open_studio_cmd(app, params))),
        "movavi.quick.clearPreviewCache" => Some(clear_preview_cache_cmd(app)),
        "movavi.quick.montageWizard" => Some(run_quick_montage(app, params)),
        "movavi.quick.removeSilence" => Some(run_quick_remove_silence(app, params)),
        "movavi.quick.detectBeats" => Some(run_quick_detect_beats(app, params)),
        "movavi.quick.superSpeedTrim" => Some(Ok(toggle_superspeed(app, params))),
        "movavi.quick.fastTrackToggle" => Some(run_quick_fasttrack(app, params)),
        "tablet.toggleTouchMode" => Some(Ok(toggle_tablet_mode_cmd(app, params))),
        _ => None,
    }
}

fn toggle_tablet_mode_cmd(app: &mut FilmcraftApp, params: &Value) -> Value {
    use crate::tablet_host::TabletModePref;
    let next = match params.get("mode").and_then(Value::as_str) {
        Some("auto") => TabletModePref::Auto,
        Some("desktop") => TabletModePref::Desktop,
        Some("tablet" | "touch") => TabletModePref::TabletTouch,
        _ => {
            if app.ui.movavi.tablet_mode == TabletModePref::TabletTouch {
                TabletModePref::Auto
            } else {
                TabletModePref::TabletTouch
            }
        }
    };
    app.ui.movavi.tablet_mode = next;
    app.tablet_gestures.set_mode_pref(next);
    json!({
        "tabletMode": next,
        "formFactor": app.tablet_gestures.form_factor(),
        "touchActive": app.tablet_gestures.is_touch_mode_active(),
    })
}

/// Ingests an in-memory file buffer delivered by iPadOS `UIDocumentPickerViewController` / AirDrop
/// or Samsung Galaxy Tab Android SAF (`content://`) without requiring host filesystem paths!
pub fn ingest_mobile_bytes(app: &mut FilmcraftApp, file_name: &str, bytes: &[u8]) -> Result<Value, String> {
    use crate::tablet_host::{MobileDroppedPayloadKind, classify_mobile_payload};
    let b64 = filmcraft_engine::project::encode_base64(bytes);
    match classify_mobile_payload(file_name, bytes) {
        MobileDroppedPayloadKind::MovaviEffectsPack => app.session.execute("movavi.importPack", json!({ "base64": b64 })).map_err(|e| e.to_string()),
        MobileDroppedPayloadKind::PortablePluginPackage => {
            let lower = file_name.to_ascii_lowercase();
            if lower.ends_with(".dctl") {
                let code = std::str::from_utf8(bytes).map_err(|e| format!("invalid UTF-8 DCTL: {e}"))?;
                app.session.execute("plugins.importDctl", json!({ "code": code, "name": file_name })).map_err(|e| e.to_string())
            } else {
                app.session.execute("plugins.importNativeBinary", json!({ "data": b64, "name": file_name, "embed": true })).map_err(|e| e.to_string())
            }
        }
        MobileDroppedPayloadKind::FilmCraftProject => {
            let text = std::str::from_utf8(bytes).map_err(|e| format!("expected UTF-8 project XML/JSON `{file_name}`: {e}"))?;
            if file_name.to_ascii_lowercase().ends_with(".fcproj") {
                let proj: filmcraft_engine::project::Project = serde_json::from_str(text).map_err(|e| e.to_string())?;
                app.session.project = std::sync::Arc::new(proj);
                app.session.fix_state();
                Ok(json!({ "opened": file_name, "kind": "fcproj" }))
            } else {
                app.session.execute("movavi.importProject", json!({ "data": text })).map_err(|e| e.to_string())
            }
        }
        other => Err(format!("mobile byte-stream kind `{other:?}` for `{file_name}` requires media pool staging")),
    }
}

fn toggle_favorites_filter(app: &mut FilmcraftApp, params: &Value) -> Value {
    let next = params.get("on").and_then(Value::as_bool).unwrap_or(!app.ui.movavi.favorites_only);
    app.ui.movavi.favorites_only = next;
    json!({ "favoritesOnly": next, "count": app.ui.movavi.favorites.len() })
}

fn toggle_favorite_cmd(app: &mut FilmcraftApp, params: &Value) -> Result<Value, String> {
    let id = params.get("effect").or_else(|| params.get("id")).and_then(Value::as_str).ok_or("need `effect` or `id`")?;
    let on = app.ui.movavi.toggle_favorite(id);
    Ok(json!({ "id": id, "favorite": on, "count": app.ui.movavi.favorites.len() }))
}

fn resolve_target_item(app: &FilmcraftApp, params: &Value) -> Option<ItemId> {
    params
        .get("item")
        .and_then(Value::as_u64)
        .or_else(|| app.ui.movavi.aspect_mismatch_prompt.as_ref().map(|p| p.item))
        .or_else(|| app.session.state.project_selection.first().map(|i| i.0))
        .or_else(|| app.session.state.source_item.map(|i| i.0))
        .map(ItemId)
}

fn inspect_aspect_mismatch_cmd(app: &mut FilmcraftApp, params: &Value) -> Result<Value, String> {
    let item = resolve_target_item(app, params).ok_or("select or pass `item` to check aspect mismatch")?;
    let prompt = app.ui.movavi.check_item_aspect_mismatch(&app.session, item);
    Ok(json!({ "prompt": prompt }))
}

/// Applies the 1-click Movavi Vertical Video Blurred-Backdrop Fix onto `item` in the active sequence:
/// - Ensures `item` is on V1 scaled up to fill the 16:9 frame, dimmed slightly, with `gaussian_blur`
/// - Ensures V2 exists and places a crisp centered foreground copy of `item` directly above V1.
pub fn apply_vertical_backdrop_to_sequence(app: &mut FilmcraftApp, item: ItemId) -> Result<Value, String> {
    let (seq_w, seq_h) = app.session.active_sequence().map(|q| (q.settings.width, q.settings.height)).ok_or("no active sequence")?;
    let (clip_w, clip_h) = app.session.project.source_size(item).unwrap_or((1080, 1920));
    if find_v1_clip_for_item(app, item).is_none() {
        app.session.execute("timeline.place", json!({ "item": item.0, "track": "V1", "time": 0, "matchSequence": false })).map_err(|e| e.to_string())?;
    }
    let (bg_clip, start_tick, src_in, dur) = find_v1_clip_for_item(app, item).ok_or("failed to locate vertical clip on V1")?;
    ensure_two_video_tracks(app)?;

    let fill_scale = ((f64::from(seq_w) / f64::from(clip_w.max(1))) * (f64::from(clip_h) / f64::from(seq_h.max(1))).max(1.0) * 106.0).clamp(135.0, 400.0);
    let _ = app.session.execute("effects.setParam", json!({ "clip": bg_clip, "effect": "motion", "param": "scale", "value": fill_scale }));
    let _ = app.session.execute("effects.setParam", json!({ "clip": bg_clip, "effect": "opacity", "param": "opacity", "value": 82.0 }));
    if app.session.execute("effects.apply", json!({ "clips": [bg_clip], "effect": "gaussian_blur" })).is_ok() {
        let _ = app.session.execute("effects.setParam", json!({ "clip": bg_clip, "effect": "gaussian_blur", "param": "blurriness", "value": 36.0 }));
    }

    let placed_fg = app
        .session
        .execute(
            "timeline.place",
            json!({
                "item": item.0,
                "track": "V2",
                "time": start_tick,
                "sourceIn": src_in,
                "duration": dur,
                "video": true,
                "audio": false,
                "matchSequence": false,
            }),
        )
        .map_err(|e| e.to_string())?;

    app.ui.movavi.last_vertical_fix_item = Some(item.0);
    app.ui.movavi.aspect_mismatch_prompt = None;
    let summary = tl!("Applied Blurred Backdrop (Vertical Fix)").to_string();
    app.ui.movavi.last_action_summary = summary.clone();
    app.ui.status = summary;
    Ok(json!({
        "applied": "verticalBackdropFix",
        "item": item.0,
        "backgroundClip": bg_clip,
        "foreground": placed_fg["clips"],
        "fillScale": fill_scale,
    }))
}

fn find_v1_clip_for_item(app: &FilmcraftApp, item: ItemId) -> Option<(u64, i64, i64, i64)> {
    let seq = app.session.active_sequence()?;
    let v1 = seq.video_tracks.first()?;
    let ti = v1.items.iter().rev().find(|ti| ti.item == item)?;
    Some((ti.id.0, ti.start.0, ti.source_in.0, ti.duration.0))
}

fn ensure_two_video_tracks(app: &mut FilmcraftApp) -> Result<(), String> {
    let v_count = app.session.active_sequence().map_or(0, |q| q.video_tracks.len());
    if v_count < 2 {
        app.session.execute("sequence.addTracks", json!({ "video": 2 - v_count, "audio": 0, "submix": 0 })).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn vertical_fix_cmd(app: &mut FilmcraftApp, params: &Value) -> Result<Value, String> {
    let item = resolve_target_item(app, params).ok_or("select or pass `item` for Vertical Fix")?;
    apply_vertical_backdrop_to_sequence(app, item)
}

fn change_sequence_9x16_cmd(app: &mut FilmcraftApp, params: &Value) -> Result<Value, String> {
    let (w, h) = resolve_target_item(app, params).and_then(|id| app.session.project.source_size(id)).filter(|(cw, ch)| ch > cw).unwrap_or((1080, 1920));
    app.session.execute("sequence.settings", json!({ "width": w, "height": h })).map_err(|e| e.to_string())?;
    app.ui.movavi.aspect_mismatch_prompt = None;
    let summary = tlf!("Changed sequence to {w}x{h} (9:16)", w = w, h = h);
    app.ui.movavi.last_action_summary = summary.clone();
    app.ui.status = summary;
    Ok(json!({ "width": w, "height": h, "aspect": "9:16" }))
}

fn run_quick_montage(app: &mut FilmcraftApp, params: &Value) -> Result<Value, String> {
    let theme = params.get("theme").and_then(Value::as_str).unwrap_or(&app.ui.movavi.montage_theme).to_string();
    let mut call_params = if params.is_object() { params.clone() } else { json!({}) };
    if let Some(obj) = call_params.as_object_mut() {
        obj.entry("theme".to_string()).or_insert_with(|| json!(theme));
    }
    let out = app.session.execute("montage.build", call_params).map_err(|e| e.to_string())?;
    app.ui.movavi.montage_theme = theme.clone();
    let clips = out["clips"].as_array().map_or(0, Vec::len);
    let summary = tlf!("Montage Wizard ({theme}): planned {clips} clip(s)", theme = theme, clips = clips);
    app.ui.movavi.last_action_summary = summary.clone();
    app.ui.status = summary;
    Ok(out)
}

fn run_quick_remove_silence(app: &mut FilmcraftApp, params: &Value) -> Result<Value, String> {
    let call_params = if params.is_object() { params.clone() } else { json!({}) };
    let out = app.session.execute("edit.removeSilence", call_params).map_err(|e| e.to_string())?;
    let removed = out["removedSilenceSec"].as_f64().unwrap_or(0.0);
    let summary = tlf!("Remove Silence: compacted {secs}s of dead air", secs = format!("{removed:.2}"));
    app.ui.movavi.last_action_summary = summary.clone();
    app.ui.status = summary;
    Ok(out)
}

fn run_quick_detect_beats(app: &mut FilmcraftApp, params: &Value) -> Result<Value, String> {
    let call_params = if params.is_object() { params.clone() } else { json!({}) };
    let out = app.session.execute("audio.detectBeats", call_params).map_err(|e| e.to_string())?;
    let bpm = out["bpm"].as_f64().unwrap_or(0.0);
    let beats = out["beatTimestampsSec"].as_array().map_or(0, Vec::len);
    let summary = tlf!("Detect Beats: {beats} beat(s) at {bpm} BPM", beats = beats, bpm = format!("{bpm:.1}"));
    app.ui.movavi.last_action_summary = summary.clone();
    app.ui.status = summary;
    Ok(out)
}

fn toggle_superspeed(app: &mut FilmcraftApp, params: &Value) -> Value {
    let next = params.get("on").and_then(Value::as_bool).unwrap_or(!app.ui.movavi.superspeed_trim_enabled);
    app.ui.movavi.superspeed_trim_enabled = next;
    let state_word = if next { "ON" } else { "OFF" };
    let summary = tlf!("SuperSpeed Lossless Trim: {state}", state = state_word);
    app.ui.movavi.last_action_summary = summary.clone();
    app.ui.status = summary;
    json!({ "superSpeedTrim": next })
}

fn run_quick_fasttrack(app: &mut FilmcraftApp, params: &Value) -> Result<Value, String> {
    let next = params.get("on").and_then(Value::as_bool).unwrap_or(!app.ui.movavi.fasttrack_proxy_enabled);
    let tier = params
        .get("tier")
        .and_then(Value::as_str)
        .and_then(ProxyTier::from_name)
        .unwrap_or_else(|| ProxyTier::from_name(&app.ui.movavi.fasttrack_tier).unwrap_or(ProxyTier::P540));
    let tier_label = match tier {
        ProxyTier::P360 => "360p",
        ProxyTier::P540 => "540p",
        ProxyTier::P720 => "720p",
    };
    let status = app.session.execute("movavi.fastTrackStatus", json!({ "enabled": next, "tier": tier_label })).map_err(|e| e.to_string())?;
    app.ui.movavi.fasttrack_proxy_enabled = next;
    app.ui.movavi.fasttrack_tier = tier_label.to_string();
    let state_word = if next { "ON" } else { "OFF" };
    let summary = tlf!("FastTrack HD Proxy ({tier}): {state}", tier = tier_label, state = state_word);
    app.ui.movavi.last_action_summary = summary.clone();
    app.ui.status = summary;
    Ok(status)
}

fn open_studio_cmd(app: &mut FilmcraftApp, params: &Value) -> Value {
    let open = params.get("open").and_then(Value::as_bool).unwrap_or(true);
    if let Some(tab) = params.get("tab").and_then(Value::as_u64) {
        app.ui.movavi.studio_tab = (tab.min(2)) as u8;
    }
    app.ui.movavi.studio_open = open;
    json!({ "studioOpen": open, "tab": app.ui.movavi.studio_tab })
}

fn clear_preview_cache_cmd(app: &mut FilmcraftApp) -> Result<Value, String> {
    let res = app.session.execute("movavi.clearPreviewCache", json!({})).map_err(|e| e.to_string())?;
    let deleted = res["deletedFiles"].as_u64().unwrap_or(0);
    let summary = tlf!("Cleared {n} FastTrack preview file(s)", n = deleted);
    app.ui.movavi.last_action_summary = summary.clone();
    app.ui.status = summary;
    Ok(res)
}

/// Interactive 3-tab **Movavi Suite Studio** modal window (`Montage Wizard`, `SuperSpeed & Smart Fit`,
/// `Screen Capture & Overlays`). Closed by default (`app.ui.movavi.studio_open == false`).
pub fn show_studio(app: &mut FilmcraftApp, ctx: &egui::Context) {
    if !app.ui.movavi.studio_open {
        return;
    }
    let mut open = app.ui.movavi.studio_open;
    let mut close_clicked = false;
    egui::Window::new(tl!("Movavi Suite Studio"))
        .id(egui::Id::unique("Movavi Suite Studio"))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .pivot(egui::Align2::CENTER_CENTER)
        .default_pos(crate::widgets::dialog_center(ctx))
        .show(ctx, |ui| {
            ui.set_min_width(460.0);
            ui.horizontal(|ui| {
                ui.selectable_value(&mut app.ui.movavi.studio_tab, 0, tl!("Montage Wizard"));
                ui.selectable_value(&mut app.ui.movavi.studio_tab, 1, tl!("SuperSpeed & Smart Fit"));
                ui.selectable_value(&mut app.ui.movavi.studio_tab, 2, tl!("Capture & Overlays"));
            });
            ui.separator();
            match app.ui.movavi.studio_tab {
                0 => show_montage_tab(app, ui),
                1 => show_converter_tab(app, ui),
                _ => show_capture_tab(app, ui),
            }
            if !app.ui.movavi.last_action_summary.is_empty() {
                ui.add_space(6.0);
                ui.weak(&app.ui.movavi.last_action_summary);
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button(tl!("Close")).clicked() {
                    close_clicked = true;
                }
            });
        });
    if crate::widgets::escape_closes(ctx) || close_clicked {
        open = false;
    }
    app.ui.movavi.studio_open = open;
}

fn show_montage_tab(app: &mut FilmcraftApp, ui: &mut egui::Ui) {
    let themes = montage_themes();
    let cur_label = themes.iter().find(|t| t.id.eq_ignore_ascii_case(&app.ui.movavi.montage_theme)).map_or("Travel", |t| t.label);
    egui::Grid::new("movavi-montage-grid").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
        ui.label(tl!("Theme:"));
        craft_ui::ComboBox::from_id_salt("movavi-studio-theme").selected_text(cur_label).width(240.0).show_ui(ui, |ui| {
            for th in &themes {
                let text = format!("{} ({})", th.label, th.color_preset);
                if ui.selectable_label(app.ui.movavi.montage_theme.eq_ignore_ascii_case(th.id), text).clicked() {
                    app.ui.movavi.montage_theme = th.id.to_string();
                }
            }
        });
        ui.end_row();
        ui.label(tl!("Intro Title:"));
        ui.text_edit_singleline(&mut app.ui.movavi.montage_intro_text);
        ui.end_row();
        ui.label(tl!("Outro Title:"));
        ui.text_edit_singleline(&mut app.ui.movavi.montage_outro_text);
        ui.end_row();
    });
    ui.add_space(4.0);
    ui.checkbox(&mut app.ui.movavi.montage_fit_to_music, tl!("Fit Pacing to Sequence Audio Beats"));
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let build_btn = egui::Button::new(egui::RichText::new(tl!("Build Montage on Timeline")).color(egui::Color32::WHITE)).fill(app.tokens.accent);
        if ui.add(build_btn).clicked() {
            let mut p = json!({
                "theme": app.ui.movavi.montage_theme,
                "fitToMusic": app.ui.movavi.montage_fit_to_music,
                "applyToTimeline": true,
            });
            if !app.ui.movavi.montage_intro_text.trim().is_empty() {
                p["introText"] = json!(app.ui.movavi.montage_intro_text.trim());
            }
            if !app.ui.movavi.montage_outro_text.trim().is_empty() {
                p["outroText"] = json!(app.ui.movavi.montage_outro_text.trim());
            }
            if let Err(e) = run_quick_montage(app, &p) {
                app.ui.status = e;
            }
        }
        if ui.button(tl!("Detect Beats")).clicked()
            && let Err(e) = run_quick_detect_beats(app, &json!({ "addMarkers": true }))
        {
            app.ui.status = e;
        }
        if ui.button(tl!("Remove Silence")).clicked()
            && let Err(e) = run_quick_remove_silence(app, &json!({ "applyToTimeline": true }))
        {
            app.ui.status = e;
        }
    });
}

fn show_converter_tab(app: &mut FilmcraftApp, ui: &mut egui::Ui) {
    let presets = converter_presets();
    let selected_name = presets.iter().find(|p| p.id == app.ui.movavi.converter_preset_id).map_or("MP4 H.264 — Full HD 1080p", |p| p.name);
    egui::Grid::new("movavi-converter-grid").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
        ui.label(tl!("Device / Social Preset:"));
        craft_ui::ComboBox::from_id_salt("movavi-studio-preset").selected_text(selected_name).width(270.0).show_ui(ui, |ui| {
            for pr in &presets {
                if ui.selectable_label(app.ui.movavi.converter_preset_id == pr.id, pr.name).clicked() {
                    app.ui.movavi.converter_preset_id = pr.id.to_string();
                }
            }
        });
        ui.end_row();
        ui.label(tl!("Smart Fit Target Size:"));
        let mut mb = app.ui.movavi.smart_fit_target_mb.clamp(1, 500);
        ui.add(egui::Slider::new(&mut mb, 1..=500).suffix(" MB"));
        app.ui.movavi.smart_fit_target_mb = mb;
        ui.end_row();
    });

    let (dur_sec, seq_w, seq_h, fps) = app
        .session
        .active_sequence()
        .map_or((60.0, 1920, 1080, 30.0), |q| (q.duration().seconds().max(5.0), q.settings.width, q.settings.height, q.settings.frame_rate.as_f64()));
    let fit = compute_smart_fit(&SmartFitInput {
        duration_sec: dur_sec,
        width: seq_w,
        height: seq_h,
        fps,
        audio_kbps: 160,
        target_size_mb: f64::from(app.ui.movavi.smart_fit_target_mb),
    });
    ui.add_space(4.0);
    ui.label(tlf!(
        "Smart Fit: {vkbps} kbps video + {akbps} kbps audio ({bpp} bpp)",
        vkbps = fit.video_kbps,
        akbps = fit.audio_kbps,
        bpp = format!("{:.3}", fit.bits_per_pixel),
    ));
    if let Some((dw, dh)) = fit.recommended_downscale {
        ui.weak(tlf!("Recommended resolution for target size: {w}x{h}", w = dw, h = dh));
    }
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let mut ss = app.ui.movavi.superspeed_trim_enabled;
        if ui.checkbox(&mut ss, tl!("SuperSpeed Lossless Trim")).changed() {
            let _ = toggle_superspeed(app, &json!({ "on": ss }));
        }
        if ui.button(tl!("FastTrack HD Proxy")).clicked()
            && let Err(e) = run_quick_fasttrack(app, &json!({}))
        {
            app.ui.status = e;
        }
        if ui.button(tl!("Clear FastTrack Preview Cache")).clicked()
            && let Err(e) = clear_preview_cache_cmd(app)
        {
            app.ui.status = e;
        }
    });
}

fn show_capture_tab(app: &mut FilmcraftApp, ui: &mut egui::Ui) {
    egui::Grid::new("movavi-capture-grid").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
        ui.label(tl!("Cursor Halo Radius:"));
        let mut rad = app.ui.movavi.capture_halo_radius_px.min(160);
        ui.add(egui::Slider::new(&mut rad, 0..=120).suffix(" px"));
        app.ui.movavi.capture_halo_radius_px = rad;
        ui.end_row();
        ui.label(tl!("Step Badge Number:"));
        let mut step_n = app.ui.movavi.capture_step_badge.min(99);
        ui.add(egui::Slider::new(&mut step_n, 0..=20));
        app.ui.movavi.capture_step_badge = step_n;
        ui.end_row();
        ui.label(tl!("Keystroke HUD:"));
        ui.text_edit_singleline(&mut app.ui.movavi.capture_keystroke);
        ui.end_row();
    });
    ui.add_space(4.0);
    ui.checkbox(&mut app.ui.movavi.capture_show_arrow, tl!("Show Shaped Arrow"));
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        if ui.button(tl!("Apply Capture Overlays")).clicked()
            && let Err(e) = apply_capture_overlays_to_selected_clip(app)
        {
            app.ui.status = e;
        }
        if ui.button(tl!("Highlight & Conceal")).clicked()
            && let Some(clip) = first_target_video_clip(app)
            && let Err(e) = app.session.execute("effects.apply", json!({ "clips": [clip], "effect": "highlight_conceal" }))
        {
            app.ui.status = e.to_string();
        }
        if ui.button(tl!("Vertical Video Backdrop")).clicked()
            && let Some(clip) = first_target_video_clip(app)
            && let Err(e) = app.session.execute("effects.apply", json!({ "clips": [clip], "effect": "vertical_backdrop" }))
        {
            app.ui.status = e.to_string();
        }
    });
}

fn first_target_video_clip(app: &FilmcraftApp) -> Option<u64> {
    let seq = app.session.active_sequence()?;
    app.session
        .state
        .selection
        .iter()
        .copied()
        .find(|cid| seq.find_item(*cid).is_some_and(|(tid, _)| seq.track(tid).is_some_and(|t| t.kind == filmcraft_engine::project::TrackKind::Video)))
        .map(|c| c.0)
        .or_else(|| seq.video_tracks.first()?.items.first().map(|it| it.id.0))
}

fn apply_capture_overlays_to_selected_clip(app: &mut FilmcraftApp) -> Result<(), String> {
    let clip = first_target_video_clip(app).ok_or("select or place a video clip in the timeline first")?;
    app.session.execute("effects.apply", json!({ "clips": [clip], "effect": "capture_overlays" })).map_err(|e| e.to_string())?;
    let _ = app.session.execute(
        "effects.setParam",
        json!({ "clip": clip, "effect": "capture_overlays", "param": "halo_radius", "value": f64::from(app.ui.movavi.capture_halo_radius_px) }),
    );
    let _ = app
        .session
        .execute("effects.setParam", json!({ "clip": clip, "effect": "capture_overlays", "param": "show_arrow", "value": app.ui.movavi.capture_show_arrow }));
    let _ = app.session.execute(
        "effects.setParam",
        json!({ "clip": clip, "effect": "capture_overlays", "param": "step_badge", "value": f64::from(app.ui.movavi.capture_step_badge) }),
    );
    if !app.ui.movavi.capture_keystroke.trim().is_empty() {
        let _ = app.session.execute(
            "effects.setParam",
            json!({ "clip": clip, "effect": "capture_overlays", "param": "keystroke", "value": app.ui.movavi.capture_keystroke.trim() }),
        );
    }
    let summary = tl!("Applied Screen Capture Overlays to clip").to_string();
    app.ui.movavi.last_action_summary = summary.clone();
    app.ui.status = summary;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn favorites_toggle_filter_and_auto_suggest_after_three_uses() {
        let mut ui = MovaviUi::default();
        assert!(!ui.is_favorite("gaussian_blur"));

        // Usage 1 & 2 do not trigger suggestion yet
        assert!(!ui.record_effect_usage("gaussian_blur"));
        assert!(!ui.record_effect_usage("gaussian_blur"));
        assert!(ui.suggested_favorites.is_empty());

        // 3rd usage triggers MigrateFavorites-style suggestion!
        assert!(ui.record_effect_usage("gaussian_blur"));
        assert!(ui.suggested_favorites.contains("gaussian_blur"));

        // Accepting moves into favorites and clears suggestion
        assert!(ui.accept_suggestion("gaussian_blur"));
        assert!(ui.is_favorite("gaussian_blur"));
        assert!(!ui.suggested_favorites.contains("gaussian_blur"));

        // Dismissing another suggestion prevents re-suggesting on 4th use
        assert!(!ui.record_effect_usage("lumetri"));
        assert!(!ui.record_effect_usage("lumetri"));
        assert!(ui.record_effect_usage("lumetri"));
        ui.dismiss_suggestion("lumetri");
        assert!(!ui.record_effect_usage("lumetri"));
        assert!(!ui.is_favorite("lumetri"));
    }

    #[test]
    fn vertical_aspect_mismatch_smart_prompt_and_vertical_fix_work() {
        let mut s = Session::default();
        s.execute("file.newSequence", json!({ "name": "Landscape", "width": 1920, "height": 1080, "fps": 30 })).unwrap();
        let portrait = s.execute("file.newColorMatte", json!({ "name": "Phone 9x16", "width": 1080, "height": 1920, "color": "#3366cc" })).unwrap()["item"]
            .as_u64()
            .unwrap();

        let mut app = FilmcraftApp::new(s);
        let inspect = route(&mut app, "movavi.aspectMismatch.inspect", &json!({ "item": portrait })).unwrap().unwrap();
        assert_eq!(inspect["prompt"]["isVerticalInLandscape"], json!(true));
        assert!(app.ui.movavi.aspect_mismatch_prompt.is_some());

        // 1-click Blurred Backdrop (Vertical Fix) keeps 1920x1080 and builds V1 blurred backdrop + V2 crisp foreground
        let fix = route(&mut app, "movavi.aspectMismatch.verticalFix", &json!({ "item": portrait })).unwrap().unwrap();
        assert_eq!(fix["applied"], json!("verticalBackdropFix"));
        let seq = app.session.active_sequence().unwrap();
        assert_eq!((seq.settings.width, seq.settings.height), (1920, 1080));
        assert!(seq.video_tracks.len() >= 2);
        assert_eq!(seq.video_tracks[0].items.len(), 1);
        assert_eq!(seq.video_tracks[1].items.len(), 1);
        assert!(seq.video_tracks[0].items[0].effects.iter().any(|e| e.effect == "gaussian_blur"));
        assert!(app.ui.movavi.aspect_mismatch_prompt.is_none());

        // 1-click Change Sequence to 9:16 switches sequence frame size to 1080x1920
        let chg = route(&mut app, "movavi.aspectMismatch.changeTo9x16", &json!({ "item": portrait })).unwrap().unwrap();
        assert_eq!(chg["aspect"], json!("9:16"));
        let seq = app.session.active_sequence().unwrap();
        assert_eq!((seq.settings.width, seq.settings.height), (1080, 1920));
    }

    #[test]
    fn quick_movavi_actions_execute_and_update_menu_checkmarks() {
        let mut s = Session::default();
        s.execute("file.openDemoProject", json!({})).unwrap();
        let mut app = FilmcraftApp::new(s);

        assert_eq!(menu_checked(&app, "movavi.quick.fastTrackToggle"), Some(false));
        let ft = route(&mut app, "movavi.quick.fastTrackToggle", &json!({ "tier": "720p" })).unwrap().unwrap();
        assert_eq!(ft["enabled"], json!(true));
        assert_eq!(menu_checked(&app, "movavi.quick.fastTrackToggle"), Some(true));
        assert_eq!(app.ui.movavi.fasttrack_tier, "720p");

        let ss = route(&mut app, "movavi.quick.superSpeedTrim", &json!({})).unwrap().unwrap();
        assert_eq!(ss["superSpeedTrim"], json!(true));
        assert_eq!(menu_checked(&app, "movavi.quick.superSpeedTrim"), Some(true));

        let mw = route(&mut app, "movavi.quick.montageWizard", &json!({ "theme": "cinematic", "clipDurations": [4.0, 5.0] })).unwrap().unwrap();
        assert_eq!(mw["theme"]["id"], json!("cinematic"));
        assert_eq!(mw["clips"].as_array().unwrap().len(), 2);

        let mut pcm = vec![0.0_f32; 8_000];
        for (i, s) in pcm.iter_mut().enumerate() {
            if !(2_000..6_000).contains(&i) {
                *s = 0.6;
            }
        }
        let beats = route(&mut app, "movavi.quick.detectBeats", &json!({ "samples": pcm, "sampleRate": 8_000 })).unwrap().unwrap();
        assert!(beats["beatTimestampsSec"].is_array());

        let silence = route(&mut app, "movavi.quick.removeSilence", &json!({ "samples": pcm, "sampleRate": 8_000, "minSilenceMs": 200, "paddingMs": 10 }))
            .unwrap()
            .unwrap();
        assert_eq!(silence["keepSegments"].as_array().unwrap().len(), 2);

        // Movavi Suite Studio dialog opens and renders all 3 tabs cleanly in headless egui
        let opened = route(&mut app, "movavi.quick.openStudio", &json!({ "open": true, "tab": 0 })).unwrap().unwrap();
        assert_eq!(opened["studioOpen"], json!(true));
        let ctx = egui::Context::default();
        for tab in 0..=2u8 {
            app.ui.movavi.studio_tab = tab;
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| show_studio(&mut app, ui.ctx()));
            out.textures_delta.clear();
        }
        apply_capture_overlays_to_selected_clip(&mut app).expect("apply capture_overlays onto V1 clip");
        assert!(app.session.active_sequence().unwrap().video_tracks[0].items[0].effects.iter().any(|e| e.effect == "capture_overlays"));

        // Tablet Touch Mode + 2-finger Undo / 3-finger Redo on iPad & Galaxy Tab
        let tmode = route(&mut app, "tablet.toggleTouchMode", &json!({ "mode": "tablet" })).unwrap().unwrap();
        assert_eq!(tmode["touchActive"], json!(true));
        let clip_id = app.session.active_sequence().unwrap().video_tracks[0].items[0].id.0;
        app.session.execute("effects.apply", json!({ "clips": [clip_id], "effect": "gaussian_blur" })).unwrap();
        let count_before = app.session.active_sequence().unwrap().video_tracks[0].items[0].effects.len();

        let mk_touch = |id: u64, phase: egui::TouchPhase, x: f32, y: f32| egui::Event::Touch {
            device_id: egui::TouchDeviceId(0),
            id: egui::TouchId(id),
            phase,
            pos: egui::pos2(x, y),
            force: Some(0.5),
        };
        // 2-finger quick tap -> Undo `gaussian_blur`!
        let _ = ctx.run_ui(
            egui::RawInput {
                time: Some(1.0),
                events: vec![mk_touch(1, egui::TouchPhase::Start, 100.0, 100.0), mk_touch(2, egui::TouchPhase::Start, 160.0, 100.0)],
                ..Default::default()
            },
            |ui| app.tick_tablet_gestures(ui.ctx()),
        );
        let _ = ctx.run_ui(
            egui::RawInput {
                time: Some(1.12),
                events: vec![mk_touch(1, egui::TouchPhase::End, 101.0, 101.0), mk_touch(2, egui::TouchPhase::End, 160.0, 101.0)],
                ..Default::default()
            },
            |ui| app.tick_tablet_gestures(ui.ctx()),
        );
        assert_eq!(app.session.active_sequence().unwrap().video_tracks[0].items[0].effects.len(), count_before - 1);

        // 3-finger quick tap -> Redo `gaussian_blur`!
        let _ = ctx.run_ui(
            egui::RawInput {
                time: Some(2.0),
                events: vec![
                    mk_touch(3, egui::TouchPhase::Start, 100.0, 100.0),
                    mk_touch(4, egui::TouchPhase::Start, 150.0, 100.0),
                    mk_touch(5, egui::TouchPhase::Start, 200.0, 100.0),
                ],
                ..Default::default()
            },
            |ui| app.tick_tablet_gestures(ui.ctx()),
        );
        let _ = ctx.run_ui(
            egui::RawInput {
                time: Some(2.14),
                events: vec![
                    mk_touch(3, egui::TouchPhase::End, 100.0, 101.0),
                    mk_touch(4, egui::TouchPhase::End, 150.0, 101.0),
                    mk_touch(5, egui::TouchPhase::End, 200.0, 101.0),
                ],
                ..Default::default()
            },
            |ui| app.tick_tablet_gestures(ui.ctx()),
        );
        assert_eq!(app.session.active_sequence().unwrap().video_tracks[0].items[0].effects.len(), count_before);
    }
}
