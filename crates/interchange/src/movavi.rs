//! Clean-room Movavi Video Editor `.mepx` / `.mepj` / `.mepb` project importer & exporter, and
//! Movavi Effect Store `.mpack` (`Package::InApp` `config.json`) manifest parser.
//!
//! Supports:
//! - JSON `.mepx` / `.mepj` timelines (optional RFC 1952 gzip compression via [`crate::prproj`])
//! - XML `.mepx` / `.mepb` timelines (`<MovaviProject>` / `<MepxProject>`)
//! - Video, audio, and title/callout tracks, media clips with source path & trim in/out & timeline
//!   placement, transitions, text overlays/callouts, Movavi signature effects (`EffectFixVertVideo`,
//!   `EffectBokehBlur`, `EffectCensored`, `EffectCameraShake`, …), and audio volume/fade keyframes
//! - `.mpack` / `Package::InApp` `config.json` effect pack manifests (`inspect_movavi_pack_json`)
//!   mapping Movavi Store categories (`Titles`, `Transitions`, `Stickers`, `Callouts`, `LUTs`,
//!   `Overlays`, `IntroOutro`, `Backgrounds`) into FilmCraft's effect & asset catalog.

use std::collections::{BTreeMap, BTreeSet};

use filmcraft_geom::Vec2;
use filmcraft_project::graphic::{ensure_layer_uids, new_shape_layer, new_text_layer};
use filmcraft_project::{
    ItemId, ItemKind, Keyframe, Label, Param, ParamValue, Project, Sequence, TrackItem, TrackKind, Transition, TransitionAlign, TransitionId, find_effect,
};
use filmcraft_time::{FrameRate, Tick};
use roxmltree::Node;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::common::{
    Builder, MediaSpec, db_to_gain, empty_sequence, file_name, file_stem, gain_to_db, item_path, kind_from_ext, rate_from_f64, resolve_path, set_param,
    settings_for, standard_effects, transition_effect, transition_name,
};
use crate::xml::{child, elements, parse as parse_xml};
use crate::{Error, ExportOptions, ImportOptions, Imported, Report, Result};

const MOVAVI_FMT: &str = "Movavi project";
const MAX_PACK_ITEMS: usize = 4096;

fn parse_err(msg: impl Into<String>) -> Error {
    Error::Parse { format: MOVAVI_FMT, message: msg.into() }
}

/// Whether `bytes` (with optional file `extension`) looks like a Movavi `.mepx` / `.mepj` / `.mepb` project.
pub fn is_movavi_project(bytes: &[u8], extension: Option<&str>) -> bool {
    if let Some(ext) = extension {
        let clean = ext.trim_start_matches('.').to_ascii_lowercase();
        if matches!(clean.as_str(), "mepx" | "mepj" | "mepb") {
            return true;
        }
    }
    let decoded = if crate::prproj::is_gzip(bytes) {
        crate::prproj::maybe_decompress(bytes).unwrap_or_default()
    } else {
        String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]).into_owned()
    };
    let head = decoded.trim_start_matches('\u{feff}').trim_start();
    if head.starts_with('<') {
        head.contains("<MovaviProject") || head.contains("<MepxProject") || head.contains("<MovaviVideoEditor")
    } else if head.starts_with('{') {
        (head.contains("\"mepx\"") || head.contains("\"movavi\"") || head.contains("\"Movavi\""))
            && (head.contains("\"tracks\"") || head.contains("\"timeline\""))
    } else {
        false
    }
}

/// Import a Movavi `.mepx` / `.mepj` / `.mepb` timeline document (JSON or XML, plain or gzipped).
pub fn import(bytes: &[u8], opts: &ImportOptions) -> Result<(Imported, Report)> {
    let text = if crate::prproj::is_gzip(bytes) || bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        crate::prproj::maybe_decompress(bytes)?
    } else {
        let stripped = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        match std::str::from_utf8(stripped) {
            Ok(s) => s.to_string(),
            Err(_) => stripped.iter().map(|&c| c as char).collect(),
        }
    };
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err(Error::Empty);
    }
    let mut report = Report::default();
    let mut imported = if trimmed.starts_with('<') {
        import_xml(trimmed, opts, &mut report)?
    } else if trimmed.starts_with('{') {
        import_json(trimmed, opts, &mut report)?
    } else {
        return Err(parse_err("expected JSON or XML Movavi project document"));
    };
    crate::bound_start_timecodes(&mut imported, &mut report);
    Ok((imported, report))
}

// ---------------------------------------------------------------------------------------------
// JSON `.mepx` / `.mepj` Importer
// ---------------------------------------------------------------------------------------------

struct SeqSpec {
    title: String,
    width: u32,
    height: u32,
    rate: FrameRate,
}

fn read_seq_spec(root: &Value, opts: &ImportOptions) -> SeqSpec {
    let meta = root.get("project").or_else(|| root.get("settings")).or_else(|| root.get("timeline")).unwrap_or(root);
    let res = meta.get("resolution").unwrap_or(meta);
    let width = u32_field(res, &["width", "frameWidth"]).or_else(|| u32_field(root, &["width", "frameWidth"])).unwrap_or(1920).clamp(16, 16384);
    let height = u32_field(res, &["height", "frameHeight"]).or_else(|| u32_field(root, &["height", "frameHeight"])).unwrap_or(1080).clamp(16, 16384);
    let fps = f64_field(meta, &["fps", "frameRate", "rate"]).or_else(|| f64_field(root, &["fps", "frameRate", "rate"])).unwrap_or(30.0);
    let rate = rate_from_f64(fps);
    let title = str_field(meta, &["title", "name"])
        .or_else(|| str_field(root, &["title", "name"]))
        .or_else(|| opts.name.clone())
        .unwrap_or_else(|| "Movavi Project".to_string());
    SeqSpec { title, width, height, rate }
}

fn import_json(text: &str, opts: &ImportOptions, report: &mut Report) -> Result<Imported> {
    let root: Value = serde_json::from_str(text).map_err(|e| parse_err(e.to_string()))?;
    let spec = read_seq_spec(&root, opts);
    let mut b = Builder::new(&spec.title);
    let media_map = collect_json_media_table(&root, opts, &spec, &mut b);

    let settings = settings_for(spec.rate, spec.width, spec.height, false);
    let seq_id = b.reserve_sequence(&spec.title, settings.clone(), None);
    b.top.push(seq_id);
    let mut seq = empty_sequence(settings);

    let timeline = root.get("timeline").unwrap_or(&root);
    let mut any_tracks = false;
    if let Some(tracks) = timeline.get("tracks").or_else(|| root.get("tracks")).and_then(Value::as_array) {
        any_tracks = true;
        for tr in tracks.iter().take(crate::common::MAX_IMPORTED_TRACKS) {
            let tkind = str_field(tr, &["type", "kind", "trackType"]).unwrap_or_else(|| "video".into());
            import_json_track(tr, &tkind, opts, &spec, &media_map, &mut b, &mut seq, report);
        }
    }
    for (key, tkind) in [("videoTracks", "video"), ("overlayTracks", "overlay"), ("titleTracks", "title"), ("audioTracks", "audio")] {
        if let Some(arr) = timeline.get(key).or_else(|| root.get(key)).and_then(Value::as_array) {
            any_tracks = true;
            for tr in arr.iter().take(crate::common::MAX_IMPORTED_TRACKS) {
                import_json_track(tr, tkind, opts, &spec, &media_map, &mut b, &mut seq, report);
            }
        }
    }
    if !any_tracks {
        let _ = b.ensure_tracks(&mut seq, TrackKind::Video, 1);
        let _ = b.ensure_tracks(&mut seq, TrackKind::Audio, 1);
    }

    b.put_sequence(seq_id, seq);
    Ok(b.finish())
}

