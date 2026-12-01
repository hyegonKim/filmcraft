//! Movavi Video Editor 27.4 workflows & `.mepx` / `.mpack` engine commands:
//! - **Montage Wizard (`FilmMaker`)**: 10 themes (`Travel`, `Family`, `Action`, `Vlog`, `Cinematic`,
//!   `Minimal`, `Retro`, `Birthday`, `Corporate`, `MusicBeat`) + beat-aligned timeline builder
//! - **1-Click Timeline Assistants**: `audio.detectBeats`, `edit.removeSilence`, `clip.detectScenes`
//! - **Movavi Signature Visual Effects (`EffectsOgl` Parity)**:
//!   - Vertical Video Blurred-Backdrop Fix (`EffectFixVertVideo`)
//!   - Highlight & Conceal (`EffectCensored` / `EffectAim`: `Pixelate`, `Blur`, `Spotlight`, `Outline`)
//! - **FastTrack HD Proxy & Preview Cache Manager** + Aspect-Ratio Mismatch detector
//! - **`.mepx` / `.mpack` Engine Commands**: `movavi.inspectPack`, `movavi.importProject`, `movavi.exportProject`

use filmcraft_geom::Vec2;
use filmcraft_interchange::movavi::MovaviStoreCategory;
use filmcraft_interchange::{ExportOptions, ImportOptions, movavi};
use filmcraft_project::graphic::{ensure_layer_uids, new_text_layer};
use filmcraft_project::graphic_design::SourceGraphic;
use filmcraft_project::gtemplate::base64_decode;
use filmcraft_project::{
    ClipId, ItemId, ItemKind, Label, Marker, MarkerId, MarkerKind, Track, TrackId, TrackItem, TrackKind, Transition, TransitionAlign, TransitionId,
};
use filmcraft_time::{FrameRate, Tick, TimeRange};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::commands::{CommandSpec, NamedKeys, always, bad, bool_p, f64_p, has_seq, str_p, u64_p};
use crate::{EngineError, Result, Session};

type Run = fn(&mut Session, &Value) -> Result<Value>;
type Enabled = fn(&Session) -> std::result::Result<(), String>;

fn spec(id: &'static str, label: &'static str, menu: &'static [&'static str], params: &'static str, enabled: Enabled, run: Run) -> CommandSpec {
    CommandSpec { id, label, menu, shortcut: None, params, enabled, run, journal: true, named: NamedKeys::NONE }
}

fn query(id: &'static str, label: &'static str, params: &'static str, run: Run) -> CommandSpec {
    CommandSpec { id, label, menu: &[], shortcut: None, params, enabled: always, run, journal: false, named: NamedKeys::NONE }
}

pub(crate) fn commands() -> Vec<CommandSpec> {
    vec![
        query("movavi.inspectPack", "Inspect Movavi Effect Pack", r#"{"json":str?,"path":str?,"base64":str?}"#, cmd_inspect_pack),
        spec("movavi.importPack", "Import Movavi Effect Pack (.mpack)…", &["File"], r#"{"path":str?,"base64":str?}"#, always, cmd_import_pack),
        spec("movavi.importProject", "Import Movavi Project (.mepx)…", &["File"], r#"{"path":str?,"data":str?}"#, always, cmd_import_project),
        spec("movavi.exportProject", "Export Movavi Project (.mepx)…", &["File", "Export"], r#"{"path":str?}"#, has_seq, cmd_export_project),
        query("montage.themes", "List Montage Wizard Themes", "{}", cmd_montage_themes),
        spec(
            "montage.build",
            "Montage Wizard…",
            &["Sequence"],
            r#"{"theme":str?,"clipDurations":[n]?,"beats":[n]?,"musicDuration":n?,"fitToMusic":bool?,"introText":str?,"outroText":str?,"applyToTimeline":bool?}"#,
            always,
            cmd_montage_build,
        ),
        spec(
            "audio.detectBeats",
            "Detect Audio Beats",
            &[],
            r#"{"samples":[n]?,"sampleRate":n?,"minBpm":n?,"maxBpm":n?,"addMarkers":bool?}"#,
            always,
            cmd_detect_beats,
        ),
        spec(
            "edit.removeSilence",
            "Remove Silence…",
            &["Sequence"],
            r#"{"samples":[n]?,"sampleRate":n?,"thresholdDb":n?,"minSilenceMs":n?,"paddingMs":n?,"applyToTimeline":bool?}"#,
            always,
            cmd_remove_silence,
        ),
        spec(
            "clip.detectScenes",
            "Detect Histogram Scene Cuts",
            &[],
            r#"{"threshold":n?,"minSceneFrames":n?,"addMarkers":bool?,"splitClips":bool?}"#,
            always,
            cmd_detect_scenes,
        ),
        query("movavi.fastTrackStatus", "FastTrack HD Proxy Status", r#"{"tier":str?,"enabled":bool?}"#, cmd_fasttrack_status),
        spec("movavi.clearPreviewCache", "Clear FastTrack Preview Cache", &[], "{}", always, cmd_clear_preview_cache),
        query(
            "movavi.checkAspectMismatch",
            "Check Clip Aspect Ratio Mismatch",
            r#"{"clipWidth":n,"clipHeight":n,"seqWidth":n?,"seqHeight":n?}"#,
            cmd_aspect_mismatch,
        ),
    ]
}

// ---------------------------------------------------------------------------------------------
// 1. Montage Wizard (`FilmMaker`) — 10 Themes & Beat-Aligned Timeline Planner
// ---------------------------------------------------------------------------------------------

/// Built-in Montage Wizard (`FilmMaker`) themes matching Movavi Video Editor 27.4.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MontageTheme {
    Travel,
    Family,
    Action,
    Vlog,
    Cinematic,
    Minimal,
    Retro,
    Birthday,
    Corporate,
    MusicBeat,
}

impl MontageTheme {
    pub const ALL: [Self; 10] =
        [Self::Travel, Self::Family, Self::Action, Self::Vlog, Self::Cinematic, Self::Minimal, Self::Retro, Self::Birthday, Self::Corporate, Self::MusicBeat];

    pub fn from_name(raw: &str) -> Option<Self> {
        let lower = raw.trim().to_ascii_lowercase().replace(['_', '-', ' '], "");
        match lower.as_str() {
            "travel" => Some(Self::Travel),
            "family" => Some(Self::Family),
            "action" | "sport" => Some(Self::Action),
            "vlog" | "creator" => Some(Self::Vlog),
            "cinematic" | "cinema" => Some(Self::Cinematic),
            "minimal" | "clean" => Some(Self::Minimal),
            "retro" | "vintage" => Some(Self::Retro),
            "birthday" | "party" => Some(Self::Birthday),
            "corporate" | "business" => Some(Self::Corporate),
            "musicbeat" | "beat" | "music" => Some(Self::MusicBeat),
            _ => None,
        }
    }

    pub fn spec(self) -> MontageThemeSpec {
        match self {
            Self::Travel => MontageThemeSpec {
                theme: self,
                id: "travel",
                label: "Travel",
                transition_effect: "cross_dissolve",
                transition_duration_sec: 0.6,
                color_preset: "Teal & Orange",
                intro_template: "Wanderlust Title",
                outro_template: "Journey End Card",
                pacing_multiplier: 1.0,
            },
            Self::Family => MontageThemeSpec {
                theme: self,
                id: "family",
                label: "Family",
                transition_effect: "cross_dissolve",
                transition_duration_sec: 0.8,
                color_preset: "Warm Memories",
                intro_template: "Warm Script Title",
                outro_template: "Family Closing Card",
                pacing_multiplier: 1.25,
            },
            Self::Action => MontageThemeSpec {
                theme: self,
                id: "action",
                label: "Action",
                transition_effect: "wipe",
                transition_duration_sec: 0.25,
                color_preset: "High Contrast Punch",
                intro_template: "Kinetic Slam Title",
                outro_template: "Impact Outro",
                pacing_multiplier: 0.65,
            },
            Self::Vlog => MontageThemeSpec {
                theme: self,
                id: "vlog",
                label: "Vlog",
                transition_effect: "cross_dissolve",
                transition_duration_sec: 0.35,
                color_preset: "Clean Creator",
                intro_template: "Creator Lower Third",
                outro_template: "Subscribe End Screen",
                pacing_multiplier: 0.85,
            },
            Self::Cinematic => MontageThemeSpec {
                theme: self,
                id: "cinematic",
                label: "Cinematic",
                transition_effect: "dip_to_black",
                transition_duration_sec: 0.9,
                color_preset: "Anamorphic Cinema",
                intro_template: "Cinema Letterbox Title",
                outro_template: "Credits Fade Outro",
                pacing_multiplier: 1.4,
            },
            Self::Minimal => MontageThemeSpec {
                theme: self,
                id: "minimal",
                label: "Minimal",
                transition_effect: "cross_dissolve",
                transition_duration_sec: 0.5,
                color_preset: "Neutral Matte",
                intro_template: "Swiss Minimal Title",
                outro_template: "Minimal End Title",
                pacing_multiplier: 1.1,
            },
            Self::Retro => MontageThemeSpec {
                theme: self,
                id: "retro",
                label: "Retro",
                transition_effect: "dip_to_black",
                transition_duration_sec: 0.7,
                color_preset: "Vintage 16mm",
                intro_template: "Retro VHS Title",
                outro_template: "Tape Stop Outro",
                pacing_multiplier: 1.15,
            },
            Self::Birthday => MontageThemeSpec {
                theme: self,
                id: "birthday",
                label: "Birthday",
                transition_effect: "wipe",
                transition_duration_sec: 0.5,
                color_preset: "Vibrant Pop",
                intro_template: "Celebration Banner",
                outro_template: "Party Wishes Card",
                pacing_multiplier: 0.9,
            },
            Self::Corporate => MontageThemeSpec {
                theme: self,
                id: "corporate",
                label: "Corporate",
                transition_effect: "cross_dissolve",
                transition_duration_sec: 0.5,
                color_preset: "Broadcast Clean",
                intro_template: "Executive Title",
                outro_template: "Brand Logo Card",
                pacing_multiplier: 1.05,
            },
            Self::MusicBeat => MontageThemeSpec {
                theme: self,
                id: "musicBeat",
                label: "MusicBeat",
                transition_effect: "cross_dissolve",
                transition_duration_sec: 0.2,
                color_preset: "Club Neon",
                intro_template: "Beat Drop Title",
                outro_template: "Pulse Outro",
                pacing_multiplier: 0.55,
            },
        }
    }
}

/// Metadata & styling parameters for one Montage Wizard theme.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MontageThemeSpec {
    pub theme: MontageTheme,
    pub id: &'static str,
    pub label: &'static str,
    pub transition_effect: &'static str,
    pub transition_duration_sec: f64,
    pub color_preset: &'static str,
    pub intro_template: &'static str,
    pub outro_template: &'static str,
    pub pacing_multiplier: f64,
}

/// Input configuration for [`build_montage_plan`].
#[derive(Clone, Debug)]
pub struct MontageInput {
    pub theme: MontageTheme,
    pub clip_durations_sec: Vec<f64>,
    pub beat_timestamps_sec: Vec<f64>,
    pub music_duration_sec: Option<f64>,
    pub fit_to_music: bool,
    pub intro_text: Option<String>,
    pub outro_text: Option<String>,
}

/// Planned clip placement inside a generated Montage Wizard timeline.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MontageClipSlot {
    pub clip_index: usize,
    pub source_in_sec: f64,
    pub duration_sec: f64,
    pub timeline_start_sec: f64,
    pub timeline_end_sec: f64,
    pub beat_aligned: bool,
    pub transition_in: Option<String>,
}

/// Complete multi-track timeline blueprint produced by [`build_montage_plan`].
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MontagePlan {
    pub theme: MontageThemeSpec,
    pub intro_title: Option<(String, f64)>,
    pub clips: Vec<MontageClipSlot>,
    pub outro_title: Option<(String, f64, f64)>,
    pub music_trim_duration_sec: Option<f64>,
    pub music_fade_in_sec: f64,
    pub music_fade_out_sec: f64,
    pub total_duration_sec: f64,
}

/// Returns all 10 built-in Montage Wizard (`FilmMaker`) themes.
pub fn montage_themes() -> Vec<MontageThemeSpec> {
    MontageTheme::ALL.into_iter().map(MontageTheme::spec).collect()
}

/// Builds a beat-aligned, paced multi-clip timeline plan for Movavi's Montage Wizard (`FilmMaker`).
pub fn build_montage_plan(input: &MontageInput) -> MontagePlan {
    let spec = input.theme.spec();
    let base_seg = (3.2 * spec.pacing_multiplier).clamp(0.8, 8.0);
    let intro_dur = input.intro_text.as_ref().filter(|s| !s.trim().is_empty()).map(|_| (2.0 * spec.pacing_multiplier).clamp(1.2, 4.0));
    let outro_dur = input.outro_text.as_ref().filter(|s| !s.trim().is_empty()).map(|_| (2.2 * spec.pacing_multiplier).clamp(1.2, 4.5));

    let n = input.clip_durations_sec.len();
    let title_overhead = intro_dur.unwrap_or(0.0) + outro_dur.unwrap_or(0.0);
    let target_body = match (input.fit_to_music, input.music_duration_sec) {
        (true, Some(md)) if md > title_overhead + 0.5 && n > 0 => Some((md - title_overhead).max(0.5)),
        _ => None,
    };

    let mut sorted_beats: Vec<f64> = input.beat_timestamps_sec.iter().copied().filter(|b| b.is_finite() && *b >= 0.0).collect();
    sorted_beats.sort_by(|a, b| a.total_cmp(b));
    sorted_beats.dedup_by(|a, b| (*a - *b).abs() < 0.02);

    let mut cursor = intro_dur.unwrap_or(0.0);
    let mut clips = Vec::with_capacity(n);

    for (idx, &raw_src_dur) in input.clip_durations_sec.iter().enumerate() {
        let avail = if raw_src_dur.is_finite() { raw_src_dur.max(0.2) } else { base_seg };
        let desired = match target_body {
            Some(body) => (body / (n as f64)).clamp(0.4, avail),
            None => base_seg.min(avail),
        };
        let (seg_dur, aligned) = snap_duration_to_beats(cursor, desired, avail, &sorted_beats);
        let src_in = ((avail - seg_dur) * 0.5).max(0.0);
        let end = cursor + seg_dur;
        clips.push(MontageClipSlot {
            clip_index: idx,
            source_in_sec: round_ms(src_in),
            duration_sec: round_ms(seg_dur),
            timeline_start_sec: round_ms(cursor),
            timeline_end_sec: round_ms(end),
            beat_aligned: aligned,
            transition_in: (idx > 0).then(|| spec.transition_effect.to_string()),
        });
        cursor = end;
    }

    let outro_card = input.outro_text.as_ref().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).zip(outro_dur).map(|(txt, d)| {
        let start = round_ms(cursor);
        cursor += d;
        (txt, start, round_ms(d))
    });

    let total = round_ms(cursor);
    let music_trim = input.music_duration_sec.filter(|d| d.is_finite() && *d > 0.0).map(|d| round_ms(d.min(total.max(0.5))));
    MontagePlan {
        theme: spec,
        intro_title: input.intro_text.as_ref().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).zip(intro_dur.map(round_ms)),
        clips,
        outro_title: outro_card,
        music_trim_duration_sec: music_trim,
        music_fade_in_sec: if music_trim.is_some() { 0.8 } else { 0.0 },
        music_fade_out_sec: if music_trim.is_some() { 1.5 } else { 0.0 },
        total_duration_sec: total,
    }
}

