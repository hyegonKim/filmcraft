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
use filmcraft_engine::movavi_editor::{ProxyTier, detect_aspect_mismatch};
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
        _ => None,
    }
}

/// Routes UI-level Movavi commands (`movavi.quick.*`, `effects.favorites.*`, `movavi.aspectMismatch.*`).
pub fn route(app: &mut FilmcraftApp, id: &str, params: &Value) -> Option<Result<Value, String>> {
    match id {
        "effects.favorites.toggleFilter" => Some(Ok(toggle_favorites_filter(app, params))),
        "effects.favorites.toggle" => Some(toggle_favorite_cmd(app, params)),
        "movavi.aspectMismatch.inspect" => Some(inspect_aspect_mismatch_cmd(app, params)),
        "movavi.aspectMismatch.verticalFix" => Some(vertical_fix_cmd(app, params)),
        "movavi.aspectMismatch.changeTo9x16" => Some(change_sequence_9x16_cmd(app, params)),
        "movavi.quick.montageWizard" => Some(run_quick_montage(app, params)),
        "movavi.quick.removeSilence" => Some(run_quick_remove_silence(app, params)),
        "movavi.quick.detectBeats" => Some(run_quick_detect_beats(app, params)),
        "movavi.quick.superSpeedTrim" => Some(Ok(toggle_superspeed(app, params))),
        "movavi.quick.fastTrackToggle" => Some(run_quick_fasttrack(app, params)),
        _ => None,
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
    }
}