fn collect_json_media_table(root: &Value, opts: &ImportOptions, spec: &SeqSpec, b: &mut Builder) -> BTreeMap<String, String> {
    let mut id_to_path = BTreeMap::new();
    for key in ["media", "resources", "files", "sources"] {
        let Some(arr) = root.get(key).and_then(Value::as_array) else { continue };
        for entry in arr.iter().take(4096) {
            let Some(raw_path) = str_field(entry, &["path", "filePath", "source", "url", "file"]) else { continue };
            let resolved = resolve_path(&raw_path, opts.base_dir.as_deref());
            let name = str_field(entry, &["name", "title"]).unwrap_or_else(|| file_name(&resolved).to_string());
            let dur = f64_field(entry, &["duration", "durationSec", "length"]).map(|s| Tick::from_seconds_f64(s.max(0.0)));
            let mkind = kind_from_ext(&resolved);
            let mspec = MediaSpec {
                duration: dur,
                video: (mkind != filmcraft_media::MediaKind::AudioOnly).then_some((spec.width, spec.height, spec.rate)),
                audio: Some((48_000, 2)),
                start_tc: None,
                kind: Some(mkind),
            };
            let _ = b.file_media(&resolved, &name, &resolved, &mspec, None);
            if let Some(id) = str_field(entry, &["id", "mediaId", "resourceId"]) {
                id_to_path.insert(id, resolved);
            } else if let Some(num_id) = entry.get("id").and_then(Value::as_u64) {
                id_to_path.insert(num_id.to_string(), resolved);
            }
        }
    }
    id_to_path
}