fn snap_duration_to_beats(cursor: f64, desired: f64, avail: f64, beats: &[f64]) -> (f64, bool) {
    if beats.is_empty() {
        return (desired, false);
    }
    let ideal_end = cursor + desired;
    let min_end = cursor + 0.35_f64.min(avail);
    let max_end = cursor + avail;
    let best = beats
        .iter()
        .copied()
        .filter(|&b| b >= min_end && b <= max_end && (b - ideal_end).abs() <= desired * 0.45)
        .min_by(|a, b| (*a - ideal_end).abs().total_cmp(&(*b - ideal_end).abs()));
    match best {
        Some(b) => ((b - cursor).max(0.2), true),
        None => (desired, false),
    }
}

fn round_ms(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

// ---------------------------------------------------------------------------------------------
// 2. 1-Click Timeline Assistants: Beat Detection, Silence Removal, Histogram Scene Cuts
// ---------------------------------------------------------------------------------------------

/// Result of [`detect_audio_beats`] (`audio.detectBeats`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BeatDetectionResult {
    pub bpm: f64,
    pub confidence: f64,
    pub beat_timestamps_sec: Vec<f64>,
}

/// Energy-envelope onset & beat detector on mono/interleaved PCM `samples` at `sample_rate`.
pub fn detect_audio_beats(samples: &[f32], sample_rate: u32, min_bpm: f64, max_bpm: f64) -> BeatDetectionResult {
    let sr = sample_rate.clamp(8_000, 384_000) as usize;
    let hop = (sr / 50).max(64); // 20 ms hop
    if samples.len() < hop * 4 {
        return BeatDetectionResult { bpm: 0.0, confidence: 0.0, beat_timestamps_sec: Vec::new() };
    }

    let num_hops = samples.len() / hop;
    let mut energies = Vec::with_capacity(num_hops);
    for h in 0..num_hops {
        let slice = &samples[h * hop..(h + 1) * hop];
        let mut sum = 0.0_f64;
        for &s in slice {
            let v = if s.is_finite() { f64::from(s) } else { 0.0 };
            sum += v * v;
        }
        energies.push((sum / (hop as f64)).sqrt());
    }

    // Half-wave rectified first-order energy flux
    let mut onset = vec![0.0_f64; num_hops];
    for i in 1..num_hops {
        onset[i] = (energies[i] - energies[i - 1]).max(0.0);
    }

    let hi_bpm = max_bpm.clamp(60.0, 240.0);
    let lo_bpm = min_bpm.clamp(40.0, hi_bpm - 1.0);
    let min_gap_hops = ((60.0 / hi_bpm) * (sr as f64) / (hop as f64)).floor().max(2.0) as usize;

    let mut beat_hops: Vec<usize> = Vec::new();
    let win = 12usize;
    for i in 1..num_hops.saturating_sub(1) {
        let start = i.saturating_sub(win);
        let end = (i + win + 1).min(num_hops);
        let local_mean: f64 = onset[start..end].iter().sum::<f64>() / ((end - start) as f64);
        let threshold = (local_mean * 1.45).max(1e-4);
        if onset[i] > threshold && onset[i] >= onset[i - 1] && onset[i] >= onset[i + 1] && beat_hops.last().is_none_or(|&prev| i >= prev + min_gap_hops) {
            beat_hops.push(i);
        }
    }

    let hop_sec = (hop as f64) / (sr as f64);
    let timestamps: Vec<f64> = beat_hops.iter().map(|&h| round_ms((h as f64) * hop_sec)).collect();
    let (bpm, confidence) = estimate_bpm_from_beats(&timestamps, lo_bpm, hi_bpm);
    BeatDetectionResult { bpm, confidence, beat_timestamps_sec: timestamps }
}

fn estimate_bpm_from_beats(timestamps: &[f64], lo_bpm: f64, hi_bpm: f64) -> (f64, f64) {
    if timestamps.len() < 2 {
        return (0.0, 0.0);
    }
    let mut intervals = Vec::new();
    for pair in timestamps.windows(2) {
        let dt = pair[1] - pair[0];
        if dt > 0.15 && dt < 2.5 {
            let mut cand = 60.0 / dt;
            while cand < lo_bpm && cand * 2.0 <= hi_bpm {
                cand *= 2.0;
            }
            while cand > hi_bpm && cand * 0.5 >= lo_bpm {
                cand *= 0.5;
            }
            if (lo_bpm..=hi_bpm).contains(&cand) {
                intervals.push(cand);
            }
        }
    }
    if intervals.is_empty() {
        return (0.0, 0.0);
    }
    intervals.sort_by(|a, b| a.total_cmp(b));
    let median = intervals[intervals.len() / 2];
    let near = intervals.iter().filter(|&&x| (x - median).abs() <= 4.0).count();
    let conf = ((near as f64) / (intervals.len() as f64)).clamp(0.0, 1.0);
    ((median * 10.0).round() / 10.0, (conf * 100.0).round() / 100.0)
}

/// Configuration for [`detect_non_silent_segments`] (`edit.removeSilence`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SilenceRemovalConfig {
    pub threshold_db: f64,
    pub min_silence_ms: u32,
    pub padding_ms: u32,
}

impl Default for SilenceRemovalConfig {
    fn default() -> Self {
        Self { threshold_db: -38.0, min_silence_ms: 350, padding_ms: 60 }
    }
}

/// One non-silent audio/video range retained after ripple silence removal.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeepSegment {
    pub source_in_sec: f64,
    pub source_out_sec: f64,
    pub duration_sec: f64,
    pub timeline_start_sec: f64,
}

/// Result of [`detect_non_silent_segments`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SilenceRemovalPlan {
    pub original_duration_sec: f64,
    pub compacted_duration_sec: f64,
    pub removed_silence_sec: f64,
    pub keep_segments: Vec<KeepSegment>,
}

/// Scans mono PCM `samples` at `sample_rate`, removing silent spans longer than `min_silence_ms`
/// and returning ripple-compacted keep segments.
pub fn detect_non_silent_segments(samples: &[f32], sample_rate: u32, cfg: SilenceRemovalConfig) -> SilenceRemovalPlan {
    let sr = sample_rate.clamp(8_000, 384_000) as usize;
    let total_sec = (samples.len() as f64) / (sr as f64);
    let win = (sr / 100).max(16); // 10 ms analysis window
    if samples.len() < win {
        return SilenceRemovalPlan {
            original_duration_sec: round_ms(total_sec),
            compacted_duration_sec: round_ms(total_sec),
            removed_silence_sec: 0.0,
            keep_segments: if total_sec > 0.0 {
                vec![KeepSegment { source_in_sec: 0.0, source_out_sec: round_ms(total_sec), duration_sec: round_ms(total_sec), timeline_start_sec: 0.0 }]
            } else {
                Vec::new()
            },
        };
    }

    let lin_thresh = 10.0_f64.powf(cfg.threshold_db.clamp(-96.0, 0.0) / 20.0);
    let num_wins = samples.len().div_ceil(win);
    let mut silent = vec![false; num_wins];
    for w in 0..num_wins {
        let start = w * win;
        let end = ((w + 1) * win).min(samples.len());
        let mut sq = 0.0_f64;
        for &s in &samples[start..end] {
            let v = if s.is_finite() { f64::from(s) } else { 0.0 };
            sq += v * v;
        }
        let rms = (sq / ((end - start).max(1) as f64)).sqrt();
        silent[w] = rms < lin_thresh;
    }

    let win_ms = 1000.0 * (win as f64) / (sr as f64);
    let min_silent_wins = ((f64::from(cfg.min_silence_ms) / win_ms).ceil() as usize).max(1);
    mark_short_silences_active(&mut silent, min_silent_wins);

    let pad_sec = f64::from(cfg.padding_ms) / 1000.0;
    let win_sec = (win as f64) / (sr as f64);
    let raw_ranges = collect_active_ranges(&silent, win_sec, pad_sec, total_sec);

    let mut keep_segments = Vec::with_capacity(raw_ranges.len());
    let mut tl_cursor = 0.0_f64;
    for (s_in, s_out) in raw_ranges {
        let dur = (s_out - s_in).max(0.0);
        if dur < 0.01 {
            continue;
        }
        keep_segments.push(KeepSegment {
            source_in_sec: round_ms(s_in),
            source_out_sec: round_ms(s_out),
            duration_sec: round_ms(dur),
            timeline_start_sec: round_ms(tl_cursor),
        });
        tl_cursor += dur;
    }

    SilenceRemovalPlan {
        original_duration_sec: round_ms(total_sec),
        compacted_duration_sec: round_ms(tl_cursor),
        removed_silence_sec: round_ms((total_sec - tl_cursor).max(0.0)),
        keep_segments,
    }
}