#[allow(clippy::too_many_arguments)]
fn import_json_track(
    tr: &Value,
    track_type: &str,
    opts: &ImportOptions,
    spec: &SeqSpec,
    media_map: &BTreeMap<String, String>,
    b: &mut Builder,
    seq: &mut Sequence,
    report: &mut Report,
) {
    let lower = track_type.to_ascii_lowercase();
    let is_audio = lower.contains("audio") || lower.contains("music") || lower.contains("voice");
    let is_title_track = lower.contains("title") || lower.contains("text") || lower.contains("caption") || lower.contains("callout");
    let kind = if is_audio { TrackKind::Audio } else { TrackKind::Video };

    let cur_count = seq.tracks(kind).len();
    if !b.ensure_tracks(seq, kind, cur_count + 1) {
        return;
    }
    let track_idx = cur_count;
    if let Some(tname) = str_field(tr, &["name", "title"])
        && !tname.is_empty()
    {
        seq.tracks_mut(kind)[track_idx].name = tname;
    }
    if let Some(muted) = tr.get("muted").and_then(Value::as_bool) {
        seq.tracks_mut(kind)[track_idx].muted = muted;
        if kind == TrackKind::Video && muted {
            seq.tracks_mut(kind)[track_idx].enabled = false;
        }
    }

    let clips = tr.get("clips").or_else(|| tr.get("items")).or_else(|| tr.get("segments")).and_then(Value::as_array);
    let mut placed_clips: Vec<(filmcraft_project::ClipId, Option<(String, Tick)>)> = Vec::new();
    let mut cursor = Tick::ZERO;

    if let Some(arr) = clips {
        for clip_val in arr.iter().take(4096) {
            if let Some((cid, end_tick, inline_tr)) = import_json_clip(clip_val, kind, is_title_track, cursor, opts, spec, media_map, b, seq, track_idx, report)
            {
                cursor = end_tick;
                placed_clips.push((cid, inline_tr));
            }
        }
    }

    // Wire inline clip `transitionIn` / `transition` between consecutive clips on this track
    for idx in 0..placed_clips.len() {
        if let Some((ref tr_name, tr_dur)) = placed_clips[idx].1
            && tr_dur > Tick::ZERO
        {
            let to_id = placed_clips[idx].0;
            let from_id = idx.checked_sub(1).map(|prev| placed_clips[prev].0);
            add_movavi_transition(seq, kind, track_idx, from_id, Some(to_id), tr_name, tr_dur, b, report);
        }
    }

    // Explicit track-level `transitions` list
    if let Some(tr_arr) = tr.get("transitions").and_then(Value::as_array) {
        for tv in tr_arr.iter().take(1024) {
            let name = str_field(tv, &["type", "name", "id", "preset"]).unwrap_or_else(|| "CrossDissolve".into());
            let dur_s = f64_field(tv, &["duration", "durationSec", "length"]).unwrap_or(0.5).clamp(0.04, 30.0);
            let dur = Tick::from_seconds_f64(dur_s);
            let pos_opt = f64_field(tv, &["position", "start", "time"]).map(|s| Tick::from_seconds_f64(s.max(0.0)));
            attach_explicit_transition(seq, kind, track_idx, &name, dur, pos_opt, b, report);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn import_json_clip(
    cv: &Value,
    kind: TrackKind,
    is_title_track: bool,
    cursor: Tick,
    opts: &ImportOptions,
    spec: &SeqSpec,
    media_map: &BTreeMap<String, String>,
    b: &mut Builder,
    seq: &mut Sequence,
    track_idx: usize,
    report: &mut Report,
) -> Option<(filmcraft_project::ClipId, Tick, Option<(String, Tick)>)> {
    let start = read_tick_seconds_or_ms(cv, &["start", "position", "timelineStart", "timelinePos"], &["startMs", "positionMs"]).unwrap_or(cursor);
    let trim_in = read_tick_seconds_or_ms(cv, &["in", "trimIn", "sourceIn", "trimStart"], &["inMs", "trimInMs"]).unwrap_or(Tick::ZERO);
    let trim_out = read_tick_seconds_or_ms(cv, &["out", "trimOut", "sourceOut", "trimEnd"], &["outMs", "trimOutMs"]);
    let speed = f64_field(cv, &["speed", "playbackRate"]).filter(|&s| s.is_finite() && s > 0.01 && s <= 100.0).unwrap_or(1.0);
    let explicit_dur = read_tick_seconds_or_ms(cv, &["duration", "durationSec", "length"], &["durationMs", "lengthMs"]);
    let duration = explicit_dur
        .or_else(|| trim_out.filter(|&o| o > trim_in).map(|o| Tick(((o.0 - trim_in.0) as f64 / speed).round() as i64)))
        .unwrap_or_else(|| Tick::from_seconds_f64(4.0))
        .max(spec.rate.frame_duration());

    let text_overlay = cv.get("text").or_else(|| cv.get("titleText")).or_else(|| cv.get("callout"));
    let is_graphic = kind == TrackKind::Video
        && (is_title_track
            || text_overlay.is_some()
            || str_field(cv, &["type", "clipType"]).is_some_and(|t| matches!(t.to_ascii_lowercase().as_str(), "title" | "text" | "callout" | "sticker")));

    let mut ti = if is_graphic {
        build_graphic_clip_item(cv, start, duration, spec, b)
    } else {
        let raw_ref = str_field(cv, &["source", "path", "filePath", "url", "file"])
            .or_else(|| str_field(cv, &["mediaId", "resourceId"]).and_then(|id| media_map.get(&id).cloned()))
            .or_else(|| cv.get("mediaId").and_then(Value::as_u64).and_then(|id| media_map.get(&id.to_string()).cloned()))?;
        let resolved = resolve_path(&raw_ref, opts.base_dir.as_deref());
        let name = str_field(cv, &["name", "title"]).unwrap_or_else(|| file_stem(&resolved).to_string());
        let mkind = if kind == TrackKind::Audio { filmcraft_media::MediaKind::AudioOnly } else { kind_from_ext(&resolved) };
        let mspec = MediaSpec {
            duration: Some(trim_in + Tick(((duration.0 as f64) * speed).round() as i64)),
            video: (kind == TrackKind::Video).then_some((spec.width, spec.height, spec.rate)),
            audio: Some((48_000, 2)),
            start_tc: None,
            kind: Some(mkind),
        };
        let item_id = b.file_media(&resolved, file_name(&resolved), &resolved, &mspec, None);
        let mut item = b.clip(item_id, kind, &name, start, duration, trim_in);
        item.speed = speed;
        item.scale_to_frame = cv.get("scaleToFrame").and_then(Value::as_bool).unwrap_or(true);
        item
    };

    apply_json_clip_audio(&mut ti, cv, kind);
    apply_json_clip_effects(&mut ti, cv, report);

    let inline_tr = parse_inline_transition(cv);
    let cid = ti.id;
    let end_tick = ti.end();
    if track_idx < seq.tracks(kind).len() {
        let overlaps = seq.tracks(kind)[track_idx].items.iter().any(|o| o.start < ti.end() && ti.start < o.end());
        if overlaps {
            let _ = b.place(seq, kind, track_idx, ti);
        } else {
            seq.tracks_mut(kind)[track_idx].items.push(ti);
            seq.tracks_mut(kind)[track_idx].sort();
        }
    }
    Some((cid, end_tick, inline_tr))
}

fn build_graphic_clip_item(cv: &Value, start: Tick, duration: Tick, spec: &SeqSpec, b: &mut Builder) -> TrackItem {
    let caption = extract_caption_string(cv);
    let name = str_field(cv, &["name", "title"]).unwrap_or_else(|| {
        let line = caption.lines().next().unwrap_or("Title").trim();
        if line.is_empty() { "Title".to_string() } else { line.chars().take(32).collect() }
    });
    let gfx_id = b.p.add_item(&name, Label::Lavender, ItemKind::Graphic { width: spec.width, height: spec.height, rate: spec.rate }, None);
    let mut ti = b.clip(gfx_id, TrackKind::Video, &name, start, duration, Tick::ZERO);

    let font_size = f64_field(cv, &["fontSize", "size"]).unwrap_or(f64::from(spec.height) * 0.06).clamp(8.0, 400.0);
    let nx = f64_field(cv, &["x", "posX"]).unwrap_or(0.5);
    let ny = f64_field(cv, &["y", "posY"]).unwrap_or(0.82);
    let px = if (0.0..=1.0).contains(&nx) { nx * f64::from(spec.width) } else { nx };
    let py = if (0.0..=1.0).contains(&ny) { ny * f64::from(spec.height) } else { ny };

    let is_callout = cv.get("callout").is_some()
        || cv.get("backgroundBox").and_then(Value::as_bool).unwrap_or(false)
        || str_field(cv, &["type", "clipType", "style"]).is_some_and(|s| s.to_ascii_lowercase().contains("callout"));

    let mut layers = Vec::new();
    if is_callout {
        let box_w = (caption.chars().count().max(6) as f64 * font_size * 0.62).min(f64::from(spec.width) * 0.9);
        let box_h = font_size * 1.8;
        let mut bg = new_shape_layer(0, Vec2::new(px, py), Vec2::new(box_w, box_h), Vec::new());
        bg.params.insert("fill_color".into(), Param::new(ParamValue::Color([0.08, 0.10, 0.14, 0.85])));
        layers.push(bg);
    }
    let mut txt = new_text_layer(&caption, Vec2::new(px, py), font_size);
    txt.params.insert("align".into(), Param::new(ParamValue::Choice(1))); // Center
    layers.push(txt);
    ensure_layer_uids(&mut layers);

    let insert_at = ti.effects.iter().position(|ef| ef.def().is_some_and(|d| d.intrinsic)).unwrap_or(ti.effects.len());
    for (offset, layer) in layers.into_iter().enumerate() {
        ti.effects.insert(insert_at + offset, layer);
    }
    ti
}

fn extract_caption_string(cv: &Value) -> String {
    if let Some(t) = cv.get("text") {
        if let Some(s) = t.as_str() {
            return s.to_string();
        }
        if let Some(s) = str_field(t, &["content", "value", "text", "caption"]) {
            return s;
        }
    }
    if let Some(c) = cv.get("callout") {
        if let Some(s) = c.as_str() {
            return s.to_string();
        }
        if let Some(s) = str_field(c, &["text", "label", "title"]) {
            return s;
        }
    }
    str_field(cv, &["titleText", "caption", "name"]).unwrap_or_else(|| "Title".into())
}

fn apply_json_clip_audio(ti: &mut TrackItem, cv: &Value, kind: TrackKind) {
    if let Some(db) = f64_field(cv, &["gainDb", "volumeDb"]) {
        ti.gain_db = db.clamp(-96.0, 24.0);
    } else if let Some(vol) = f64_field(cv, &["volume", "gain"]) {
        let linear = if vol > 4.0 { vol / 100.0 } else { vol.max(0.0) };
        ti.gain_db = gain_to_db(linear).clamp(-96.0, 24.0);
    }
    if kind != TrackKind::Audio {
        return;
    }

    let mut kfs: Vec<Keyframe> = Vec::new();
    if let Some(arr) = cv.get("volumeKeyframes").or_else(|| cv.get("keyframes")).and_then(Value::as_array) {
        for kv in arr.iter().take(512) {
            let Some(t_tick) = read_tick_seconds_or_ms(kv, &["time", "t", "offset"], &["timeMs", "offsetMs"]) else { continue };
            let db = if let Some(d) = f64_field(kv, &["db", "gainDb", "levelDb"]) {
                d.clamp(-96.0, 24.0)
            } else if let Some(v) = f64_field(kv, &["value", "volume", "gain"]) {
                gain_to_db(v.max(0.0)).clamp(-96.0, 24.0)
            } else {
                0.0
            };
            kfs.push(Keyframe::new(t_tick.clamp(Tick::ZERO, ti.duration), ParamValue::Float(db)));
        }
    } else {
        let fade_in = read_tick_seconds_or_ms(cv, &["fadeIn", "fadeInSec"], &["fadeInMs"]).unwrap_or(Tick::ZERO);
        let fade_out = read_tick_seconds_or_ms(cv, &["fadeOut", "fadeOutSec"], &["fadeOutMs"]).unwrap_or(Tick::ZERO);
        if fade_in > Tick::ZERO || fade_out > Tick::ZERO {
            if fade_in > Tick::ZERO {
                kfs.push(Keyframe::new(Tick::ZERO, ParamValue::Float(-60.0)));
                kfs.push(Keyframe::new(fade_in.min(ti.duration), ParamValue::Float(0.0)));
            }
            if fade_out > Tick::ZERO && ti.duration > fade_out {
                kfs.push(Keyframe::new(ti.duration - fade_out, ParamValue::Float(0.0)));
                kfs.push(Keyframe::new(ti.duration, ParamValue::Float(-60.0)));
            }
        }
    }
    if !kfs.is_empty() {
        kfs.sort_by_key(|k| k.time);
        kfs.dedup_by_key(|k| k.time);
        set_param(ti, "volume", "level", Param { value: ParamValue::Float(0.0), keyframes: kfs });
    }
}

fn apply_json_clip_effects(ti: &mut TrackItem, cv: &Value, report: &mut Report) {
    let Some(arr) = cv.get("effects").or_else(|| cv.get("filters")).and_then(Value::as_array) else {
        return;
    };
    for ev in arr.iter().take(128) {
        let raw_id = if let Some(s) = ev.as_str() { s.to_string() } else { str_field(ev, &["id", "effectId", "type", "name"]).unwrap_or_default() };
        if raw_id.is_empty() {
            continue;
        }
        let strength = f64_field(ev, &["intensity", "amount", "strength", "value", "radius"]).unwrap_or(0.5);
        apply_mapped_movavi_effect(ti, &raw_id, strength, report);
    }
}

fn apply_mapped_movavi_effect(ti: &mut TrackItem, raw_id: &str, strength: f64, report: &mut Report) {
    let norm = raw_id.trim().to_ascii_lowercase();
    let s01 = if strength > 1.5 { (strength / 100.0).clamp(0.0, 1.0) } else { strength.clamp(0.0, 1.0) };
    let insert_fx = |ti: &mut TrackItem, fx_id: &str, params: &[(&str, ParamValue)]| -> bool {
        let Some(def) = find_effect(fx_id) else { return false };
        let mut inst = def.instance();
        for (k, v) in params {
            inst.params.insert((*k).to_string(), Param::new(v.clone()));
        }
        let pos = ti.effects.iter().position(|e| e.def().is_some_and(|d| d.intrinsic)).unwrap_or(ti.effects.len());
        ti.effects.insert(pos, inst);
        true
    };

    if norm.contains("fixvertvideo") || norm.contains("vertical") {
        ti.scale_to_frame = true;
        let _ = insert_fx(ti, "gaussian_blur", &[("blurriness", ParamValue::Float(24.0 * s01.max(0.25)))]);
        report.info(format!("Movavi `{raw_id}` mapped to Vertical Backdrop Fit + Gaussian Blur"));
    } else if norm.contains("bokeh") || norm.contains("blur") || norm.contains("tiltshift") {
        let radius = if strength > 1.5 { strength.clamp(1.0, 120.0) } else { (s01 * 32.0).max(2.0) };
        let _ = insert_fx(ti, "gaussian_blur", &[("blurriness", ParamValue::Float(radius))]);
    } else if norm.contains("censored") || norm.contains("mosaic") || norm.contains("pixelate") {
        let blocks = (8.0 + (1.0 - s01) * 32.0).round().clamp(4.0, 64.0);
        let _ = insert_fx(ti, "mosaic", &[("horizontal_blocks", ParamValue::Float(blocks)), ("vertical_blocks", ParamValue::Float(blocks))]);
    } else if norm.contains("camerashake") || norm.contains("shake") || norm.contains("motionblur") {
        let len = (4.0 + s01 * 18.0).clamp(1.0, 64.0);
        let _ = insert_fx(ti, "directional_blur", &[("blur_length", ParamValue::Float(len)), ("direction", ParamValue::Float(15.0))]);
    } else if norm.contains("vignette") {
        let _ = insert_fx(ti, "lumetri", &[("vignette_amount", ParamValue::Float(-2.5 * s01.max(0.2)))]);
    } else if norm.contains("chromakey") || norm.contains("greenscreen") {
        let _ = insert_fx(ti, "ultra_key", &[]);
    } else if norm.contains("lut") || norm.contains("color") || norm.contains("contrast") || norm.contains("sepia") || norm.contains("retro") {
        let _ = insert_fx(ti, "lumetri", &[("contrast", ParamValue::Float(20.0 * s01)), ("saturation", ParamValue::Float(100.0 + 20.0 * s01))]);
    } else if find_effect(raw_id.trim()).is_some() {
        let _ = insert_fx(ti, raw_id.trim(), &[]);
    } else {
        report.warn(format!("Movavi effect `{raw_id}` has no direct equivalent and was skipped"));
    }
}

fn parse_inline_transition(cv: &Value) -> Option<(String, Tick)> {
    let tv = cv.get("transitionIn").or_else(|| cv.get("transition"))?;
    if let Some(s) = tv.as_str() {
        return Some((s.to_string(), Tick::from_seconds_f64(0.5)));
    }
    let name = str_field(tv, &["type", "name", "id", "preset"]).unwrap_or_else(|| "CrossDissolve".into());
    let dur = read_tick_seconds_or_ms(tv, &["duration", "durationSec", "length"], &["durationMs"]).unwrap_or_else(|| Tick::from_seconds_f64(0.5));
    Some((name, dur))
}

#[allow(clippy::too_many_arguments)]
fn add_movavi_transition(
    seq: &mut Sequence,
    kind: TrackKind,
    track_idx: usize,
    from: Option<filmcraft_project::ClipId>,
    to: Option<filmcraft_project::ClipId>,
    raw_name: &str,
    dur: Tick,
    b: &mut Builder,
    report: &mut Report,
) {
    let mapped_name = normalize_movavi_transition_name(raw_name);
    let effect = transition_effect(&mapped_name, kind == TrackKind::Audio, report);
    let Some(track) = seq.tracks_mut(kind).get_mut(track_idx) else { return };
    let cut = to.and_then(|id| track.item(id).map(|i| i.start)).or_else(|| from.and_then(|id| track.item(id).map(|i| i.end()))).unwrap_or(Tick::ZERO);
    let half = Tick(dur.0 / 2);
    let start = if from.is_some() && cut >= half { cut - half } else { cut };
    let align = if from.is_some() { TransitionAlign::CenterAtCut } else { TransitionAlign::StartAtCut };
    track.transitions.push(Transition { id: TransitionId(b.alloc()), from, to, start, duration: dur, align, effect, reverse: false });
}

#[allow(clippy::too_many_arguments)]
fn attach_explicit_transition(
    seq: &mut Sequence,
    kind: TrackKind,
    track_idx: usize,
    raw_name: &str,
    dur: Tick,
    pos_opt: Option<Tick>,
    b: &mut Builder,
    report: &mut Report,
) {
    let (from_id, to_id) = {
        let Some(track) = seq.tracks(kind).get(track_idx) else { return };
        if track.items.is_empty() {
            return;
        }
        if let Some(pos) = pos_opt {
            let incoming = track.items.iter().enumerate().min_by_key(|(_, it)| (it.start.0 - pos.0).abs());
            match incoming {
                Some((idx, it)) => (idx.checked_sub(1).map(|p| track.items[p].id), Some(it.id)),
                None => return,
            }
        } else if track.items.len() >= 2 {
            (Some(track.items[0].id), Some(track.items[1].id))
        } else {
            (None, Some(track.items[0].id))
        }
    };
    add_movavi_transition(seq, kind, track_idx, from_id, to_id, raw_name, dur, b, report);
}

fn normalize_movavi_transition_name(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.contains("cross") || lower.contains("dissolve") || lower.contains("fadein") || lower == "fade" {
        "Cross Dissolve".into()
    } else if lower.contains("black") || lower.contains("dip") || lower.contains("fadetoblack") {
        "Dip to color dissolve".into()
    } else if lower.contains("wipe") || lower.contains("split") {
        "Wipe".into()
    } else {
        raw.trim().to_string()
    }
}

// ---------------------------------------------------------------------------------------------
// XML `.mepx` / `.mepb` Importer
// ---------------------------------------------------------------------------------------------

fn import_xml(xml_text: &str, opts: &ImportOptions, report: &mut Report) -> Result<Imported> {
    let doc = parse_xml(xml_text).map_err(parse_err)?;
    let root = doc.root_element();
    let settings_node = child(root, "Settings").or_else(|| child(root, "ProjectSettings")).unwrap_or(root);
    let width = xml_u32(settings_node, "width").or_else(|| xml_u32(root, "width")).unwrap_or(1920).clamp(16, 16384);
    let height = xml_u32(settings_node, "height").or_else(|| xml_u32(root, "height")).unwrap_or(1080).clamp(16, 16384);
    let fps = xml_f64(settings_node, "fps").or_else(|| xml_f64(root, "fps")).unwrap_or(30.0);
    let rate = rate_from_f64(fps);
    let title =
        root.attribute("title").or_else(|| root.attribute("name")).map(str::to_string).or_else(|| opts.name.clone()).unwrap_or_else(|| "Movavi Project".into());

    let spec = SeqSpec { title: title.clone(), width, height, rate };
    let mut b = Builder::new(&title);
    let settings = settings_for(rate, width, height, false);
    let seq_id = b.reserve_sequence(&title, settings.clone(), None);
    b.top.push(seq_id);
    let mut seq = empty_sequence(settings);

    let tracks_parent = child(root, "Tracks").or_else(|| child(root, "Timeline")).unwrap_or(root);
    for tr_node in elements(tracks_parent).filter(|n| n.tag_name().name().eq_ignore_ascii_case("track")).take(crate::common::MAX_IMPORTED_TRACKS) {
        import_xml_track(tr_node, opts, &spec, &mut b, &mut seq, report);
    }
    if seq.video_tracks.is_empty() && seq.audio_tracks.is_empty() {
        let _ = b.ensure_tracks(&mut seq, TrackKind::Video, 1);
        let _ = b.ensure_tracks(&mut seq, TrackKind::Audio, 1);
    }
    b.put_sequence(seq_id, seq);
    Ok(b.finish())
}

fn import_xml_track(tr_node: Node<'_, '_>, opts: &ImportOptions, spec: &SeqSpec, b: &mut Builder, seq: &mut Sequence, report: &mut Report) {
    let ttype = tr_node.attribute("type").or_else(|| tr_node.attribute("kind")).unwrap_or("video").to_ascii_lowercase();
    let is_audio = ttype.contains("audio");
    let is_title = ttype.contains("title") || ttype.contains("text");
    let kind = if is_audio { TrackKind::Audio } else { TrackKind::Video };

    let track_idx = seq.tracks(kind).len();
    if !b.ensure_tracks(seq, kind, track_idx + 1) {
        return;
    }
    let mut cursor = Tick::ZERO;
    let mut prev_clip: Option<filmcraft_project::ClipId> = None;

    for cnode in elements(tr_node) {
        let tag = cnode.tag_name().name().to_ascii_lowercase();
        if tag == "transition" {
            let name = cnode.attribute("type").or_else(|| cnode.attribute("name")).unwrap_or("CrossDissolve");
            let dur = Tick::from_seconds_f64(xml_f64(cnode, "duration").unwrap_or(0.5).clamp(0.04, 30.0));
            let pos = xml_f64(cnode, "position").or_else(|| xml_f64(cnode, "start")).map(|s| Tick::from_seconds_f64(s.max(0.0)));
            attach_explicit_transition(seq, kind, track_idx, name, dur, pos, b, report);
            continue;
        }
        if tag != "clip" && tag != "title" && tag != "item" {
            continue;
        }
        let start = xml_f64(cnode, "start").or_else(|| xml_f64(cnode, "position")).map_or(cursor, |s| Tick::from_seconds_f64(s.max(0.0)));
        let trim_in = xml_f64(cnode, "in").or_else(|| xml_f64(cnode, "trimIn")).map_or(Tick::ZERO, |s| Tick::from_seconds_f64(s.max(0.0)));
        let dur_s = xml_f64(cnode, "duration").or_else(|| xml_f64(cnode, "out").map(|o| (o - trim_in.seconds()).max(0.04))).unwrap_or(4.0).max(0.04);
        let duration = Tick::from_seconds_f64(dur_s);

        let mut ti = if kind == TrackKind::Video && (is_title || tag == "title" || cnode.attribute("text").is_some()) {
            let text_val = cnode.attribute("text").unwrap_or_else(|| cnode.text().map(str::trim).unwrap_or("Title"));
            build_graphic_clip_item(&json!({ "text": text_val }), start, duration, spec, b)
        } else {
            let Some(src) = cnode.attribute("source").or_else(|| cnode.attribute("path")).or_else(|| cnode.attribute("file")) else { continue };
            let resolved = resolve_path(src, opts.base_dir.as_deref());
            let mkind = if kind == TrackKind::Audio { filmcraft_media::MediaKind::AudioOnly } else { kind_from_ext(&resolved) };
            let mspec = MediaSpec {
                duration: Some(trim_in + duration),
                video: (kind == TrackKind::Video).then_some((spec.width, spec.height, spec.rate)),
                audio: Some((48_000, 2)),
                start_tc: None,
                kind: Some(mkind),
            };
            let item_id = b.file_media(&resolved, file_name(&resolved), &resolved, &mspec, None);
            let mut item = b.clip(item_id, kind, file_stem(&resolved), start, duration, trim_in);
            item.scale_to_frame = true;
            item
        };

        if let Some(vol) = xml_f64(cnode, "volume") {
            ti.gain_db = gain_to_db(vol.max(0.0)).clamp(-96.0, 24.0);
        }
        for sub in elements(cnode) {
            if sub.tag_name().name().eq_ignore_ascii_case("effect")
                && let Some(eid) = sub.attribute("id").or_else(|| sub.attribute("name"))
            {
                let strength = xml_f64(sub, "intensity").or_else(|| xml_f64(sub, "amount")).unwrap_or(0.5);
                apply_mapped_movavi_effect(&mut ti, eid, strength, report);
            }
        }
        let tr_in = cnode.attribute("transitionIn").map(str::to_string);
        let cid = ti.id;
        cursor = ti.end();
        seq.tracks_mut(kind)[track_idx].items.push(ti);
        seq.tracks_mut(kind)[track_idx].sort();

        if let Some(tr_name) = tr_in {
            let tr_dur = Tick::from_seconds_f64(xml_f64(cnode, "transitionDuration").unwrap_or(0.5).max(0.04));
            add_movavi_transition(seq, kind, track_idx, prev_clip, Some(cid), &tr_name, tr_dur, b, report);
        }
        prev_clip = Some(cid);
    }
}

// ---------------------------------------------------------------------------------------------
// Clean-Room `.mepx` JSON Exporter
// ---------------------------------------------------------------------------------------------

/// Export a sequence of `project` as a clean-room Movavi `.mepx` JSON document.
pub fn export(project: &Project, sequence: Option<ItemId>, opts: &ExportOptions) -> Result<(Vec<u8>, Report)> {
    let seq_id = sequence.or_else(|| project.sequences().next().map(|i| i.id)).ok_or(Error::Empty)?;
    let seq = project.sequence(seq_id).ok_or(Error::NoSequence(seq_id))?;
    let report = Report::default();
    let title = opts.name.clone().or_else(|| project.item(seq_id).map(|i| i.name.clone())).unwrap_or_else(|| project.name.clone());

    let mut tracks_json = Vec::new();
    for tr in &seq.video_tracks {
        tracks_json.push(export_track_json(project, tr, "video"));
    }
    for tr in &seq.audio_tracks {
        tracks_json.push(export_track_json(project, tr, "audio"));
    }

    let doc = json!({
        "format": "mepx",
        "exporter": "FilmCraft",
        "version": "27.4",
        "project": {
            "title": title,
            "width": seq.settings.width,
            "height": seq.settings.height,
            "fps": seq.settings.frame_rate.as_f64(),
        },
        "timeline": {
            "tracks": tracks_json,
        }
    });
    let bytes = serde_json::to_vec_pretty(&doc).map_err(|e| Error::Other(e.to_string()))?;
    Ok((bytes, report))
}

fn export_track_json(project: &Project, tr: &filmcraft_project::Track, kind_label: &str) -> Value {
    let mut clips = Vec::new();
    for it in &tr.items {
        let effects: Vec<Value> = standard_effects(it).filter(|e| !filmcraft_project::graphic::is_layer(e)).map(|e| json!({ "id": e.effect })).collect();
        let text_layer = it.effects.iter().find(|e| e.effect == filmcraft_project::graphic::TEXT_LAYER);
        let mut obj = json!({
            "name": it.name,
            "start": it.start.seconds(),
            "in": it.source_in.seconds(),
            "duration": it.duration.seconds(),
            "speed": it.speed,
            "volume": db_to_gain(it.gain_db),
            "effects": effects,
        });
        if let Some(tl) = text_layer {
            let txt = tl.params.get("text").and_then(|p| match &p.value {
                ParamValue::Text(s) => Some(s.clone()),
                _ => None,
            });
            if let Some(s) = txt
                && let Some(map) = obj.as_object_mut()
            {
                map.insert("type".into(), json!("title"));
                map.insert("text".into(), json!(s));
            }
        } else if let Some(path) = item_path(project, it.item)
            && let Some(map) = obj.as_object_mut()
        {
            map.insert("source".into(), json!(path));
        }
        if let Some(vol_fx) = it.effect("volume")
            && let Some(level) = vol_fx.param("level")
            && !level.keyframes.is_empty()
            && let Some(map) = obj.as_object_mut()
        {
            let kfs: Vec<Value> = level.keyframes.iter().map(|k| json!({ "time": k.time.seconds(), "db": k.value.as_f64().unwrap_or(0.0) })).collect();
            map.insert("volumeKeyframes".into(), json!(kfs));
        }
        clips.push(obj);
    }
    let transitions: Vec<Value> = tr
        .transitions
        .iter()
        .map(|x| {
            json!({
                "type": transition_name(&x.effect),
                "position": x.start.seconds(),
                "duration": x.duration.seconds(),
            })
        })
        .collect();
    json!({
        "name": tr.name,
        "type": kind_label,
        "muted": tr.muted,
        "clips": clips,
        "transitions": transitions,
    })
}

// ---------------------------------------------------------------------------------------------
// Movavi `.mpack` / `Package::InApp` `config.json` Effect Pack Manifest Parser
// ---------------------------------------------------------------------------------------------

/// Movavi Effects Store package categories (`Package::InApp`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MovaviStoreCategory {
    Titles,
    Transitions,
    Stickers,
    Callouts,
    Luts,
    Overlays,
    IntroOutro,
    Backgrounds,
    Audio,
    Effects,
}

impl MovaviStoreCategory {
    pub fn from_raw(raw: &str) -> Self {
        let lower = raw.trim().to_ascii_lowercase().replace(['_', '-', ' '], "");
        if lower.contains("intro") || lower.contains("outro") || lower.contains("opener") {
            Self::IntroOutro
        } else if lower.contains("callout") || lower.contains("arrow") || lower.contains("pointer") {
            Self::Callouts
        } else if lower.contains("title") || lower.contains("caption") || lower.contains("lowerthird") || lower.contains("text") {
            Self::Titles
        } else if lower.contains("transition") {
            Self::Transitions
        } else if lower.contains("sticker") || lower.contains("emoji") || lower.contains("decal") {
            Self::Stickers
        } else if lower.contains("lut") || lower.contains("colorgrade") || lower.contains("colorpreset") {
            Self::Luts
        } else if lower.contains("overlay") || lower.contains("lightleak") || lower.contains("flare") || lower.contains("frame") {
            Self::Overlays
        } else if lower.contains("background") || lower.contains("backdrop") || lower.contains("wallpaper") {
            Self::Backgrounds
        } else if lower.contains("audio") || lower.contains("music") || lower.contains("sfx") || lower.contains("sound") {
            Self::Audio
        } else {
            Self::Effects
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Titles => "Titles",
            Self::Transitions => "Transitions",
            Self::Stickers => "Stickers",
            Self::Callouts => "Callouts",
            Self::Luts => "LUTs",
            Self::Overlays => "Overlays",
            Self::IntroOutro => "IntroOutro",
            Self::Backgrounds => "Backgrounds",
            Self::Audio => "Audio",
            Self::Effects => "Effects",
        }
    }

    /// Destination folder inside FilmCraft's Effects / Essential Graphics / Media catalog.
    pub fn filmcraft_catalog_folder(self) -> &'static str {
        match self {
            Self::Titles => "Essential Graphics/Titles",
            Self::Transitions => "Video Transitions/Movavi Pack",
            Self::Stickers => "Essential Graphics/Stickers",
            Self::Callouts => "Essential Graphics/Callouts",
            Self::Luts => "Color Grading Presets/LUTs",
            Self::Overlays => "Video Effects/Overlays",
            Self::IntroOutro => "Essential Graphics/Intro & Outro",
            Self::Backgrounds => "Generators/Backgrounds",
            Self::Audio => "Audio/Sound & Music",
            Self::Effects => "Video Effects/Stylize",
        }
    }

    pub fn filmcraft_asset_kind(self) -> &'static str {
        match self {
            Self::Titles | Self::Callouts | Self::IntroOutro => "graphic_template",
            Self::Transitions => "video_transition",
            Self::Stickers => "sticker_overlay",
            Self::Luts => "lut_cube",
            Self::Overlays => "blend_overlay",
            Self::Backgrounds => "background_media",
            Self::Audio => "audio_clip",
            Self::Effects => "video_effect",
        }
    }
}