fn mark_short_silences_active(silent: &mut [bool], min_silent_wins: usize) {
    let mut i = 0usize;
    while i < silent.len() {
        if !silent[i] {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < silent.len() && silent[j] {
            j += 1;
        }
        if j - i < min_silent_wins {
            for flag in &mut silent[i..j] {
                *flag = false;
            }
        }
        i = j;
    }
}

fn collect_active_ranges(silent: &[bool], win_sec: f64, pad_sec: f64, total_sec: f64) -> Vec<(f64, f64)> {
    let mut merged: Vec<(f64, f64)> = Vec::new();
    let mut i = 0usize;
    while i < silent.len() {
        if silent[i] {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < silent.len() && !silent[j] {
            j += 1;
        }
        let s0 = ((i as f64) * win_sec - pad_sec).max(0.0);
        let s1 = ((j as f64) * win_sec + pad_sec).min(total_sec);
        if let Some(last) = merged.last_mut()
            && s0 <= last.1 + 1e-4
        {
            last.1 = last.1.max(s1);
        } else {
            merged.push((s0, s1));
        }
        i = j;
    }
    merged
}

/// Detected scene cut boundary (`clip.detectScenes`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SceneBoundary {
    pub frame_index: usize,
    pub timestamp_sec: f64,
    pub score: f64,
}

/// Frame-to-frame normalized RGB + luma 16-bin histogram difference scene cut detector.
pub fn detect_histogram_scene_cuts(frames_rgba: &[(&[u8], u32, u32)], fps: f64, threshold: f64, min_scene_frames: usize) -> Vec<SceneBoundary> {
    if frames_rgba.len() < 2 {
        return Vec::new();
    }
    let safe_fps = if fps.is_finite() && fps > 0.0 { fps } else { 30.0 };
    let thresh = threshold.clamp(0.05, 1.0);
    let min_gap = min_scene_frames.max(1);

    let mut prev_hist = frame_rgb_luma_hist(frames_rgba[0].0, frames_rgba[0].1, frames_rgba[0].2);
    let mut last_cut = 0usize;
    let mut cuts = Vec::new();

    for (idx, &(rgba, w, h)) in frames_rgba.iter().enumerate().skip(1) {
        let cur_hist = frame_rgb_luma_hist(rgba, w, h);
        let mut l1 = 0.0_f64;
        for b in 0..64 {
            l1 += (cur_hist[b] - prev_hist[b]).abs();
        }
        let score = (l1 / 8.0).clamp(0.0, 1.0); // 4 channels * max L1 2.0 = 8.0
        if score >= thresh && idx >= last_cut + min_gap {
            cuts.push(SceneBoundary { frame_index: idx, timestamp_sec: round_ms((idx as f64) / safe_fps), score: (score * 1000.0).round() / 1000.0 });
            last_cut = idx;
        }
        prev_hist = cur_hist;
    }
    cuts
}

fn frame_rgb_luma_hist(rgba: &[u8], width: u32, height: u32) -> [f64; 64] {
    let mut hist = [0.0_f64; 64];
    let px_total = (width as usize).saturating_mul(height as usize);
    let chunks = rgba.as_chunks::<4>().0;
    let count = chunks.len().min(px_total);
    if count == 0 {
        return hist;
    }
    for px in chunks.iter().take(count) {
        let r = (px[0] >> 4) as usize;
        let g = (px[1] >> 4) as usize;
        let b = (px[2] >> 4) as usize;
        let y = (((u32::from(px[0]) * 77 + u32::from(px[1]) * 150 + u32::from(px[2]) * 29) >> 8) >> 4) as usize;
        hist[r] += 1.0;
        hist[16 + g] += 1.0;
        hist[32 + b] += 1.0;
        hist[48 + y.min(15)] += 1.0;
    }
    let inv = 1.0 / (count as f64);
    for v in &mut hist {
        *v *= inv;
    }
    hist
}

// ---------------------------------------------------------------------------------------------
// 3. Movavi Signature Visual Effects (`EffectsOgl` Parity)
// ---------------------------------------------------------------------------------------------

/// Configuration for [`render_vertical_backdrop_rgba`] (`EffectFixVertVideo`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerticalBackdropConfig {
    pub out_width: u32,
    pub out_height: u32,
    pub blur_radius: u32,
    pub darken: f32,
    pub edge_vignette: f32,
}

impl Default for VerticalBackdropConfig {
    fn default() -> Self {
        Self { out_width: 1920, out_height: 1080, blur_radius: 18, darken: 0.25, edge_vignette: 0.22 }
    }
}

/// Pure-Rust `EffectFixVertVideo` processor: converts a 9:16 portrait (or aspect-mismatched) RGBA8
/// frame into `(out_width, out_height)` with a cover-scaled, separable-blurred, darkened backdrop
/// and a crisp centered foreground with soft edge shadow.
pub fn render_vertical_backdrop_rgba(src_rgba: &[u8], src_w: u32, src_h: u32, cfg: &VerticalBackdropConfig) -> Vec<u8> {
    let ow = cfg.out_width.max(1) as usize;
    let oh = cfg.out_height.max(1) as usize;
    let sw = src_w.max(1) as usize;
    let sh = src_h.max(1) as usize;
    if src_rgba.len() < sw.saturating_mul(sh).saturating_mul(4) {
        return vec![0u8; ow * oh * 4];
    }

    // 1. Cover-scale source into backdrop
    let mut bg = sample_scaled_cover(src_rgba, sw, sh, ow, oh);

    // 2. Separable 2-pass box blur approximating Gaussian backdrop
    let radius = (cfg.blur_radius as usize).clamp(1, 64);
    box_blur_rgba(&mut bg, ow, oh, radius);
    box_blur_rgba(&mut bg, ow, oh, (radius / 2).max(1));

    // 3. Darken & apply soft radial vignette to backdrop
    let keep = (1.0 - cfg.darken.clamp(0.0, 0.85)).clamp(0.1, 1.0);
    let vig = cfg.edge_vignette.clamp(0.0, 0.8);
    for y in 0..oh {
        let ny = ((y as f32 + 0.5) / (oh as f32)) * 2.0 - 1.0;
        for x in 0..ow {
            let nx = ((x as f32 + 0.5) / (ow as f32)) * 2.0 - 1.0;
            let dist2 = (nx * nx + ny * ny) * 0.5;
            let mul = (keep * (1.0 - vig * dist2)).clamp(0.0, 1.0);
            let idx = (y * ow + x) * 4;
            bg[idx] = ((f32::from(bg[idx]) * mul).round()) as u8;
            bg[idx + 1] = ((f32::from(bg[idx + 1]) * mul).round()) as u8;
            bg[idx + 2] = ((f32::from(bg[idx + 2]) * mul).round()) as u8;
            bg[idx + 3] = 255;
        }
    }

    // 4. Composite crisp fit-scaled foreground with subtle edge shadow
    composite_foreground_fit(&mut bg, ow, oh, src_rgba, sw, sh);
    bg
}

fn sample_scaled_cover(src: &[u8], sw: usize, sh: usize, ow: usize, oh: usize) -> Vec<u8> {
    let scale = ((ow as f64) / (sw as f64)).max((oh as f64) / (sh as f64));
    let crop_w = ((ow as f64) / scale).min(sw as f64);
    let crop_h = ((oh as f64) / scale).min(sh as f64);
    let off_x = ((sw as f64) - crop_w) * 0.5;
    let off_y = ((sh as f64) - crop_h) * 0.5;

    let mut out = vec![0u8; ow * oh * 4];
    for y in 0..oh {
        let sy = ((off_y + ((y as f64 + 0.5) / (oh as f64)) * crop_h) as usize).min(sh - 1);
        for x in 0..ow {
            let sx = ((off_x + ((x as f64 + 0.5) / (ow as f64)) * crop_w) as usize).min(sw - 1);
            let si = (sy * sw + sx) * 4;
            let di = (y * ow + x) * 4;
            out[di..di + 4].copy_from_slice(&src[si..si + 4]);
        }
    }
    out
}

fn composite_foreground_fit(dst: &mut [u8], ow: usize, oh: usize, src: &[u8], sw: usize, sh: usize) {
    let scale = ((ow as f64) / (sw as f64)).min((oh as f64) / (sh as f64));
    let fw = ((sw as f64 * scale).round() as usize).clamp(1, ow);
    let fh = ((sh as f64 * scale).round() as usize).clamp(1, oh);
    let x0 = (ow - fw) / 2;
    let y0 = (oh - fh) / 2;

    // Subtle soft drop-shadow margin around foreground pillarbars/letterbars
    let shadow_px = (ow.min(oh) / 48).clamp(2, 16);
    for y in y0.saturating_sub(shadow_px)..(y0 + fh + shadow_px).min(oh) {
        for x in x0.saturating_sub(shadow_px)..(x0 + fw + shadow_px).min(ow) {
            if x >= x0 && x < x0 + fw && y >= y0 && y < y0 + fh {
                continue;
            }
            let dx = if x < x0 { x0 - x } else { x.saturating_sub(x0 + fw - 1) };
            let dy = if y < y0 { y0 - y } else { y.saturating_sub(y0 + fh - 1) };
            let d = ((dx * dx + dy * dy) as f32).sqrt() / (shadow_px as f32);
            if d < 1.0 {
                let shade = 1.0 - 0.35 * (1.0 - d);
                let di = (y * ow + x) * 4;
                dst[di] = (f32::from(dst[di]) * shade) as u8;
                dst[di + 1] = (f32::from(dst[di + 1]) * shade) as u8;
                dst[di + 2] = (f32::from(dst[di + 2]) * shade) as u8;
            }
        }
    }

    for fy in 0..fh {
        let sy = ((fy * sh) / fh).min(sh - 1);
        for fx in 0..fw {
            let sx = ((fx * sw) / fw).min(sw - 1);
            let si = (sy * sw + sx) * 4;
            let di = ((y0 + fy) * ow + (x0 + fx)) * 4;
            dst[di..di + 3].copy_from_slice(&src[si..si + 3]);
            dst[di + 3] = 255;
        }
    }
}