/// One asset or template entry inside a Movavi `.mpack` (`Package::InApp`) manifest.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MovaviPackItem {
    pub id: String,
    pub title: String,
    pub category: MovaviStoreCategory,
    pub filmcraft_folder: String,
    pub filmcraft_kind: String,
    pub resource_path: String,
    pub duration_seconds: Option<f64>,
    pub tags: Vec<String>,
}

/// Parsed Movavi `.mpack` / `Package::InApp` `config.json` pack manifest.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MovaviPackManifest {
    pub pack_id: String,
    pub title: String,
    pub vendor: String,
    pub version: String,
    pub package_kind: String,
    pub categories: Vec<MovaviStoreCategory>,
    pub category_counts: BTreeMap<String, usize>,
    pub items: Vec<MovaviPackItem>,
}

/// Parses a Movavi `.mpack` / `Package::InApp` `config.json` manifest into FilmCraft catalog descriptors.
pub fn inspect_movavi_pack_json(json_text: &str) -> Result<MovaviPackManifest> {
    let trimmed = json_text.trim_start_matches('\u{feff}').trim();
    let root: Value = serde_json::from_str(trimmed).map_err(|e| Error::Parse { format: "Movavi mpack", message: e.to_string() })?;
    if !root.is_object() {
        return Err(Error::Parse { format: "Movavi mpack", message: "manifest root must be a JSON object".into() });
    }

    let pack_id = str_field(&root, &["id", "packId", "packageId", "guid"]).unwrap_or_else(|| "com.movavi.pack.custom".into());
    let title = localized_str_field(&root, &["title", "name", "displayName"]).unwrap_or_else(|| pack_id.clone());
    let vendor = str_field(&root, &["vendor", "author", "publisher"]).unwrap_or_else(|| "Movavi Effects Store".into());
    let version = str_field(&root, &["version", "packVersion"]).unwrap_or_else(|| "1.0".into());
    let package_kind = str_field(&root, &["packageType", "kind", "schema"]).unwrap_or_else(|| "Package::InApp".into());

    let default_cat = str_field(&root, &["category", "type"]).map_or(MovaviStoreCategory::Effects, |c| MovaviStoreCategory::from_raw(&c));
    let mut items = Vec::new();

    for array_key in ["items", "elements", "assets", "effects", "resources", "contents"] {
        if let Some(arr) = root.get(array_key).and_then(Value::as_array) {
            for (idx, entry) in arr.iter().enumerate() {
                if items.len() >= MAX_PACK_ITEMS {
                    break;
                }
                if let Some(parsed) = parse_pack_item(entry, default_cat, idx) {
                    items.push(parsed);
                }
            }
        }
    }

    for (bucket_key, bucket_cat) in [
        ("titles", MovaviStoreCategory::Titles),
        ("transitions", MovaviStoreCategory::Transitions),
        ("stickers", MovaviStoreCategory::Stickers),
        ("callouts", MovaviStoreCategory::Callouts),
        ("luts", MovaviStoreCategory::Luts),
        ("overlays", MovaviStoreCategory::Overlays),
        ("introOutro", MovaviStoreCategory::IntroOutro),
        ("intros", MovaviStoreCategory::IntroOutro),
        ("backgrounds", MovaviStoreCategory::Backgrounds),
        ("audio", MovaviStoreCategory::Audio),
    ] {
        if let Some(arr) = root.get(bucket_key).and_then(Value::as_array) {
            for (idx, entry) in arr.iter().enumerate() {
                if items.len() >= MAX_PACK_ITEMS {
                    break;
                }
                if let Some(parsed) = parse_pack_item(entry, bucket_cat, idx) {
                    items.push(parsed);
                }
            }
        }
    }

    let mut cat_set = BTreeSet::new();
    let mut category_counts = BTreeMap::new();
    for it in &items {
        cat_set.insert(it.category);
        *category_counts.entry(it.category.label().to_string()).or_insert(0) += 1;
    }
    if cat_set.is_empty() {
        cat_set.insert(default_cat);
    }

    Ok(MovaviPackManifest { pack_id, title, vendor, version, package_kind, categories: cat_set.into_iter().collect(), category_counts, items })
}