fn box_blur_rgba(buf: &mut [u8], w: usize, h: usize, radius: usize) {
    if w == 0 || h == 0 || radius == 0 {
        return;
    }
    let mut tmp = buf.to_vec();
    // Horizontal pass
    for y in 0..h {
        for x in 0..w {
            let x_lo = x.saturating_sub(radius);
            let x_hi = (x + radius).min(w - 1);
            let cnt = (x_hi - x_lo + 1) as u32;
            let (mut sr, mut sg, mut sb) = (0u32, 0u32, 0u32);
            for k in x_lo..=x_hi {
                let i = (y * w + k) * 4;
                sr += u32::from(buf[i]);
                sg += u32::from(buf[i + 1]);
                sb += u32::from(buf[i + 2]);
            }
            let di = (y * w + x) * 4;
            tmp[di] = (sr / cnt) as u8;
            tmp[di + 1] = (sg / cnt) as u8;
            tmp[di + 2] = (sb / cnt) as u8;
        }
    }
    // Vertical pass
    for y in 0..h {
        let y_lo = y.saturating_sub(radius);
        let y_hi = (y + radius).min(h - 1);
        let cnt = (y_hi - y_lo + 1) as u32;
        for x in 0..w {
            let (mut sr, mut sg, mut sb) = (0u32, 0u32, 0u32);
            for k in y_lo..=y_hi {
                let i = (k * w + x) * 4;
                sr += u32::from(tmp[i]);
                sg += u32::from(tmp[i + 1]);
                sb += u32::from(tmp[i + 2]);
            }
            let di = (y * w + x) * 4;
            buf[di] = (sr / cnt) as u8;
            buf[di + 1] = (sg / cnt) as u8;
            buf[di + 2] = (sb / cnt) as u8;
        }
    }
}

/// Highlight & Conceal mode (`EffectCensored` / `EffectAim`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConcealMode {
    Pixelate,
    Blur,
    Spotlight,
    Outline,
}

/// Shape of a tracked Highlight & Conceal mask.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RegionShape {
    Rectangle,
    Ellipse,
}

/// Normalized `(0..=1)` keyframe for a tracked Highlight & Conceal region.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackedRegionKeyframe {
    pub time_sec: f64,
    pub cx: f32,
    pub cy: f32,
    pub w: f32,
    pub h: f32,
}

/// Specification for [`apply_highlight_conceal_rgba`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HighlightConcealSpec {
    pub mode: ConcealMode,
    pub shape: RegionShape,
    pub strength: f32,
    pub feather: f32,
    pub outline_color: [u8; 4],
    pub keyframes: Vec<TrackedRegionKeyframe>,
}

/// Linearly interpolates normalized `(cx, cy, w, h)` across `keyframes` at `time_sec`.
pub fn interpolate_region_at(keyframes: &[TrackedRegionKeyframe], time_sec: f64) -> (f32, f32, f32, f32) {
    let Some(first) = keyframes.first() else {
        return (0.5, 0.5, 0.25, 0.25);
    };
    if keyframes.len() == 1 || time_sec <= first.time_sec {
        return clamp_region(first.cx, first.cy, first.w, first.h);
    }
    let last = &keyframes[keyframes.len() - 1];
    if time_sec >= last.time_sec {
        return clamp_region(last.cx, last.cy, last.w, last.h);
    }
    for pair in keyframes.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        if time_sec >= a.time_sec && time_sec <= b.time_sec {
            let span = (b.time_sec - a.time_sec).max(1e-9);
            let t = ((time_sec - a.time_sec) / span).clamp(0.0, 1.0) as f32;
            return clamp_region(a.cx + (b.cx - a.cx) * t, a.cy + (b.cy - a.cy) * t, a.w + (b.w - a.w) * t, a.h + (b.h - a.h) * t);
        }
    }
    clamp_region(last.cx, last.cy, last.w, last.h)
}

fn clamp_region(cx: f32, cy: f32, w: f32, h: f32) -> (f32, f32, f32, f32) {
    (cx.clamp(0.0, 1.0), cy.clamp(0.0, 1.0), w.clamp(0.01, 1.0), h.clamp(0.01, 1.0))
}

/// Applies Movavi's Highlight & Conceal (`Pixelate`, `Blur`, `Spotlight`, `Outline`) at `time_sec`.
pub fn apply_highlight_conceal_rgba(rgba: &mut [u8], width: u32, height: u32, spec: &HighlightConcealSpec, time_sec: f64) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || rgba.len() < w.saturating_mul(h).saturating_mul(4) {
        return;
    }
    let (cx, cy, rw, rh) = interpolate_region_at(&spec.keyframes, time_sec);
    let strength = spec.strength.clamp(0.05, 1.0);
    let feather = spec.feather.clamp(0.0, 0.5);

    let alt_buf = match spec.mode {
        ConcealMode::Pixelate => {
            let block = ((strength * 28.0).round() as usize).clamp(2, 64);
            Some(build_pixelated_copy(rgba, w, h, block))
        }
        ConcealMode::Blur => {
            let mut copy = rgba[..w * h * 4].to_vec();
            let rad = ((strength * 20.0).round() as usize).clamp(2, 48);
            box_blur_rgba(&mut copy, w, h, rad);
            Some(copy)
        }
        ConcealMode::Spotlight | ConcealMode::Outline => None,
    };

    for y in 0..h {
        let ny = (y as f32 + 0.5) / (h as f32);
        for x in 0..w {
            let nx = (x as f32 + 0.5) / (w as f32);
            let dist = normalized_region_distance(nx, ny, cx, cy, rw * 0.5, rh * 0.5, spec.shape);
            let inside_alpha = smooth_inside(dist, feather);
            let idx = (y * w + x) * 4;
            match spec.mode {
                ConcealMode::Pixelate | ConcealMode::Blur => {
                    if inside_alpha > 0.0
                        && let Some(ref alt) = alt_buf
                    {
                        blend_rgb_in_place(&mut rgba[idx..idx + 3], &alt[idx..idx + 3], inside_alpha);
                    }
                }
                ConcealMode::Spotlight => {
                    let dim = 1.0 - strength * 0.85 * (1.0 - inside_alpha);
                    rgba[idx] = (f32::from(rgba[idx]) * dim).round() as u8;
                    rgba[idx + 1] = (f32::from(rgba[idx + 1]) * dim).round() as u8;
                    rgba[idx + 2] = (f32::from(rgba[idx + 2]) * dim).round() as u8;
                }
                ConcealMode::Outline => {
                    let stroke_norm = (2.0 + strength * 6.0) / (w.min(h).max(1) as f32) / rw.min(rh).max(0.05);
                    let border = 1.0 - ((dist - 1.0).abs() / stroke_norm.max(0.01)).clamp(0.0, 1.0);
                    if border > 0.0 {
                        let a = border * (f32::from(spec.outline_color[3]) / 255.0);
                        blend_rgb_in_place(&mut rgba[idx..idx + 3], &spec.outline_color[..3], a);
                    }
                }
            }
        }
    }
}

fn normalized_region_distance(nx: f32, ny: f32, cx: f32, cy: f32, hx: f32, hy: f32, shape: RegionShape) -> f32 {
    let dx = (nx - cx).abs() / hx.max(1e-4);
    let dy = (ny - cy).abs() / hy.max(1e-4);
    match shape {
        RegionShape::Rectangle => dx.max(dy),
        RegionShape::Ellipse => (dx * dx + dy * dy).sqrt(),
    }
}

fn smooth_inside(dist: f32, feather: f32) -> f32 {
    if dist <= 1.0 - feather {
        1.0
    } else if dist >= 1.0 + feather {
        0.0
    } else {
        let span = (2.0 * feather).max(1e-5);
        ((1.0 + feather - dist) / span).clamp(0.0, 1.0)
    }
}

fn blend_rgb_in_place(dst: &mut [u8], src: &[u8], alpha: f32) {
    let a = alpha.clamp(0.0, 1.0);
    for c in 0..3 {
        dst[c] = (f32::from(dst[c]) * (1.0 - a) + f32::from(src[c]) * a).round() as u8;
    }
}

fn build_pixelated_copy(rgba: &[u8], w: usize, h: usize, block: usize) -> Vec<u8> {
    let mut out = rgba[..w * h * 4].to_vec();
    let mut by = 0usize;
    while by < h {
        let y_end = (by + block).min(h);
        let mut bx = 0usize;
        while bx < w {
            let x_end = (bx + block).min(w);
            let mut sr = 0u32;
            let mut sg = 0u32;
            let mut sb = 0u32;
            let mut cnt = 0u32;
            for y in by..y_end {
                for x in bx..x_end {
                    let i = (y * w + x) * 4;
                    sr += u32::from(rgba[i]);
                    sg += u32::from(rgba[i + 1]);
                    sb += u32::from(rgba[i + 2]);
                    cnt += 1;
                }
            }
            let c = cnt.max(1);
            let avg = [(sr / c) as u8, (sg / c) as u8, (sb / c) as u8];
            for y in by..y_end {
                for x in bx..x_end {
                    let i = (y * w + x) * 4;
                    out[i..i + 3].copy_from_slice(&avg);
                }
            }
            bx += block;
        }
        by += block;
    }
    out
}

// ---------------------------------------------------------------------------------------------
// 4. FastTrack HD Proxy Manager & Aspect-Ratio Mismatch Detector
// ---------------------------------------------------------------------------------------------

/// Proxy resolution tier for Movavi's `FastTrack HD` playback accelerator.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProxyTier {
    P360,
    #[default]
    P540,
    P720,
}

impl ProxyTier {
    pub fn from_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "360p" | "p360" | "low" => Some(Self::P360),
            "540p" | "p540" | "medium" => Some(Self::P540),
            "720p" | "p720" | "high" => Some(Self::P720),
            _ => None,
        }
    }

    pub fn target_short_edge(self) -> u32 {
        match self {
            Self::P360 => 360,
            Self::P540 => 540,
            Self::P720 => 720,
        }
    }

    /// Computes even-aligned `(proxy_w, proxy_h)` preserving source aspect ratio.
    pub fn dimensions_for(self, src_w: u32, src_h: u32) -> (u32, u32) {
        let w = src_w.max(2);
        let h = src_h.max(2);
        let short = w.min(h);
        let target = self.target_short_edge();
        if short <= target {
            return (w & !1, h & !1);
        }
        let scale = f64::from(target) / f64::from(short);
        let pw = (((f64::from(w) * scale).round() as u32).max(2) + 1) & !1;
        let ph = (((f64::from(h) * scale).round() as u32).max(2) + 1) & !1;
        (pw, ph)
    }
}

/// FastTrack HD proxy & preview cache configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FastTrackConfig {
    pub enabled: bool,
    pub tier: ProxyTier,
    pub max_cache_mb: u64,
    pub hardware_decode: bool,
}

impl Default for FastTrackConfig {
    fn default() -> Self {
        Self { enabled: true, tier: ProxyTier::P540, max_cache_mb: 4096, hardware_decode: true }
    }
}

/// Aspect-ratio mismatch diagnostic when placing e.g. a 9:16 clip into a 16:9 sequence.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AspectMismatchNotice {
    pub clip_width: u32,
    pub clip_height: u32,
    pub seq_width: u32,
    pub seq_height: u32,
    pub is_vertical_in_landscape: bool,
    pub is_landscape_in_vertical: bool,
    pub recommended_actions: Vec<&'static str>,
}

/// Detects significant aspect-ratio mismatch (e.g. 9:16 portrait clip in 16:9 sequence).
pub fn detect_aspect_mismatch(clip_w: u32, clip_h: u32, seq_w: u32, seq_h: u32) -> Option<AspectMismatchNotice> {
    if clip_w == 0 || clip_h == 0 || seq_w == 0 || seq_h == 0 {
        return None;
    }
    let clip_ar = f64::from(clip_w) / f64::from(clip_h);
    let seq_ar = f64::from(seq_w) / f64::from(seq_h);
    if (clip_ar - seq_ar).abs() < 0.12 {
        return None;
    }
    let is_vert_in_land = clip_h > clip_w && seq_w > seq_h;
    let is_land_in_vert = clip_w > clip_h && seq_h > seq_w;
    let mut actions = vec!["Apply Blurred Backdrop (Vertical Fix)"];
    if is_vert_in_land {
        actions.push("Change Sequence to 9:16");
    } else {
        actions.push("Match Sequence Aspect Ratio");
    }
    actions.push("Keep Pillarboxed / Letterboxed");
    Some(AspectMismatchNotice {
        clip_width: clip_w,
        clip_height: clip_h,
        seq_width: seq_w,
        seq_height: seq_h,
        is_vertical_in_landscape: is_vert_in_land,
        is_landscape_in_vertical: is_land_in_vert,
        recommended_actions: actions,
    })
}