fn parse_pack_item(entry: &Value, fallback_cat: MovaviStoreCategory, idx: usize) -> Option<MovaviPackItem> {
    if let Some(s) = entry.as_str() {
        return Some(MovaviPackItem {
            id: format!("item_{idx}"),
            title: file_stem(s).to_string(),
            category: fallback_cat,
            filmcraft_folder: fallback_cat.filmcraft_catalog_folder().into(),
            filmcraft_kind: fallback_cat.filmcraft_asset_kind().into(),
            resource_path: s.to_string(),
            duration_seconds: None,
            tags: Vec::new(),
        });
    }
    if !entry.is_object() {
        return None;
    }
    let cat = str_field(entry, &["category", "type", "kind"]).map_or(fallback_cat, |s| MovaviStoreCategory::from_raw(&s));
    let resource_path = str_field(entry, &["path", "file", "resource", "asset", "lut", "template"]).unwrap_or_default();
    let id = str_field(entry, &["id", "guid", "key"]).unwrap_or_else(|| {
        if !resource_path.is_empty() { file_stem(&resource_path).to_string() } else { format!("{}_{idx}", cat.label().to_ascii_lowercase()) }
    });
    let title = localized_str_field(entry, &["title", "name", "label"]).unwrap_or_else(|| id.clone());
    let duration_seconds = f64_field(entry, &["duration", "durationSec", "length"]).filter(|&d| d > 0.0);
    let tags = entry.get("tags").and_then(Value::as_array).map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();

    Some(MovaviPackItem {
        id,
        title,
        category: cat,
        filmcraft_folder: cat.filmcraft_catalog_folder().into(),
        filmcraft_kind: cat.filmcraft_asset_kind().into(),
        resource_path,
        duration_seconds,
        tags,
    })
}

// ---------------------------------------------------------------------------------------------
// Field Reader Helpers
// ---------------------------------------------------------------------------------------------

fn str_field(v: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| v.get(*k)?.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
}

fn localized_str_field(v: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        let Some(sub) = v.get(*k) else { continue };
        if let Some(s) = sub.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(s.to_string());
        }
        if let Some(obj) = sub.as_object() {
            if let Some(en) = obj.get("en").or_else(|| obj.get("en_US")).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                return Some(en.to_string());
            }
            if let Some(any) = obj.values().find_map(|x| x.as_str().map(str::trim).filter(|s| !s.is_empty())) {
                return Some(any.to_string());
            }
        }
    }
    None
}

fn f64_field(v: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|k| {
        let val = v.get(*k)?;
        val.as_f64().or_else(|| val.as_str()?.trim().parse::<f64>().ok()).filter(|n| n.is_finite())
    })
}

fn u32_field(v: &Value, keys: &[&str]) -> Option<u32> {
    keys.iter().find_map(|k| {
        let val = v.get(*k)?;
        val.as_u64().and_then(|u| u32::try_from(u).ok()).or_else(|| val.as_str()?.trim().parse::<u32>().ok())
    })
}

fn read_tick_seconds_or_ms(v: &Value, sec_keys: &[&str], ms_keys: &[&str]) -> Option<Tick> {
    if let Some(secs) = f64_field(v, sec_keys) {
        return Some(Tick::from_seconds_f64(secs.clamp(0.0, 360_000.0)));
    }
    if let Some(ms) = f64_field(v, ms_keys) {
        return Some(Tick::from_seconds_f64((ms / 1000.0).clamp(0.0, 360_000.0)));
    }
    None
}