// ---------------------------------------------------------------------------------------------
// Engine Command Handlers
// ---------------------------------------------------------------------------------------------

fn extract_mpack_manifest_and_entries(s: &Session, p: &Value, cmd: &str) -> Result<(movavi::MovaviPackManifest, Vec<crate::drfx_zip::ZipEntry>)> {
    if let Some(j) = str_p(p, "json") {
        let manifest = movavi::inspect_movavi_pack_json(j).map_err(|e| bad(cmd, e.to_string()))?;
        return Ok((manifest, Vec::new()));
    }
    let bytes = if let Some(b64) = str_p(p, "base64") {
        base64_decode(b64).ok_or_else(|| bad(cmd, "invalid base64 `.mpack` payload"))?
    } else if let Some(path) = str_p(p, "path") {
        s.services.read_file(path).map_err(|e| bad(cmd, format!("cannot read `{path}`: {e}")))?
    } else {
        return Err(bad(cmd, "supply `path`, `base64`, or `json`"));
    };

    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
        let entries = crate::drfx_zip::read_zip_entries(&bytes).map_err(|e| bad(cmd, format!("invalid `.mpack` ZIP archive: {e}")))?;
        let cfg_entry = entries
            .iter()
            .find(|e| {
                let low = e.name.to_ascii_lowercase();
                low == "config_v4/config.json" || low == "config.json" || low.ends_with("/config.json")
            })
            .ok_or_else(|| bad(cmd, "`.mpack` archive does not contain `config_V4/config.json` or `config.json`"))?;
        let json_str = std::str::from_utf8(&cfg_entry.data).map_err(|e| bad(cmd, format!("invalid UTF-8 in `.mpack` config.json: {e}")))?;
        let manifest = movavi::inspect_movavi_pack_json(json_str).map_err(|e| bad(cmd, e.to_string()))?;
        return Ok((manifest, entries));
    }

    let raw_json = String::from_utf8(bytes).map_err(|e| bad(cmd, format!("invalid UTF-8 in Movavi pack manifest: {e}")))?;
    let manifest = movavi::inspect_movavi_pack_json(&raw_json).map_err(|e| bad(cmd, e.to_string()))?;
    Ok((manifest, Vec::new()))
}

fn cmd_inspect_pack(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "movavi.inspectPack";
    let (manifest, entries) = extract_mpack_manifest_and_entries(s, p, CMD)?;
    let mut out = serde_json::to_value(&manifest).map_err(|e| EngineError::Other(e.to_string()))?;
    if !entries.is_empty()
        && let Some(obj) = out.as_object_mut()
    {
        obj.insert("archiveEntries".into(), json!(entries.len()));
    }
    Ok(out)
}

fn cmd_import_pack(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "movavi.importPack";
    let (manifest, entries) = extract_mpack_manifest_and_entries(s, p, CMD)?;

    let mut lut_files = Vec::new();
    let luts_dir = s.prefs_path.as_ref().and_then(|pp| pp.parent()).map(|d| d.join("LUTs"));
    for ent in &entries {
        if ent.name.to_ascii_lowercase().ends_with(".cube") {
            let fname = ent.name.rsplit('/').next().unwrap_or(&ent.name).to_string();
            if let Some(dir) = &luts_dir {
                let dst = dir.join(&fname).to_string_lossy().into_owned();
                let _ = s.services.write_file(&dst, &ent.data);
            }
            lut_files.push(fname);
        }
    }

    let (w, h, rate) =
        s.active_sequence().map_or((1920, 1080, FrameRate::FPS_30), |seq| (seq.settings.width.max(320), seq.settings.height.max(240), seq.settings.frame_rate));
    let bin_label = format!("Movavi Pack: {}", manifest.title);

    let (bin_id, created_ids) = s.edit(&format!("Import Movavi Pack: {}", manifest.title), |proj, st| {
        let bid = proj.add_bin(&bin_label, None);
        let mut ids = Vec::new();
        for item in &manifest.items {
            if matches!(
                item.category,
                MovaviStoreCategory::Titles | MovaviStoreCategory::Callouts | MovaviStoreCategory::Stickers | MovaviStoreCategory::IntroOutro
            ) {
                let mut layers =
                    vec![new_text_layer(&item.title, Vec2::new(f64::from(w) * 0.5, f64::from(h) * 0.5), (f64::from(h) * 0.065).clamp(24.0, 120.0))];
                ensure_layer_uids(&mut layers);
                let gid = proj.add_item(&item.title, Label::Lavender, ItemKind::Graphic { width: w, height: h, rate }, Some(bid));
                if let Some(pi) = proj.item_mut(gid) {
                    pi.metadata.insert("movavi.packId".into(), manifest.pack_id.clone());
                    pi.metadata.insert("movavi.category".into(), item.category.label().into());
                    if !item.resource_path.is_empty() {
                        pi.metadata.insert("movavi.resourcePath".into(), item.resource_path.clone());
                    }
                }
                proj.source_graphics.insert(gid, SourceGraphic { layers, meta: None });
                ids.push(gid);
            }
        }
        st.project_selection.clone_from(&ids);
        Ok((bid, ids))
    })?;

    Ok(json!({
        "packId": manifest.pack_id,
        "title": manifest.title,
        "vendor": manifest.vendor,
        "bin": bin_id.0,
        "entriesCount": entries.len(),
        "manifestItems": manifest.items.len(),
        "graphicsCreated": created_ids.len(),
        "graphicItems": created_ids.iter().map(|i| i.0).collect::<Vec<_>>(),
        "lutsFound": lut_files.len(),
        "lutFiles": lut_files,
    }))
}

pub(crate) fn open_movavi_project_bytes(s: &mut Session, path: &str, bytes: &[u8]) -> Result<Value> {
    let p = std::path::Path::new(path);
    let document = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let stem = p.file_stem().map(|n| n.to_string_lossy().into_owned()).filter(|n| !n.is_empty());
    let project_name = stem.clone().unwrap_or_else(|| "Movavi Project".into());
    let opts = ImportOptions { base_dir: document.parent().map(|d| d.to_string_lossy().into_owned()), name: stem, edl_frame_rate: None };
    let (fragment, report) = movavi::import(bytes, &opts).map_err(|e| EngineError::Other(format!("{path}: {e}")))?;
    for item in fragment.project.items.values() {
        if let ItemKind::Sequence(seq) = &item.kind {
            seq.settings.validate().map_err(|e| EngineError::Other(format!("{path}: invalid imported sequence settings: {e}")))?;
        }
    }

    let mut project = filmcraft_project::Project::new(&project_name);
    let before: std::collections::HashSet<ItemId> = project.items.keys().copied().collect();
    let seqs = filmcraft_interchange::merge_into(&mut project, fragment, None);
    project.resolve_placed_auto_points(
        |seq| !before.contains(&seq),
        |source| !matches!(&source.kind, ItemKind::Media(m) if matches!(m.media, filmcraft_project::MediaRef::File { .. })),
    );
    crate::commands::install_project(s, project, None, true);
    if let Some(&seq) = seqs.first() {
        s.state.active_sequence = Some(seq);
        s.state.open_sequences = vec![seq];
        s.events.push(crate::Event::OpenSequence(seq));
    }
    s.history = Default::default();
    s.history.limit = 200;
    s.saved_revision = s.revision;
    let missing = crate::relink::on_open(s);
    let msgs: Vec<String> = report.entries.iter().map(|e| e.message.clone()).collect();
    Ok(json!({
        "path": path,
        "imported": {
            "format": "Movavi Project",
            "sequences": seqs.iter().map(|i| i.0).collect::<Vec<_>>(),
            "report": msgs,
        },
        "schemaVersion": filmcraft_format::SCHEMA_VERSION,
        "migrated": false,
        "missingMedia": missing,
    }))
}

fn cmd_import_project(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "movavi.importProject";
    let (bytes, base_dir, stem) = if let Some(data) = str_p(p, "data") {
        (data.as_bytes().to_vec(), None, str_p(p, "name").map(str::to_string))
    } else if let Some(path) = str_p(p, "path") {
        let b = s.services.read_file(path).map_err(|e| bad(CMD, format!("cannot read `{path}`: {e}")))?;
        let dir = std::path::Path::new(path).parent().map(|d| d.to_string_lossy().to_string());
        let st = std::path::Path::new(path).file_stem().map(|n| n.to_string_lossy().to_string());
        (b, dir, st)
    } else {
        return Err(bad(CMD, "supply `path` or inline `data`"));
    };
    let opts = ImportOptions { base_dir, name: stem, edl_frame_rate: None };
    let (fragment, report) = movavi::import(&bytes, &opts).map_err(|e| bad(CMD, e.to_string()))?;
    let seqs = s.edit("Import Movavi Project", |proj, _| Ok(filmcraft_interchange::merge_into(proj, fragment, None)))?;
    if let Some(&first) = seqs.first() {
        s.state.active_sequence = Some(first);
        if !s.state.open_sequences.contains(&first) {
            s.state.open_sequences.push(first);
        }
    }
    let msgs: Vec<String> = report.entries.iter().map(|e| e.message.clone()).collect();
    Ok(json!({
        "sequences": seqs.iter().map(|i| i.0).collect::<Vec<_>>(),
        "report": msgs,
    }))
}

fn cmd_export_project(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "movavi.exportProject";
    let seq_id: ItemId = s.state.active_sequence.ok_or(EngineError::NoSequence)?;
    let opts = ExportOptions { name: s.project.item(seq_id).map(|i| i.name.clone()), ..Default::default() };
    let (bytes, _) = movavi::export(&s.project, Some(seq_id), &opts).map_err(|e| bad(CMD, e.to_string()))?;
    if let Some(path) = str_p(p, "path") {
        s.services.write_file(path, &bytes).map_err(|e| bad(CMD, format!("cannot write `{path}`: {e}")))?;
        return Ok(json!({ "path": path, "bytes": bytes.len() }));
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Ok(json!({ "bytes": bytes.len(), "mepx": text }))
}

fn cmd_montage_themes(_: &mut Session, _: &Value) -> Result<Value> {
    serde_json::to_value(montage_themes()).map_err(|e| EngineError::Other(e.to_string()))
}

fn extract_sequence_mono_pcm(s: &Session) -> (Vec<f32>, u32) {
    let Some(seq) = s.active_sequence() else {
        return (Vec::new(), 48_000);
    };
    let sr = seq.settings.sample_rate.clamp(8_000, 192_000);
    let dur_sec = seq.duration().seconds().clamp(0.0, 600.0);
    let frames = (dur_sec * f64::from(sr)).round() as usize;
    if frames == 0 {
        return (Vec::new(), sr);
    }
    let provider = s.media.provider(s.project.clone(), s.services.clone());
    let mixed = filmcraft_render::audio::mix_sequence(&s.project, seq, 0, frames, &provider);
    if mixed.channels.is_empty() {
        return (Vec::new(), sr);
    }
    let ch_count = mixed.channels.len() as f32;
    let n = mixed.channels[0].len();
    let mut mono = vec![0.0_f32; n];
    for ch in &mixed.channels {
        for (dst, &sample) in mono.iter_mut().zip(ch.iter()) {
            if sample.is_finite() {
                *dst += sample / ch_count;
            }
        }
    }
    (mono, mixed.sample_rate.clamp(8_000, 384_000))
}

fn cmd_montage_build(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "montage.build";
    let theme = match str_p(p, "theme") {
        Some(name) => MontageTheme::from_name(name).ok_or_else(|| bad(CMD, format!("unknown montage theme `{name}`")))?,
        None => MontageTheme::Travel,
    };
    let explicit_durs = p.get("clipDurations").and_then(Value::as_array);
    let clip_durations: Vec<f64> = if let Some(arr) = explicit_durs {
        arr.iter().filter_map(Value::as_f64).filter(|d| d.is_finite() && *d > 0.0).collect()
    } else if let Some(seq) = s.active_sequence() {
        seq.video_tracks.first().map(|t| t.items.iter().map(|it| it.duration.seconds()).filter(|&d| d > 0.0).collect()).unwrap_or_default()
    } else {
        Vec::new()
    };

    let (beats, auto_music_dur) = if let Some(arr) = p.get("beats").and_then(Value::as_array) {
        (arr.iter().filter_map(Value::as_f64).collect::<Vec<_>>(), None)
    } else {
        let (mono, sr) = extract_sequence_mono_pcm(s);
        if mono.is_empty() {
            (Vec::new(), None)
        } else {
            let dur = (mono.len() as f64) / f64::from(sr.max(1));
            let det = detect_audio_beats(&mono, sr, 60.0, 200.0);
            (det.beat_timestamps_sec, (dur > 0.5).then_some(dur))
        }
    };

    let input = MontageInput {
        theme,
        clip_durations_sec: clip_durations,
        beat_timestamps_sec: beats,
        music_duration_sec: f64_p(p, "musicDuration").or(auto_music_dur),
        fit_to_music: bool_p(p, "fitToMusic").unwrap_or(true),
        intro_text: str_p(p, "introText").map(str::to_string),
        outro_text: str_p(p, "outroText").map(str::to_string),
    };
    let plan = build_montage_plan(&input);
    let should_apply = bool_p(p, "applyToTimeline").unwrap_or(explicit_durs.is_none() && s.active_sequence().is_some());
    let (mut applied, mut transitions_added, mut titles_added) = (false, 0usize, 0usize);
    if should_apply
        && !plan.clips.is_empty()
        && let Some(seq_id) = s.state.active_sequence
    {
        let (tr_cnt, ti_cnt) = apply_montage_plan_to_sequence(s, seq_id, &plan)?;
        applied = true;
        transitions_added = tr_cnt;
        titles_added = ti_cnt;
    }

    let mut out = serde_json::to_value(&plan).map_err(|e| EngineError::Other(e.to_string()))?;
    if let Some(obj) = out.as_object_mut() {
        obj.insert("appliedToTimeline".into(), json!(applied));
        obj.insert("transitionsAdded".into(), json!(transitions_added));
        obj.insert("titlesAdded".into(), json!(titles_added));
    }
    Ok(out)
}

fn apply_montage_plan_to_sequence(s: &mut Session, seq_id: ItemId, plan: &MontagePlan) -> Result<(usize, usize)> {
    s.edit("Montage Wizard", |proj, _| {
        let (w, h, rate) = {
            let seq = proj.sequence(seq_id).ok_or(EngineError::NoSequence)?;
            (seq.settings.width, seq.settings.height, seq.settings.frame_rate)
        };
        let fd = rate.frame_duration();
        let mut trans_ids = Vec::new();
        for _ in 0..plan.clips.len() {
            trans_ids.push(TransitionId(proj.alloc_id()));
        }

        let mut title_items: Vec<TrackItem> = Vec::new();
        let font_sz = (f64::from(h.max(240)) * 0.065).clamp(24.0, 120.0);
        let center_pos = Vec2::new(f64::from(w) * 0.5, f64::from(h) * 0.5);
        for (title_text, start_sec, dur_sec) in
            [plan.intro_title.as_ref().map(|(txt, dur)| (txt.as_str(), 0.0, *dur)), plan.outro_title.as_ref().map(|(txt, st, dur)| (txt.as_str(), *st, *dur))]
                .into_iter()
                .flatten()
        {
            let src = crate::graphics::graphic_source(proj, w, h, rate);
            let t_start = rate.snap(Tick::from_seconds_f64(start_sec));
            let t_dur = rate.snap_nearest(Tick::from_seconds_f64(dur_sec)).max(fd);
            if let Some(mut ti) = proj.make_track_item(src, TrackKind::Video, t_start, TimeRange::new(Tick::ZERO, t_dur), rate) {
                ti.name = title_text.to_string();
                ti.effects.push(new_text_layer(title_text, center_pos, font_sz));
                ensure_layer_uids(&mut ti.effects);
                for eff in &mut ti.effects {
                    filmcraft_project::resolve_auto_points(eff, (w, h), (w, h));
                }
                title_items.push(ti);
            }
        }
        let v2_track_id = TrackId(proj.alloc_id());

        let seq = proj.sequence_mut(seq_id).ok_or(EngineError::NoSequence)?;
        let mut transitions_added = 0usize;
        if let Some(v1) = seq.video_tracks.first_mut()
            && !v1.locked
        {
            let count = v1.items.len().min(plan.clips.len());
            v1.items.truncate(count);
            for (it, slot) in v1.items.iter_mut().zip(plan.clips.iter()) {
                it.start = rate.snap(Tick::from_seconds_f64(slot.timeline_start_sec));
                it.duration = rate.snap_nearest(Tick::from_seconds_f64(slot.duration_sec)).max(fd);
                it.source_in = rate.snap(Tick::from_seconds_f64(slot.source_in_sec)).max(Tick::ZERO);
            }
            v1.sort();
            v1.transitions.clear();
            if let Some(tdef) = filmcraft_project::find_effect(plan.theme.transition_effect) {
                let want_tdur = rate.snap_nearest(Tick::from_seconds_f64(plan.theme.transition_duration_sec)).max(fd);
                for pair_idx in 1..v1.items.len() {
                    let left = &v1.items[pair_idx - 1];
                    let right = &v1.items[pair_idx];
                    if left.end() == right.start {
                        let tdur = want_tdur.min(left.duration).min(right.duration);
                        if tdur >= fd {
                            let half = Tick(tdur.0 / 2);
                            v1.transitions.push(Transition {
                                id: trans_ids[pair_idx],
                                effect: tdef.instance(),
                                start: (right.start - half).max(Tick::ZERO),
                                duration: tdur,
                                from: Some(left.id),
                                to: Some(right.id),
                                align: TransitionAlign::CenterAtCut,
                                reverse: false,
                            });
                            transitions_added += 1;
                        }
                    }
                }
            }
        }

        if let Some(trim_sec) = plan.music_trim_duration_sec
            && let Some(a1) = seq.audio_tracks.first_mut()
            && !a1.locked
        {
            let max_end = rate.snap_nearest(Tick::from_seconds_f64(trim_sec.max(plan.total_duration_sec))).max(fd);
            a1.items.retain_mut(|it| {
                if it.start >= max_end {
                    return false;
                }
                if it.end() > max_end {
                    it.duration = (max_end - it.start).max(fd);
                }
                true
            });
            a1.transitions.clear();
        }

        let titles_added = title_items.len();
        if !title_items.is_empty() {
            if seq.video_tracks.len() < 2 {
                seq.video_tracks.push(Track::new(v2_track_id, TrackKind::Video, "Video 2".into()));
            }
            if let Some(v2) = seq.video_tracks.get_mut(1)
                && !v2.locked
            {
                for ti in title_items {
                    let rng = ti.range();
                    v2.items.retain(|existing| !existing.range().overlaps(&rng));
                    v2.items.push(ti);
                }
                v2.sort();
            }
        }
        Ok((transitions_added, titles_added))
    })
}

fn cmd_detect_beats(s: &mut Session, p: &Value) -> Result<Value> {
    let explicit = p.get("samples").and_then(Value::as_array);
    let (samples, sr) = if let Some(arr) = explicit {
        let pcm: Vec<f32> = arr.iter().filter_map(Value::as_f64).map(|v| v as f32).collect();
        let rate = u64_p(p, "sampleRate").unwrap_or(48_000).clamp(8_000, 384_000) as u32;
        (pcm, rate)
    } else {
        extract_sequence_mono_pcm(s)
    };
    let min_bpm = f64_p(p, "minBpm").unwrap_or(60.0);
    let max_bpm = f64_p(p, "maxBpm").unwrap_or(200.0);
    let res = detect_audio_beats(&samples, sr, min_bpm, max_bpm);

    let add_markers = bool_p(p, "addMarkers").unwrap_or(explicit.is_none() && s.active_sequence().is_some());
    let mut markers_added = 0usize;
    if add_markers
        && !res.beat_timestamps_sec.is_empty()
        && let Some(seq_id) = s.state.active_sequence
    {
        markers_added = s.edit("Detect Audio Beats", |proj, _| {
            let mut ids = Vec::with_capacity(res.beat_timestamps_sec.len());
            for _ in 0..res.beat_timestamps_sec.len() {
                ids.push(MarkerId(proj.alloc_id()));
            }
            let seq = proj.sequence_mut(seq_id).ok_or(EngineError::NoSequence)?;
            let rate = seq.settings.frame_rate;
            for (idx, (&beat_sec, mid)) in res.beat_timestamps_sec.iter().zip(ids).enumerate() {
                seq.markers.push(Marker {
                    url: String::new(),
                    author: String::new(),
                    custom_color: None,
                    id: mid,
                    start: rate.snap(Tick::from_seconds_f64(beat_sec)).max(Tick::ZERO),
                    duration: Tick::ZERO,
                    name: format!("Beat {}", idx + 1),
                    comment: format!("{:.1} BPM", res.bpm),
                    kind: MarkerKind::Comment,
                    color: Label::Mango,
                });
            }
            Ok(res.beat_timestamps_sec.len())
        })?;
    }

    let mut out = serde_json::to_value(&res).map_err(|e| EngineError::Other(e.to_string()))?;
    if let Some(obj) = out.as_object_mut() {
        obj.insert("markersAdded".into(), json!(markers_added));
    }
    Ok(out)
}

fn cmd_remove_silence(s: &mut Session, p: &Value) -> Result<Value> {
    let explicit = p.get("samples").and_then(Value::as_array);
    let (samples, sr) = if let Some(arr) = explicit {
        let pcm: Vec<f32> = arr.iter().filter_map(Value::as_f64).map(|v| v as f32).collect();
        let rate = u64_p(p, "sampleRate").unwrap_or(48_000).clamp(8_000, 384_000) as u32;
        (pcm, rate)
    } else {
        extract_sequence_mono_pcm(s)
    };
    let cfg = SilenceRemovalConfig {
        threshold_db: f64_p(p, "thresholdDb").unwrap_or(-38.0),
        min_silence_ms: u64_p(p, "minSilenceMs").unwrap_or(350).clamp(20, 60_000) as u32,
        padding_ms: u64_p(p, "paddingMs").unwrap_or(60).clamp(0, 5_000) as u32,
    };
    let plan = detect_non_silent_segments(&samples, sr, cfg);
    let apply_tl = bool_p(p, "applyToTimeline").unwrap_or(explicit.is_none() && s.active_sequence().is_some());
    let (mut applied, mut v_clips, mut a_clips) = (false, 0usize, 0usize);
    if apply_tl
        && !plan.keep_segments.is_empty()
        && plan.removed_silence_sec > 0.001
        && let Some(seq_id) = s.state.active_sequence
    {
        let (vc, ac) = ripple_slice_sequence_to_segments(s, seq_id, &plan.keep_segments)?;
        applied = true;
        v_clips = vc;
        a_clips = ac;
    }

    let mut out = serde_json::to_value(&plan).map_err(|e| EngineError::Other(e.to_string()))?;
    if let Some(obj) = out.as_object_mut() {
        obj.insert("appliedToTimeline".into(), json!(applied));
        obj.insert("resultingVideoClips".into(), json!(v_clips));
        obj.insert("resultingAudioClips".into(), json!(a_clips));
    }
    Ok(out)
}

fn ripple_slice_sequence_to_segments(s: &mut Session, seq_id: ItemId, segments: &[KeepSegment]) -> Result<(usize, usize)> {
    s.edit("Remove Silence", |proj, _| {
        let rate = proj.sequence(seq_id).ok_or(EngineError::NoSequence)?.settings.frame_rate;
        let fd = rate.frame_duration();
        let windows: Vec<(Tick, Tick, Tick)> = segments
            .iter()
            .map(|seg| {
                let ws = rate.snap(Tick::from_seconds_f64(seg.source_in_sec)).max(Tick::ZERO);
                let we = rate.snap(Tick::from_seconds_f64(seg.source_out_sec)).max(ws);
                let dst = rate.snap(Tick::from_seconds_f64(seg.timeline_start_sec)).max(Tick::ZERO);
                (ws, we, dst)
            })
            .filter(|(ws, we, _)| *we > *ws)
            .collect();

        // Pre-allocate upper bound of fresh ClipIds before borrowing sequence mutably
        let upper_ids = {
            let seq = proj.sequence(seq_id).ok_or(EngineError::NoSequence)?;
            let orig_items: usize = seq.video_tracks.iter().chain(seq.audio_tracks.iter()).map(|t| t.items.len()).sum();
            orig_items.saturating_mul(windows.len().max(1))
        };
        let mut id_pool: Vec<ClipId> = (0..upper_ids).map(|_| ClipId(proj.alloc_id())).collect();

        let seq = proj.sequence_mut(seq_id).ok_or(EngineError::NoSequence)?;
        let slice_track = |tr: &mut Track, pool: &mut Vec<ClipId>| -> usize {
            if tr.locked || tr.items.is_empty() {
                return tr.items.len();
            }
            let old_items = std::mem::take(&mut tr.items);
            let mut next_items = Vec::new();
            for &(ws, we, dst_base) in &windows {
                for orig in &old_items {
                    let ov_s = orig.start.max(ws);
                    let ov_e = orig.end().min(we);
                    if ov_e - ov_s < fd {
                        continue;
                    }
                    let mut piece = orig.clone();
                    if let Some(cid) = pool.pop() {
                        piece.id = cid;
                    }
                    let src_advance = Tick(((ov_s - orig.start).0 as f64 * orig.speed.abs()).round() as i64);
                    piece.source_in = (orig.source_in + src_advance).max(Tick::ZERO);
                    piece.start = dst_base + (ov_s - ws);
                    piece.duration = ov_e - ov_s;
                    next_items.push(piece);
                }
            }
            tr.items = next_items;
            tr.transitions.clear();
            tr.sort();
            tr.items.len()
        };

        let mut v_total = 0usize;
        for tr in &mut seq.video_tracks {
            v_total += slice_track(tr, &mut id_pool);
        }
        let mut a_total = 0usize;
        for tr in &mut seq.audio_tracks {
            a_total += slice_track(tr, &mut id_pool);
        }
        Ok((v_total, a_total))
    })
}

fn cmd_detect_scenes(s: &mut Session, p: &Value) -> Result<Value> {
    let threshold = f64_p(p, "threshold").unwrap_or(0.32);
    let min_frames = u64_p(p, "minSceneFrames").unwrap_or(6).clamp(1, 600) as usize;
    let explicit = p.get("framesRgba").and_then(Value::as_array);
    let mut raw_frames: Vec<(Vec<u8>, u32, u32)> = Vec::new();
    let fps = if let Some(arr) = explicit {
        for fval in arr.iter().take(2048) {
            let w = fval.get("width").and_then(Value::as_u64).unwrap_or(4) as u32;
            let h = fval.get("height").and_then(Value::as_u64).unwrap_or(4) as u32;
            if let Some(px_arr) = fval.get("pixels").and_then(Value::as_array) {
                let bytes: Vec<u8> = px_arr.iter().filter_map(Value::as_u64).map(|v| v.min(255) as u8).collect();
                raw_frames.push((bytes, w, h));
            }
        }
        f64_p(p, "fps").unwrap_or_else(|| s.active_sequence().map_or(30.0, |q| q.settings.frame_rate.as_f64()))
    } else if let Some(seq) = s.active_sequence() {
        let rate = seq.settings.frame_rate;
        let fd = rate.frame_duration().0.max(1);
        let total_frames = ((seq.duration().0 / fd) as usize).min(600);
        for fi in 0..total_frames {
            let tick = Tick(fi as i64 * fd);
            if let Some(img) = s.render_program_at(0.125, tick)
                && img.w > 0
                && img.h > 0
            {
                raw_frames.push((img.over_black_rgba8(), img.w as u32, img.h as u32));
            }
        }
        rate.as_f64()
    } else {
        f64_p(p, "fps").unwrap_or(30.0)
    };

    let refs: Vec<(&[u8], u32, u32)> = raw_frames.iter().map(|(b, w, h)| (b.as_slice(), *w, *h)).collect();
    let cuts = detect_histogram_scene_cuts(&refs, fps, threshold, min_frames);

    let add_markers = bool_p(p, "addMarkers").unwrap_or(explicit.is_none() && s.active_sequence().is_some());
    let split_clips = bool_p(p, "splitClips").unwrap_or(false);
    let (mut markers_added, mut splits_applied) = (0usize, 0usize);
    if (add_markers || split_clips)
        && !cuts.is_empty()
        && let Some(seq_id) = s.state.active_sequence
    {
        let (mc, sc) = apply_scene_cuts_to_sequence(s, seq_id, &cuts, add_markers, split_clips)?;
        markers_added = mc;
        splits_applied = sc;
    }

    Ok(json!({
        "cuts": cuts,
        "count": cuts.len(),
        "markersAdded": markers_added,
        "splitsApplied": splits_applied,
    }))
}

fn apply_scene_cuts_to_sequence(s: &mut Session, seq_id: ItemId, cuts: &[SceneBoundary], add_markers: bool, split_clips: bool) -> Result<(usize, usize)> {
    s.edit("Detect Scene Cuts", |proj, _| {
        let marker_ids: Vec<MarkerId> = (0..cuts.len()).map(|_| MarkerId(proj.alloc_id())).collect();
        let split_ids: Vec<ClipId> = (0..cuts.len().saturating_mul(4)).map(|_| ClipId(proj.alloc_id())).collect();
        let mut split_pool = split_ids;
        let seq = proj.sequence_mut(seq_id).ok_or(EngineError::NoSequence)?;
        let rate = seq.settings.frame_rate;
        let fd = rate.frame_duration();

        let mut m_cnt = 0usize;
        if add_markers {
            for (idx, (cut, mid)) in cuts.iter().zip(marker_ids).enumerate() {
                seq.markers.push(Marker {
                    url: String::new(),
                    author: String::new(),
                    custom_color: None,
                    id: mid,
                    start: rate.snap(Tick::from_seconds_f64(cut.timestamp_sec)).max(Tick::ZERO),
                    duration: Tick::ZERO,
                    name: format!("Scene {}", idx + 1),
                    comment: format!("Frame {} (score {:.2})", cut.frame_index, cut.score),
                    kind: MarkerKind::Segmentation,
                    color: Label::Caribbean,
                });
                m_cnt += 1;
            }
        }

        let mut s_cnt = 0usize;
        if split_clips
            && let Some(v1) = seq.video_tracks.first_mut()
            && !v1.locked
        {
            for cut in cuts {
                let cut_tick = rate.snap(Tick::from_seconds_f64(cut.timestamp_sec));
                if let Some(pos) = v1.items.iter().position(|it| cut_tick >= it.start + fd && cut_tick <= it.end() - fd)
                    && let Some(new_id) = split_pool.pop()
                {
                    let left_dur = cut_tick - v1.items[pos].start;
                    let right_dur = v1.items[pos].end() - cut_tick;
                    let mut right = v1.items[pos].clone();
                    right.id = new_id;
                    right.start = cut_tick;
                    right.duration = right_dur;
                    right.source_in += Tick((left_dur.0 as f64 * right.speed.abs()).round() as i64);
                    v1.items[pos].duration = left_dur;
                    v1.items.insert(pos + 1, right);
                    s_cnt += 1;
                }
            }
            v1.sort();
        }
        Ok((m_cnt, s_cnt))
    })
}

fn cmd_clear_preview_cache(s: &mut Session, _: &Value) -> Result<Value> {
    let deleted = s.previews.delete(None);
    Ok(json!({ "deletedFiles": deleted }))
}

fn cmd_fasttrack_status(s: &mut Session, p: &Value) -> Result<Value> {
    let tier = str_p(p, "tier").and_then(ProxyTier::from_name).unwrap_or_default();
    let enabled = bool_p(p, "enabled").unwrap_or(true);
    let preview_count = s.previews.count();
    let proxy_items = s.project.items.values().filter(|it| it.as_media().is_some_and(|m| m.proxy.is_some())).count();
    let (sample_w, sample_h) = tier.dimensions_for(3840, 2160);
    Ok(json!({
        "enabled": enabled,
        "tier": tier,
        "shortEdge": tier.target_short_edge(),
        "sample4kProxySize": [sample_w, sample_h],
        "cachedPreviewRanges": preview_count,
        "linkedProxyMedia": proxy_items,
    }))
}

fn cmd_aspect_mismatch(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "movavi.checkAspectMismatch";
    let cw = u64_p(p, "clipWidth").ok_or_else(|| bad(CMD, "need `clipWidth`"))? as u32;
    let ch = u64_p(p, "clipHeight").ok_or_else(|| bad(CMD, "need `clipHeight`"))? as u32;
    let (def_sw, def_sh) = s.active_sequence().map_or((1920, 1080), |q| (q.settings.width, q.settings.height));
    let sw = u64_p(p, "seqWidth").map_or(def_sw, |v| v as u32);
    let sh = u64_p(p, "seqHeight").map_or(def_sh, |v| v as u32);
    let notice = detect_aspect_mismatch(cw, ch, sw, sh);
    Ok(json!({ "mismatch": notice }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn montage_wizard_lists_ten_themes_and_builds_beat_aligned_plan() {
        let themes = montage_themes();
        assert_eq!(themes.len(), 10);
        let plan = build_montage_plan(&MontageInput {
            theme: MontageTheme::MusicBeat,
            clip_durations_sec: vec![5.0, 5.0, 5.0, 5.0],
            beat_timestamps_sec: vec![1.0, 2.0, 3.1, 4.2, 5.3, 6.4, 7.5, 8.6],
            music_duration_sec: Some(10.0),
            fit_to_music: true,
            intro_text: Some("Summer Beats".into()),
            outro_text: Some("Thanks for Watching".into()),
        });
        assert!(plan.intro_title.is_some());
        assert!(plan.outro_title.is_some());
        assert_eq!(plan.clips.len(), 4);
        assert!(plan.clips.iter().any(|c| c.beat_aligned));
        assert!(plan.total_duration_sec > 4.0);
    }

    #[test]
    fn beat_detector_estimates_120_bpm_pulse_train() {
        let sr = 16_000u32;
        let mut pcm = vec![0.0_f32; (sr as usize) * 6];
        // 120 BPM = pulse every 0.5 seconds (8000 samples)
        for beat in 0..11 {
            let start = beat * 8_000 + 800;
            for k in 0..320 {
                if start + k < pcm.len() {
                    pcm[start + k] = 0.9 * ((k as f32 * 0.25).sin());
                }
            }
        }
        let res = detect_audio_beats(&pcm, sr, 60.0, 200.0);
        assert!((res.bpm - 120.0).abs() <= 4.0, "expected ~120 BPM, got {res:?}");
        assert!(res.beat_timestamps_sec.len() >= 9);
    }

    #[test]
    fn silence_remover_compacts_dead_air_with_padding() {
        let sr = 10_000u32;
        let mut pcm = vec![0.0_f32; 30_000]; // 3.0s total
        // Speech 1: 0.2s .. 0.8s, Silence: 0.8s .. 1.8s (1.0s), Speech 2: 1.8s .. 2.5s
        for s in &mut pcm[2_000..8_000] {
            *s = 0.4;
        }
        for s in &mut pcm[18_000..25_000] {
            *s = 0.35;
        }
        let plan = detect_non_silent_segments(&pcm, sr, SilenceRemovalConfig { threshold_db: -30.0, min_silence_ms: 400, padding_ms: 50 });
        assert_eq!(plan.keep_segments.len(), 2);
        assert!(plan.removed_silence_sec > 0.7, "expected removed silence > 0.7s: {plan:?}");
        assert!((plan.keep_segments[1].timeline_start_sec - plan.keep_segments[0].duration_sec).abs() < 0.01);
    }

    #[test]
    fn histogram_scene_detector_finds_hard_cut() {
        let dark = vec![20u8; 8 * 8 * 4];
        let bright = vec![235u8; 8 * 8 * 4];
        let frames: Vec<(&[u8], u32, u32)> = vec![(&dark, 8, 8), (&dark, 8, 8), (&dark, 8, 8), (&bright, 8, 8), (&bright, 8, 8)];
        let cuts = detect_histogram_scene_cuts(&frames, 25.0, 0.3, 2);
        assert_eq!(cuts.len(), 1);
        assert_eq!(cuts[0].frame_index, 3);
        assert!((cuts[0].timestamp_sec - 0.12).abs() < 1e-3);
    }

    #[test]
    fn vertical_backdrop_and_highlight_conceal_process_rgba_frames() {
        // 9:16 portrait pure red frame -> 16:9 landscape frame with darkened blurred pillarbars + crisp center
        let mut src_9_16 = vec![0u8; 18 * 32 * 4];
        for px in src_9_16.as_chunks_mut::<4>().0 {
            *px = [220, 40, 60, 255];
        }
        let out_16_9 = render_vertical_backdrop_rgba(
            &src_9_16,
            18,
            32,
            &VerticalBackdropConfig { out_width: 64, out_height: 36, blur_radius: 4, darken: 0.35, edge_vignette: 0.2 },
        );
        assert_eq!(out_16_9.len(), 64 * 36 * 4);
        let center_r = out_16_9[(18 * 64 + 32) * 4];
        let side_r = out_16_9[(18 * 64 + 2) * 4];
        assert_eq!(center_r, 220, "center preserves crisp foreground");
        assert!(side_r > 40 && side_r < 180, "side pillarbar has darkened backdrop fill: {side_r}");

        // Highlight & Conceal Spotlight + keyframe interpolation
        let mut plate = vec![200u8; 32 * 32 * 4];
        let spec = HighlightConcealSpec {
            mode: ConcealMode::Spotlight,
            shape: RegionShape::Ellipse,
            strength: 1.0,
            feather: 0.05,
            outline_color: [255, 200, 0, 255],
            keyframes: vec![
                TrackedRegionKeyframe { time_sec: 0.0, cx: 0.25, cy: 0.5, w: 0.3, h: 0.3 },
                TrackedRegionKeyframe { time_sec: 2.0, cx: 0.75, cy: 0.5, w: 0.3, h: 0.3 },
            ],
        };
        let (ix, iy, _, _) = interpolate_region_at(&spec.keyframes, 1.0);
        assert!((ix - 0.5).abs() < 1e-4 && (iy - 0.5).abs() < 1e-4);
        apply_highlight_conceal_rgba(&mut plate, 32, 32, &spec, 1.0);
        let center_luma = plate[(16 * 32 + 16) * 4];
        let corner_luma = plate[0];
        assert_eq!(center_luma, 200, "inside spotlight stays bright");
        assert!(corner_luma < 60, "outside spotlight is dimmed: {corner_luma}");

        // Aspect mismatch check
        let notice = detect_aspect_mismatch(1080, 1920, 1920, 1080).expect("9:16 in 16:9 mismatch");
        assert!(notice.is_vertical_in_landscape);
    }

    #[test]
    fn session_montage_silence_beats_scenes_and_preview_cache_mutate_and_undo() {
        let mut s = Session::default();
        s.execute("file.openDemoProject", json!({})).expect("open demo");
        let before = s.project.to_json();

        // 1. Montage Wizard mutates V1 clips, adds transitions + V2 intro/outro graphic titles, and undoes cleanly
        let m_res = s
            .execute("montage.build", json!({"theme": "Cinematic", "introText": "Opening", "outroText": "Credits", "fitToMusic": false}))
            .expect("montage.build");
        assert_eq!(m_res["appliedToTimeline"], true);
        assert!(m_res["titlesAdded"].as_u64().unwrap_or(0) >= 2);
        assert!(s.active_sequence().expect("seq").video_tracks.len() >= 2);
        s.execute("edit.undo", json!({})).expect("undo montage");
        assert_eq!(s.project.to_json(), before);

        // 2. Beat detection with `addMarkers: true` inserts Beat markers onto sequence and undoes cleanly
        let sr = 16_000u32;
        let mut pulse = vec![0.0_f64; (sr as usize) * 4];
        for beat in 0..7 {
            let st = beat * 8_000 + 400;
            for k in 0..200 {
                if st + k < pulse.len() {
                    pulse[st + k] = 0.85;
                }
            }
        }
        let b_res = s.execute("audio.detectBeats", json!({"samples": pulse, "sampleRate": sr, "addMarkers": true})).expect("detectBeats with markers");
        assert!(b_res["markersAdded"].as_u64().unwrap_or(0) >= 5);
        assert!(s.active_sequence().expect("seq").markers.iter().any(|m| m.name.starts_with("Beat ")));
        s.execute("edit.undo", json!({})).expect("undo beats");
        assert_eq!(s.project.to_json(), before);

        // 3. Remove Silence with `applyToTimeline: true` slices & ripple-compacts tracks and undoes cleanly
        let mut speech = vec![0.0_f64; 30_000];
        for v in &mut speech[1_000..8_000] {
            *v = 0.5;
        }
        for v in &mut speech[20_000..28_000] {
            *v = 0.5;
        }
        let orig_dur = s.active_sequence().expect("seq").duration();
        let sil_res = s
            .execute("edit.removeSilence", json!({"samples": speech, "sampleRate": 10_000, "thresholdDb": -30.0, "minSilenceMs": 400, "applyToTimeline": true}))
            .expect("removeSilence on timeline");
        assert_eq!(sil_res["appliedToTimeline"], true);
        assert!(s.active_sequence().expect("seq").duration() < orig_dur);
        s.execute("edit.undo", json!({})).expect("undo silence removal");
        assert_eq!(s.project.to_json(), before);

        // 4. Scene detection on live rendered demo sequence + Clear Preview Cache
        let sc_res = s.execute("clip.detectScenes", json!({"threshold": 0.25, "minSceneFrames": 2, "splitClips": true})).expect("detectScenes");
        assert!(sc_res.get("count").is_some());
        if sc_res["markersAdded"].as_u64().unwrap_or(0) > 0 || sc_res["splitsApplied"].as_u64().unwrap_or(0) > 0 {
            s.execute("edit.undo", json!({})).expect("undo scene cuts");
        }
        let cache_res = s.execute("movavi.clearPreviewCache", json!({})).expect("clearPreviewCache");
        assert!(cache_res.get("deletedFiles").is_some());
    }

    fn build_stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for &(name, data) in entries {
            let nb = name.as_bytes();
            let sz = data.len() as u32;
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes()); // local file header sig
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&0u16.to_le_bytes()); // method = 0 (stored)
            out.extend_from_slice(&0u16.to_le_bytes()); // mtime
            out.extend_from_slice(&0u16.to_le_bytes()); // mdate
            out.extend_from_slice(&0u32.to_le_bytes()); // crc32 (unchecked on stored)
            out.extend_from_slice(&sz.to_le_bytes()); // comp_sz
            out.extend_from_slice(&sz.to_le_bytes()); // uncomp_sz
            out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra_len
            out.extend_from_slice(nb);
            out.extend_from_slice(data);
        }
        out
    }

    #[test]
    fn imports_mpack_zip_into_bin_with_source_graphics_and_opens_mepx_via_file_open() {
        use filmcraft_project::gtemplate::base64_encode;

        let mut s = Session::default();
        s.execute("file.openDemoProject", json!({})).expect("open demo");
        let before = s.project.to_json();

        let cfg = json!({
            "id": "com.movavi.pack.cinema27",
            "title": "Cinema Pack 27",
            "vendor": "Movavi Effects Store",
            "titles": [
                { "id": "t_hero", "title": "Cinema Opener", "path": "titles/opener.json" }
            ],
            "callouts": [
                { "id": "c_pin", "title": "Location Pin", "path": "callouts/pin.json" }
            ],
            "luts": [
                { "id": "l_warm", "title": "Cinema Warm", "path": "luts/cinema_warm.cube" }
            ]
        });
        let cfg_bytes = serde_json::to_vec(&cfg).expect("cfg json");
        let cube_bytes = b"TITLE \"Cinema Warm\"\nLUT_3D_SIZE 2\n0 0 0\n1 1 1\n";
        let mpack_zip = build_stored_zip(&[("config_V4/config.json", &cfg_bytes), ("luts/cinema_warm.cube", cube_bytes)]);
        let b64 = base64_encode(&mpack_zip);

        let inspect_res = s.execute("movavi.inspectPack", json!({"base64": b64})).expect("inspect .mpack zip");
        assert_eq!(inspect_res["archiveEntries"], 2);
        assert_eq!(inspect_res["title"], "Cinema Pack 27");

        let imp_res = s.execute("movavi.importPack", json!({"base64": b64})).expect("import .mpack zip");
        assert_eq!(imp_res["packId"], "com.movavi.pack.cinema27");
        assert_eq!(imp_res["graphicsCreated"], 2);
        assert_eq!(imp_res["lutsFound"], 1);
        let bin_id = filmcraft_project::BinId(imp_res["bin"].as_u64().expect("bin id"));
        let bin = s.project.root.find_bin(bin_id).expect("created Movavi Pack bin");
        assert_eq!(bin.name, "Movavi Pack: Cinema Pack 27");
        assert_eq!(bin.children.len(), 2);

        s.execute("edit.undo", json!({})).expect("undo mpack import");
        assert_eq!(s.project.to_json(), before);

        // Direct `file.open` on a `.mepx` timeline document
        let tmp_mepx = std::env::temp_dir().join(format!("filmcraft_open_test_{}.mepx", std::process::id()));
        let mepx_doc = json!({
            "format": "mepx",
            "project": { "title": "Direct Open MEPX", "resolution": { "width": 1920, "height": 1080 }, "fps": 30.0 },
            "timeline": { "tracks": [{ "type": "title", "name": "Titles", "clips": [{ "type": "title", "start": 0.0, "duration": 2.0, "text": "Hello Movavi" }] }] }
        });
        std::fs::write(&tmp_mepx, serde_json::to_vec(&mepx_doc).expect("mepx bytes")).expect("write tmp mepx");
        let tmp_str = tmp_mepx.to_string_lossy().into_owned();
        let open_res = s.execute("file.open", json!({"path": tmp_str})).expect("file.open on .mepx");
        let _ = std::fs::remove_file(&tmp_mepx);
        assert_eq!(open_res["imported"]["format"], "Movavi Project");
        assert!(s.active_sequence().is_some());
    }
}