fn xml_u32(n: Node<'_, '_>, attr: &str) -> Option<u32> {
    n.attribute(attr)?.trim().parse::<u32>().ok()
}

fn xml_f64(n: Node<'_, '_>, attr: &str) -> Option<f64> {
    n.attribute(attr)?.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_mepx_json_timeline_with_effects_transitions_callouts_and_audio_fades() {
        let mepx = json!({
            "format": "mepx",
            "project": {
                "title": "Summer Travel Vlog",
                "resolution": { "width": 1920, "height": 1080 },
                "fps": 29.97
            },
            "media": [
                { "id": "m1", "path": "clips/intro_vertical.mp4", "duration": 10.0 },
                { "id": "m2", "path": "clips/beach_broll.mp4", "duration": 12.0 },
                { "id": "a1", "path": "music/sunny_beat.mp3", "duration": 30.0 }
            ],
            "timeline": {
                "tracks": [
                    {
                        "type": "video",
                        "name": "Main Video",
                        "clips": [
                            {
                                "mediaId": "m1",
                                "start": 0.0,
                                "trimIn": 1.0,
                                "trimOut": 5.0,
                                "effects": [
                                    { "id": "EffectFixVertVideo", "intensity": 0.8 },
                                    { "id": "EffectCameraShake", "intensity": 0.4 }
                                ]
                            },
                            {
                                "mediaId": "m2",
                                "start": 4.0,
                                "trimIn": 2.0,
                                "duration": 6.0,
                                "transitionIn": { "type": "CrossFade", "duration": 1.0 },
                                "effects": [
                                    { "id": "EffectBokehBlur", "radius": 14.0 },
                                    { "id": "EffectCensored", "amount": 0.5 }
                                ]
                            }
                        ]
                    },
                    {
                        "type": "title",
                        "name": "Titles & Callouts",
                        "clips": [
                            {
                                "type": "callout",
                                "start": 1.5,
                                "duration": 3.0,
                                "callout": { "text": "Lisbon Coastline" },
                                "x": 0.5,
                                "y": 0.85,
                                "fontSize": 48.0
                            }
                        ]
                    },
                    {
                        "type": "audio",
                        "name": "Soundtrack",
                        "clips": [
                            {
                                "mediaId": "a1",
                                "start": 0.0,
                                "trimIn": 0.0,
                                "duration": 10.0,
                                "volume": 0.8,
                                "fadeIn": 1.0,
                                "fadeOut": 1.5
                            }
                        ]
                    }
                ]
            }
        });

        let raw = serde_json::to_vec_pretty(&mepx).expect("serialize mepx");
        assert!(is_movavi_project(&raw, Some("mepx")));
        let opts = ImportOptions { base_dir: Some("/proj".into()), name: None, edl_frame_rate: None };
        let (imported, report) = import(&raw, &opts).expect("import .mepx");
        assert!(report.mentions("EffectFixVertVideo"));

        let seq_id = imported.sequences[0];
        let seq = imported.project.sequence(seq_id).expect("sequence");
        assert_eq!(seq.settings.width, 1920);
        assert_eq!(seq.settings.height, 1080);
        assert_eq!(seq.settings.frame_rate, FrameRate::FPS_29_97);
        assert_eq!(seq.video_tracks.len(), 2);
        assert_eq!(seq.audio_tracks.len(), 1);

        let v1 = &seq.video_tracks[0];
        assert_eq!(v1.items.len(), 2);
        assert!((v1.items[0].source_in.seconds() - 1.0).abs() < 1e-4);
        assert!((v1.items[0].duration.seconds() - 4.0).abs() < 1e-4);
        assert!(v1.items[0].effect("gaussian_blur").is_some());
        assert!(v1.items[0].effect("directional_blur").is_some());
        assert!(v1.items[1].effect("mosaic").is_some());
        assert_eq!(v1.transitions.len(), 1);
        assert_eq!(v1.transitions[0].effect.effect, "cross_dissolve");

        // Callout graphic clip on V2 has shape + text layers
        let v2 = &seq.video_tracks[1];
        assert_eq!(v2.items.len(), 1);
        assert!(v2.items[0].effects.iter().any(|e| e.effect == filmcraft_project::graphic::SHAPE_LAYER));
        assert!(v2.items[0].effects.iter().any(|e| e.effect == filmcraft_project::graphic::TEXT_LAYER));

        // Soundtrack clip has fade-in + fade-out keyframes on `volume.level`
        let a1_clip = &seq.audio_tracks[0].items[0];
        let vol_fx = a1_clip.effect("volume").expect("intrinsic volume effect");
        let level_p = vol_fx.param("level").expect("level param");
        assert_eq!(level_p.keyframes.len(), 4);

        // Round-trip export -> re-import preserves sequence settings, clips, title, and keyframes
        let (exported, _) = export(&imported.project, Some(seq_id), &ExportOptions::default()).expect("export .mepx");
        let (reimported, _) = import(&exported, &opts).expect("re-import exported .mepx");
        let seq2 = reimported.project.sequence(reimported.sequences[0]).expect("reimported sequence");
        assert_eq!(seq2.settings.width, 1920);
        assert_eq!(seq2.video_tracks[0].items.len(), 2);
        assert_eq!(seq2.video_tracks[1].items.len(), 1);
        assert_eq!(seq2.audio_tracks[0].items.len(), 1);
    }

    #[test]
    fn imports_xml_and_gzipped_mepb_projects() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MovaviProject title="XML Cut">
  <Settings width="3840" height="2160" fps="60"/>
  <Tracks>
    <Track type="video">
      <Clip source="shots/a.mp4" start="0.0" in="0.5" duration="3.0">
        <Effect id="EffectCensored" amount="0.7"/>
      </Clip>
      <Clip source="shots/b.mp4" start="3.0" in="0.0" duration="2.5" transitionIn="FadeToBlack" transitionDuration="0.8"/>
    </Track>
    <Track type="title">
      <Title start="0.5" duration="2.0" text="Chapter One"/>
    </Track>
  </Tracks>
</MovaviProject>"#;
        let gz = crate::prproj::gzip_compress_stored(xml.as_bytes());
        assert!(is_movavi_project(&gz, Some("mepb")));
        let (imp, _) = import(&gz, &ImportOptions { base_dir: Some("/media".into()), ..Default::default() }).expect("import gzipped XML .mepb");
        let seq = imp.project.sequence(imp.sequences[0]).expect("seq");
        assert_eq!(seq.settings.width, 3840);
        assert_eq!(seq.settings.height, 2160);
        assert_eq!(seq.settings.frame_rate, FrameRate::FPS_60);
        assert_eq!(seq.video_tracks[0].items.len(), 2);
        assert!(seq.video_tracks[0].items[0].effect("mosaic").is_some());
        assert_eq!(seq.video_tracks[0].transitions[0].effect.effect, "dip_to_black");
        assert_eq!(seq.video_tracks[1].items.len(), 1);
    }

    #[test]
    fn parses_movavi_mpack_inapp_config_json_categories() {
        let config_json = json!({
            "id": "com.movavi.effects.cinematic27",
            "packageType": "Package::InApp",
            "version": "27.4.0",
            "title": { "en": "Cinematic Creator Pack", "de": "Kino-Paket" },
            "titles": [
                { "id": "t_hero", "title": { "en": "Neon Hero Title" }, "path": "titles/neon_hero.json", "duration": 5.0 }
            ],
            "transitions": [
                { "id": "tr_whip", "title": "Whip Pan Zoom", "path": "transitions/whip_pan.glsl", "duration": 0.8 }
            ],
            "stickers": [
                { "id": "st_like", "title": "Subscribe Badge", "path": "stickers/sub.webm" }
            ],
            "callouts": [
                { "id": "co_arrow", "title": "Tapered Pointer", "path": "callouts/arrow.json" }
            ],
            "luts": [
                { "id": "lut_teal", "title": "Teal & Orange 27", "path": "luts/teal_orange.cube" }
            ],
            "overlays": [
                { "id": "ov_leak", "title": "Anamorphic Flare", "path": "overlays/flare.mp4" }
            ],
            "introOutro": [
                { "id": "io_clean", "title": "Minimal Opener", "path": "intros/minimal.json", "duration": 6.0 }
            ],
            "backgrounds": [
                { "id": "bg_grad", "title": "Soft Mesh Gradient", "path": "backgrounds/mesh.mp4" }
            ]
        });

        let manifest = inspect_movavi_pack_json(&config_json.to_string()).expect("parse Movavi config.json");
        assert_eq!(manifest.pack_id, "com.movavi.effects.cinematic27");
        assert_eq!(manifest.title, "Cinematic Creator Pack");
        assert_eq!(manifest.package_kind, "Package::InApp");
        assert_eq!(manifest.items.len(), 8);
        assert_eq!(manifest.categories.len(), 8);
        assert_eq!(manifest.category_counts.get("Titles"), Some(&1));
        assert_eq!(manifest.category_counts.get("LUTs"), Some(&1));
        assert_eq!(manifest.category_counts.get("Callouts"), Some(&1));
        let lut_item = manifest.items.iter().find(|i| i.id == "lut_teal").expect("lut item");
        assert_eq!(lut_item.filmcraft_folder, "Color Grading Presets/LUTs");
        assert_eq!(lut_item.filmcraft_kind, "lut_cube");
    }
}
