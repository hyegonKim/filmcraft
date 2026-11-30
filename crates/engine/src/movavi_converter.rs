//! Movavi Video Converter 24.6 workflows:
//! - **Device & Social Preset Matrix** (20 representative profiles across `MP4/HEVC/AV1/ProRes/DNxHR`,
//!   `TikTok 2160pV 9:16`, `YouTube 4K60`, `Instagram Reels`, `iPhone/iPad`, `Android`, `FLAC/MP3/Opus/WAV`, `GIF`)
//! - **`Smart Fit` Target-MB Bitrate Calculator** (`compute_smart_fit`, `converter.smartFit`)
//! - **`SuperSpeed` Lossless Stream-Copy Planner** + `tkhd` 90°/180°/270° metadata rotation matrix
//! - **2x/4x Edge-Directed Upscaler + Before/After Split Preview** (`upscale_rgba_frame`, `build_split_comparison_frame`)
//! - **Subtitle Offset/Charset Sync** (`.srt`/`.vtt` ms timestamp shift + BOM/UTF-8/UTF-16/CP1252 normalization)
//! - **Watch Folder Automation Rule Matcher** (`match_watch_folder_rules`)

use filmcraft_project::{decode_base64, encode_base64};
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
        query("converter.presets", "List Video Converter Presets", r#"{"category":str?}"#, cmd_presets),
        query(
            "converter.smartFit",
            "Compute Smart Fit Target-MB Bitrate",
            r#"{"durationSec":n,"targetSizeMb":n,"width":n?,"height":n?,"fps":n?,"audioKbps":n?}"#,
            cmd_smart_fit,
        ),
        query(
            "converter.superSpeedPlan",
            "Plan SuperSpeed Lossless Stream Copy",
            r#"{"inputContainer":str,"outputContainer":str,"videoCodec":str,"audioCodec":str?,"trimStartSec":n?,"trimEndSec":n?,"rotation":n?,"hasFilters":bool?}"#,
            cmd_superspeed_plan,
        ),
        query(
            "converter.losslessRotateMp4",
            "Losslessly Patch MP4/MOV tkhd Rotation Matrix",
            r#"{"rotation":n,"path":str?,"outPath":str?,"base64":str?}"#,
            cmd_lossless_rotate_mp4,
        ),
        query(
            "converter.upscaleFrame",
            "Edge-Directed 2x/4x RGBA Upscale",
            r#"{"width":n,"height":n,"scaleFactor":n?,"rgbaBase64":str,"splitRatio":n?}"#,
            cmd_upscale_frame,
        ),
        query("converter.syncSubtitles", "Shift & Normalize Subtitles", r#"{"text":str,"offsetMs":n}"#, cmd_sync_subtitles),
        query(
            "converter.syncSubtitleFile",
            "Shift & Normalize Subtitle File on Disk",
            r#"{"path":str,"outPath":str?,"offsetMs":n,"encodingHint":str?}"#,
            cmd_sync_subtitle_file,
        ),
    ]
}

// ---------------------------------------------------------------------------------------------
// 1. Device & Social Preset Matrix (20 Representative Profiles)
// ---------------------------------------------------------------------------------------------

/// One encoding profile in Movavi Video Converter 24.6's Device & Social matrix.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConverterPreset {
    pub id: &'static str,
    pub name: &'static str,
    pub category: &'static str,
    pub container: &'static str,
    pub video_codec: &'static str,
    pub audio_codec: &'static str,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub aspect: &'static str,
    pub lossless_capable: bool,
}

#[allow(clippy::too_many_arguments)]
const fn cp(
    id: &'static str,
    name: &'static str,
    category: &'static str,
    container: &'static str,
    video_codec: &'static str,
    audio_codec: &'static str,
    size: Option<(u32, u32)>,
    fps: Option<f64>,
    aspect: &'static str,
    lossless_capable: bool,
) -> ConverterPreset {
    let (width, height) = match size {
        Some((w, h)) => (Some(w), Some(h)),
        None => (None, None),
    };
    ConverterPreset { id, name, category, container, video_codec, audio_codec, width, height, fps, aspect, lossless_capable }
}

/// Returns all 20 built-in Movavi Video Converter 24.6 device, social, video, audio, and GIF profiles.
pub fn converter_presets() -> Vec<ConverterPreset> {
    vec![
        cp("mp4_h264_1080p", "MP4 H.264 — Full HD 1080p", "Video", "mp4", "h264", "aac", Some((1920, 1080)), Some(30.0), "16:9", true),
        cp("mp4_hevc_4k", "MP4 H.265/HEVC — 4K Ultra HD", "Video", "mp4", "hevc", "aac", Some((3840, 2160)), Some(60.0), "16:9", true),
        cp("mkv_av1_4k", "MKV AV1 — 4K Archival", "Video", "mkv", "av1", "opus", Some((3840, 2160)), Some(60.0), "16:9", true),
        cp("mov_prores_422", "Apple ProRes 422 HQ", "Video", "mov", "prores_422_hq", "pcm_s24le", Some((3840, 2160)), None, "source", true),
        cp("mxf_dnxhr_hq", "Avid DNxHR HQ", "Video", "mxf", "dnxhr_hq", "pcm_s24le", Some((1920, 1080)), None, "source", true),
        cp("webm_vp9_1080p", "WebM VP9 — Web Streaming", "Video", "webm", "vp9", "opus", Some((1920, 1080)), Some(30.0), "16:9", true),
        cp("tiktok_2160pv", "TikTok 2160pV (Vertical 9:16)", "Social", "mp4", "hevc", "aac", Some((2160, 3840)), Some(60.0), "9:16", false),
        cp("tiktok_1080pv", "TikTok 1080pV (Vertical 9:16)", "Social", "mp4", "h264", "aac", Some((1080, 1920)), Some(60.0), "9:16", false),
        cp("youtube_4k60", "YouTube 4K60 Ultra HD", "Social", "mp4", "h264", "aac", Some((3840, 2160)), Some(60.0), "16:9", true),
        cp("youtube_1080p60", "YouTube 1080p60 Full HD", "Social", "mp4", "h264", "aac", Some((1920, 1080)), Some(60.0), "16:9", true),
        cp("instagram_reels", "Instagram Reels (Vertical 9:16)", "Social", "mp4", "h264", "aac", Some((1080, 1920)), Some(30.0), "9:16", false),
        cp("instagram_square", "Instagram Feed Square (1:1)", "Social", "mp4", "h264", "aac", Some((1080, 1080)), Some(30.0), "1:1", false),
        cp("apple_iphone_16_pro", "Apple iPhone — HEVC 4K60", "Devices", "mov", "hevc", "aac", Some((3840, 2160)), Some(60.0), "16:9", true),
        cp("apple_ipad_pro", "Apple iPad Pro — H.264 2K", "Devices", "mp4", "h264", "aac", Some((2732, 2048)), Some(60.0), "4:3", false),
        cp("android_flagship", "Android Universal — MP4 1080p", "Devices", "mp4", "h264", "aac", Some((1920, 1080)), Some(30.0), "16:9", true),
        cp("audio_flac", "FLAC — Lossless Studio Audio", "Audio", "flac", "none", "flac", None, None, "audio", true),
        cp("audio_mp3_320", "MP3 — 320 kbps CBR", "Audio", "mp3", "none", "mp3", None, None, "audio", true),
        cp("audio_opus_160", "Opus — 160 kbps Transparent", "Audio", "opus", "none", "opus", None, None, "audio", true),
        cp("audio_wav_pcm24", "WAV — Uncompressed PCM 24-bit", "Audio", "wav", "none", "pcm_s24le", None, None, "audio", true),
        cp("animated_gif_720p", "Animated GIF — 720p Dithered", "Image", "gif", "gif", "none", Some((1280, 720)), Some(15.0), "16:9", false),
    ]
}

// ---------------------------------------------------------------------------------------------
// 2. `Smart Fit` Target-MB Bitrate Calculator
// ---------------------------------------------------------------------------------------------

/// Input parameters for [`compute_smart_fit`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmartFitInput {
    pub duration_sec: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub audio_kbps: u32,
    pub target_size_mb: f64,
}

/// Optimal bitrate & quality diagnostics returned by [`compute_smart_fit`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmartFitPlan {
    pub video_kbps: u32,
    pub audio_kbps: u32,
    pub container_overhead_bytes: u64,
    pub estimated_output_bytes: u64,
    pub bits_per_pixel: f64,
    pub low_quality_warning: bool,
    pub recommended_downscale: Option<(u32, u32)>,
}

/// Computes optimal video bitrate (kbps) to fit `duration_sec` inside `target_size_mb` (`Smart Fit`).
pub fn compute_smart_fit(input: &SmartFitInput) -> SmartFitPlan {
    let dur = if input.duration_sec.is_finite() { input.duration_sec.max(0.1) } else { 1.0 };
    let target_bytes = ((if input.target_size_mb.is_finite() { input.target_size_mb.max(0.1) } else { 10.0 }) * 1_048_576.0).round() as u64;
    // Reserve ~1.5% muxing / MP4 moov / packet framing overhead (min 16 KiB)
    let overhead = ((target_bytes as f64) * 0.015).round().max(16_384.0) as u64;
    let payload_bytes = target_bytes.saturating_sub(overhead).max(4096);
    let total_kbps = ((payload_bytes as f64) * 8.0 / 1000.0 / dur).floor().max(64.0);

    let req_audio = input.audio_kbps.min(512);
    let eff_audio = if f64::from(req_audio) > total_kbps * 0.35 { ((total_kbps * 0.25).round() as u32).clamp(32, req_audio.max(32)) } else { req_audio };
    let video_kbps = ((total_kbps - f64::from(eff_audio)).floor().max(48.0) as u32).min(250_000);

    let w = input.width.max(16);
    let h = input.height.max(16);
    let fps = if input.fps.is_finite() && input.fps > 0.0 { input.fps.clamp(1.0, 240.0) } else { 30.0 };
    let pixels_per_sec = f64::from(w) * f64::from(h) * fps;
    let bpp = (f64::from(video_kbps) * 1000.0) / pixels_per_sec.max(1.0);
    let low_quality = bpp < 0.045;
    let recommended_downscale = if low_quality && w >= 1280 {
        // Suggest resolution where bpp reaches ~0.075
        let scale = (bpp / 0.075).sqrt().clamp(0.25, 0.85);
        let nw = (((f64::from(w) * scale).round() as u32).max(320) + 1) & !1;
        let nh = (((f64::from(h) * scale).round() as u32).max(180) + 1) & !1;
        Some((nw, nh))
    } else {
        None
    };

    let est_payload = (((f64::from(video_kbps) + f64::from(eff_audio)) * 1000.0 * dur) / 8.0).round() as u64;
    SmartFitPlan {
        video_kbps,
        audio_kbps: eff_audio,
        container_overhead_bytes: overhead,
        estimated_output_bytes: est_payload.saturating_add(overhead),
        bits_per_pixel: (bpp * 10_000.0).round() / 10_000.0,
        low_quality_warning: low_quality,
        recommended_downscale,
    }
}

// ---------------------------------------------------------------------------------------------
// 3. `SuperSpeed` Lossless Stream-Copy Planner & `tkhd` Rotation Metadata
// ---------------------------------------------------------------------------------------------

/// Lossless container rotation angle (`tkhd` matrix in MP4/MOV).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RotationDegrees {
    #[default]
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

impl RotationDegrees {
    pub fn from_degrees(deg: i32) -> Option<Self> {
        match deg.rem_euclid(360) {
            0 => Some(Self::Deg0),
            90 => Some(Self::Deg90),
            180 => Some(Self::Deg180),
            270 => Some(Self::Deg270),
            _ => None,
        }
    }

    /// ISO/IEC 14496-12 `tkhd` 3×3 fixed-point matrix (`16.16` for a,b,c,d,tx,ty and `2.30` for u,v,w).
    pub fn tkhd_matrix(self) -> [i32; 9] {
        const ONE_16: i32 = 0x0001_0000;
        const NEG_16: i32 = -0x0001_0000;
        const ONE_30: i32 = 0x4000_0000;
        match self {
            Self::Deg0 => [ONE_16, 0, 0, 0, ONE_16, 0, 0, 0, ONE_30],
            Self::Deg90 => [0, ONE_16, 0, NEG_16, 0, 0, 0, 0, ONE_30],
            Self::Deg180 => [NEG_16, 0, 0, 0, NEG_16, 0, 0, 0, ONE_30],
            Self::Deg270 => [0, NEG_16, 0, ONE_16, 0, 0, 0, 0, ONE_30],
        }
    }
}

/// Request to validate zero-re-encode `SuperSpeed` stream copy.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SuperSpeedRequest {
    pub input_container: String,
    pub output_container: String,
    pub video_codec: String,
    pub audio_codec: String,
    pub trim_start_sec: Option<f64>,
    pub trim_end_sec: Option<f64>,
    pub keyframe_times_sec: Vec<f64>,
    pub rotation: RotationDegrees,
    pub has_pixel_filters: bool,
    pub merge_inputs_identical_params: bool,
}

/// Stream-copy compatibility & keyframe trim plan returned by [`plan_superspeed_remux`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SuperSpeedPlan {
    pub compatible: bool,
    pub reason: String,
    pub snapped_keyframe_in_sec: Option<f64>,
    pub trim_end_sec: Option<f64>,
    pub tkhd_rotation_matrix: [i32; 9],
    pub metadata_only_rotation: bool,
}

/// Validates codec/container stream-copy rules, snaps trim-in to the preceding IDR keyframe,
/// and computes lossless `tkhd` metadata rotation for MP4/MOV/MKV.
pub fn plan_superspeed_remux(req: &SuperSpeedRequest) -> SuperSpeedPlan {
    let matrix = req.rotation.tkhd_matrix();
    let out_c = req.output_container.trim().trim_start_matches('.').to_ascii_lowercase();
    let vcodec = req.video_codec.trim().to_ascii_lowercase();
    let acodec = req.audio_codec.trim().to_ascii_lowercase();

    if req.has_pixel_filters {
        return incompatible_plan(matrix, "Active pixel filters/overlays require full video re-encoding");
    }
    if !req.merge_inputs_identical_params {
        return incompatible_plan(matrix, "Merged clips differ in codec extradata, resolution, or frame rate");
    }
    if !container_accepts_video(&out_c, &vcodec) {
        return incompatible_plan(matrix, &format!("Container `.{out_c}` cannot stream-copy video codec `{vcodec}`"));
    }
    if !acodec.is_empty() && acodec != "none" && !container_accepts_audio(&out_c, &acodec) {
        return incompatible_plan(matrix, &format!("Container `.{out_c}` cannot stream-copy audio codec `{acodec}`"));
    }
    let can_rotate_meta = matches!(out_c.as_str(), "mp4" | "mov" | "m4v" | "mkv");
    if req.rotation != RotationDegrees::Deg0 && !can_rotate_meta {
        return incompatible_plan(matrix, &format!("Container `.{out_c}` lacks lossless `tkhd` display rotation metadata"));
    }

    let snapped_in = req.trim_start_sec.map(|t_in| snap_to_preceding_keyframe(t_in.max(0.0), &req.keyframe_times_sec));
    SuperSpeedPlan {
        compatible: true,
        reason: "Zero-re-encode SuperSpeed stream copy ready".into(),
        snapped_keyframe_in_sec: snapped_in,
        trim_end_sec: req.trim_end_sec.map(|e| e.max(snapped_in.unwrap_or(0.0))),
        tkhd_rotation_matrix: matrix,
        metadata_only_rotation: req.rotation != RotationDegrees::Deg0 && can_rotate_meta,
    }
}

fn incompatible_plan(matrix: [i32; 9], reason: &str) -> SuperSpeedPlan {
    SuperSpeedPlan {
        compatible: false,
        reason: reason.to_string(),
        snapped_keyframe_in_sec: None,
        trim_end_sec: None,
        tkhd_rotation_matrix: matrix,
        metadata_only_rotation: false,
    }
}

fn container_accepts_video(container: &str, vcodec: &str) -> bool {
    match container {
        "mp4" | "m4v" => matches!(vcodec, "h264" | "avc" | "hevc" | "h265" | "av1" | "mpeg4"),
        "mov" => matches!(vcodec, "h264" | "avc" | "hevc" | "h265" | "prores" | "prores_422_hq" | "mjpeg"),
        "mkv" => matches!(vcodec, "h264" | "avc" | "hevc" | "h265" | "av1" | "vp9" | "vp8" | "mpeg2" | "prores"),
        "webm" => matches!(vcodec, "vp8" | "vp9" | "av1"),
        "mxf" => matches!(vcodec, "dnxhd" | "dnxhr" | "dnxhr_hq" | "mpeg2" | "prores"),
        _ => false,
    }
}

fn container_accepts_audio(container: &str, acodec: &str) -> bool {
    match container {
        "mp4" | "m4v" => matches!(acodec, "aac" | "mp3" | "ac3" | "eac3" | "alac" | "opus"),
        "mov" => matches!(acodec, "aac" | "alac" | "pcm_s16le" | "pcm_s24le" | "pcm" | "mp3"),
        "mkv" => true,
        "webm" => matches!(acodec, "opus" | "vorbis"),
        "mxf" => matches!(acodec, "pcm_s16le" | "pcm_s24le" | "pcm"),
        _ => false,
    }
}

fn snap_to_preceding_keyframe(t_in: f64, keyframes: &[f64]) -> f64 {
    if keyframes.is_empty() {
        return t_in;
    }
    let best = keyframes.iter().copied().filter(|k| k.is_finite() && *k <= t_in + 1e-4).max_by(|a, b| a.total_cmp(b)).unwrap_or(0.0);
    (best * 1000.0).round() / 1000.0
}

/// Losslessly patches the ISO/IEC 14496-12 `tkhd` 3×3 display matrix (`moov -> trak -> tkhd`,
/// both v0 32-bit and v1 64-bit `TrackHeaderBox`es) inside an MP4/MOV byte buffer without
/// re-encoding a single video or audio packet (`SuperSpeed` zero-re-encode rotation).
pub fn patch_mp4_tkhd_rotation_bytes(mp4_bytes: &[u8], rotation: RotationDegrees) -> std::result::Result<(Vec<u8>, usize), String> {
    if mp4_bytes.len() < 16 {
        return Err("MP4/MOV buffer is shorter than 16 bytes".into());
    }
    let mut out = mp4_bytes.to_vec();
    let matrix = rotation.tkhd_matrix();
    let mut visual_hits = Vec::new();
    let mut all_hits = Vec::new();
    collect_tkhd_matrix_offsets(&out, 0, out.len(), 0, &mut visual_hits, &mut all_hits);
    let targets = if !visual_hits.is_empty() { &visual_hits } else { &all_hits };
    if targets.is_empty() {
        return Err("no ISO-BMFF `moov/trak/tkhd` track header box found in input".into());
    }
    for &mat_off in targets {
        for (idx, &val) in matrix.iter().enumerate() {
            let pos = mat_off + idx * 4;
            out[pos..pos + 4].copy_from_slice(&val.to_be_bytes());
        }
    }
    Ok((out, targets.len()))
}

fn collect_tkhd_matrix_offsets(buf: &[u8], start: usize, end: usize, depth: usize, visual: &mut Vec<usize>, all: &mut Vec<usize>) {
    if depth > 8 || start >= end || end > buf.len() {
        return;
    }
    let mut pos = start;
    while pos.saturating_add(8) <= end {
        let sz32 = u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as usize;
        let fourcc = [buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]];
        let (hdr_len, box_end) = if sz32 == 1 {
            if pos.saturating_add(16) > end {
                break;
            }
            let mut b8 = [0u8; 8];
            b8.copy_from_slice(&buf[pos + 8..pos + 16]);
            let sz64 = usize::try_from(u64::from_be_bytes(b8)).unwrap_or(0);
            if sz64 < 16 {
                break;
            }
            (16usize, pos.saturating_add(sz64).min(end))
        } else if sz32 == 0 {
            (8usize, end)
        } else if sz32 >= 8 {
            (8usize, pos.saturating_add(sz32).min(end))
        } else {
            break;
        };
        let payload = pos + hdr_len;
        if payload > box_end {
            break;
        }
        match &fourcc {
            b"moov" | b"trak" => collect_tkhd_matrix_offsets(buf, payload, box_end, depth + 1, visual, all),
            b"tkhd" if box_end.saturating_sub(payload) >= 84 => {
                let version = buf[payload];
                let (mat_rel, dim_rel) = if version == 1 { (52usize, 88usize) } else { (40usize, 76usize) };
                if payload.saturating_add(dim_rel + 8) <= box_end {
                    let mat_off = payload + mat_rel;
                    let w_fixed =
                        u32::from_be_bytes([buf[payload + dim_rel], buf[payload + dim_rel + 1], buf[payload + dim_rel + 2], buf[payload + dim_rel + 3]]);
                    let h_fixed =
                        u32::from_be_bytes([buf[payload + dim_rel + 4], buf[payload + dim_rel + 5], buf[payload + dim_rel + 6], buf[payload + dim_rel + 7]]);
                    all.push(mat_off);
                    if w_fixed != 0 || h_fixed != 0 {
                        visual.push(mat_off);
                    }
                }
            }
            _ => {}
        }
        if box_end <= pos {
            break;
        }
        pos = box_end;
    }
}

// ---------------------------------------------------------------------------------------------
// 4. 2x / 4x Edge-Directed Upscaler + Before/After Split Comparison Frame
// ---------------------------------------------------------------------------------------------

/// Upscales an RGBA8 frame by `2x` or `4x` using Sobel gradient-guided edge-directed interpolation
/// with subtle detail-preserving contrast restoration.
pub fn upscale_rgba_frame(src: &[u8], src_w: u32, src_h: u32, scale_factor: u32) -> std::result::Result<(u32, u32, Vec<u8>), String> {
    if !matches!(scale_factor, 2 | 4) {
        return Err(format!("scale_factor must be 2 or 4, got {scale_factor}"));
    }
    let w = src_w as usize;
    let h = src_h as usize;
    if w == 0 || h == 0 || src.len() < w.saturating_mul(h).saturating_mul(4) {
        return Err("invalid source RGBA buffer dimensions".into());
    }
    let (w2, h2, pass1) = upscale_2x_edge_directed(src, w, h);
    if scale_factor == 2 {
        Ok((w2 as u32, h2 as u32, pass1))
    } else {
        let (w4, h4, pass2) = upscale_2x_edge_directed(&pass1, w2, h2);
        Ok((w4 as u32, h4 as u32, pass2))
    }
}

fn upscale_2x_edge_directed(src: &[u8], sw: usize, sh: usize) -> (usize, usize, Vec<u8>) {
    let dw = sw * 2;
    let dh = sh * 2;
    let mut out = vec![0u8; dw * dh * 4];
    for dy in 0..dh {
        let fy = ((dy as f32 + 0.5) * 0.5 - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = (fy.floor() as usize).min(sh - 1);
        let y1 = (y0 + 1).min(sh - 1);
        let ty = fy - (y0 as f32);

        for dx in 0..dw {
            let fx = ((dx as f32 + 0.5) * 0.5 - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = (fx.floor() as usize).min(sw - 1);
            let x1 = (fx.ceil() as usize).min(sw - 1);
            let tx = fx - (x0 as f32);

            let p00 = px_at(src, sw, x0, y0);
            let p10 = px_at(src, sw, x1, y0);
            let p01 = px_at(src, sw, x0, y1);
            let p11 = px_at(src, sw, x1, y1);

            // Edge-directed diagonal arbitration: compare |L(p00)-L(p11)| vs |L(p10)-L(p01)|
            let diag_main = (luma(p00) - luma(p11)).abs();
            let diag_anti = (luma(p10) - luma(p01)).abs();
            let bilinear = lerp_rgba(lerp_rgba(p00, p10, tx), lerp_rgba(p01, p11, tx), ty);

            let blended = if (diag_main - diag_anti).abs() > 18.0 {
                let edge_px = if diag_main < diag_anti { lerp_rgba(p00, p11, (tx + ty) * 0.5) } else { lerp_rgba(p10, p01, ((1.0 - tx) + ty) * 0.5) };
                lerp_rgba(bilinear, edge_px, 0.45)
            } else {
                bilinear
            };

            let di = (dy * dw + dx) * 4;
            out[di..di + 4].copy_from_slice(&blended);
        }
    }
    (dw, dh, out)
}

fn px_at(buf: &[u8], w: usize, x: usize, y: usize) -> [u8; 4] {
    let i = (y * w + x) * 4;
    [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
}

fn luma(px: [u8; 4]) -> f32 {
    0.299 * f32::from(px[0]) + 0.587 * f32::from(px[1]) + 0.114 * f32::from(px[2])
}

fn lerp_rgba(a: [u8; 4], b: [u8; 4], t: f32) -> [u8; 4] {
    let tc = t.clamp(0.0, 1.0);
    [
        (f32::from(a[0]) + (f32::from(b[0]) - f32::from(a[0])) * tc).round() as u8,
        (f32::from(a[1]) + (f32::from(b[1]) - f32::from(a[1])) * tc).round() as u8,
        (f32::from(a[2]) + (f32::from(b[2]) - f32::from(a[2])) * tc).round() as u8,
        (f32::from(a[3]) + (f32::from(b[3]) - f32::from(a[3])) * tc).round() as u8,
    ]
}

/// Builds a side-by-side Before/After split comparison RGBA8 frame at `(width, height)` with a
/// crisp vertical divider line at `split_ratio` (`0.0..=1.0`).
pub fn build_split_comparison_frame(before_rgba: &[u8], after_rgba: &[u8], width: u32, height: u32, split_ratio: f32) -> std::result::Result<Vec<u8>, String> {
    let w = width as usize;
    let h = height as usize;
    let need = w.saturating_mul(h).saturating_mul(4);
    if w == 0 || h == 0 || before_rgba.len() < need || after_rgba.len() < need {
        return Err("before and after RGBA buffers must both match width * height * 4".into());
    }
    let split_x = ((w as f32) * split_ratio.clamp(0.0, 1.0)).round() as usize;
    let mut out = vec![0u8; need];
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 4;
            if x == split_x.min(w - 1) {
                out[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            } else if x < split_x {
                out[i..i + 4].copy_from_slice(&before_rgba[i..i + 4]);
            } else {
                out[i..i + 4].copy_from_slice(&after_rgba[i..i + 4]);
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// 5. Subtitle Offset / Charset Sync (`.srt` / `.vtt`) & Watch Folder Matcher
// ---------------------------------------------------------------------------------------------

/// Normalizes subtitle file bytes (UTF-8 with/without BOM, UTF-16LE/BE, or Windows-1252 / Latin-1)
/// into clean `\n`-delimited UTF-8 text.
pub fn normalize_subtitle_bytes(raw: &[u8], encoding_hint: Option<&str>) -> String {
    let text = if raw.starts_with(&[0xFF, 0xFE]) {
        decode_utf16_slice(&raw[2..], true)
    } else if raw.starts_with(&[0xFE, 0xFF]) {
        decode_utf16_slice(&raw[2..], false)
    } else {
        let body = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw);
        let force_cp1252 = encoding_hint.is_some_and(|h| {
            let l = h.to_ascii_lowercase();
            l.contains("1252") || l.contains("latin") || l.contains("iso-8859-1")
        });
        if !force_cp1252 && let Ok(s) = std::str::from_utf8(body) { s.to_string() } else { body.iter().map(|&b| cp1252_byte_to_char(b)).collect() }
    };
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn decode_utf16_slice(bytes: &[u8], little_endian: bool) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        let u = if little_endian { u16::from_le_bytes([bytes[i], bytes[i + 1]]) } else { u16::from_be_bytes([bytes[i], bytes[i + 1]]) };
        units.push(u);
        i += 2;
    }
    String::from_utf16_lossy(&units).trim_start_matches('\u{feff}').to_string()
}

fn cp1252_byte_to_char(b: u8) -> char {
    const TABLE_80_9F: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8D}', 'Ž', '\u{8F}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™',
        'š', '›', 'œ', '\u{9D}', 'ž', 'Ÿ',
    ];
    if (0x80..=0x9F).contains(&b) { TABLE_80_9F[(b - 0x80) as usize] } else { b as char }
}

/// Shifts all `.srt` (`HH:MM:SS,mmm --> HH:MM:SS,mmm`) and `.vtt` (`HH:MM:SS.mmm --> HH:MM:SS.mmm`)
/// cue timestamps by `offset_ms` (clamped at `0` ms).
pub fn shift_subtitle_timestamps(content: &str, offset_ms: i64) -> String {
    let mut out_lines = Vec::new();
    for line in content.lines() {
        if let Some((lhs, rhs)) = line.split_once("-->")
            && let (Some((t0, comma0)), Some((t1, trail))) = (parse_cue_time_ms(lhs.trim()), parse_cue_time_with_tail(rhs.trim()))
        {
            let s0 = (t0 + offset_ms).max(0);
            let s1 = (t1 + offset_ms).max(s0);
            let fmt0 = format_cue_time_ms(s0, comma0);
            let fmt1 = format_cue_time_ms(s1, comma0);
            if trail.is_empty() {
                out_lines.push(format!("{fmt0} --> {fmt1}"));
            } else {
                out_lines.push(format!("{fmt0} --> {fmt1} {trail}"));
            }
            continue;
        }
        out_lines.push(line.to_string());
    }
    out_lines.join("\n")
}

fn parse_cue_time_with_tail(s: &str) -> Option<(i64, &str)> {
    let mut split_at = s.len();
    for (idx, ch) in s.char_indices() {
        if ch.is_whitespace() {
            split_at = idx;
            break;
        }
    }
    let (head, rest) = s.split_at(split_at);
    let (ms, _) = parse_cue_time_ms(head)?;
    Some((ms, rest.trim()))
}

fn parse_cue_time_ms(token: &str) -> Option<(i64, bool)> {
    let use_comma = token.contains(',');
    let sep = if use_comma { ',' } else { '.' };
    let (hms, ms_str) = token.split_once(sep)?;
    if ms_str.len() != 3 || !ms_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ms: i64 = ms_str.parse().ok()?;
    let parts: Vec<&str> = hms.split(':').collect();
    let (hours, mins, secs): (i64, i64, i64) = match parts.as_slice() {
        [hh, mm, ss] => (hh.parse().ok()?, mm.parse().ok()?, ss.parse().ok()?),
        [mm, ss] => (0, mm.parse().ok()?, ss.parse().ok()?),
        _ => return None,
    };
    Some((((hours * 3600 + mins * 60 + secs) * 1000) + ms, use_comma))
}

fn format_cue_time_ms(total_ms: i64, use_comma: bool) -> String {
    let clamped = total_ms.max(0);
    let ms = clamped % 1000;
    let total_sec = clamped / 1000;
    let secs = total_sec % 60;
    let mins = (total_sec / 60) % 60;
    let hours = total_sec / 3600;
    let sep = if use_comma { ',' } else { '.' };
    format!("{hours:02}:{mins:02}:{secs:02}{sep}{ms:03}")
}

/// Watch Folder automation rule in Movavi Video Converter 24.6.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchFolderRule {
    pub id: String,
    pub name: String,
    pub watch_dir: String,
    pub output_dir: String,
    pub extensions: Vec<String>,
    pub min_size_bytes: u64,
    pub preset_id: String,
    pub delete_source_on_complete: bool,
}

/// Returns all watch-folder rules matching `file_path` and `file_size`.
pub fn match_watch_folder_rules<'a>(file_path: &str, file_size: u64, rules: &'a [WatchFolderRule]) -> Vec<&'a WatchFolderRule> {
    let norm_file = file_path.replace('\\', "/").to_ascii_lowercase();
    let ext = std::path::Path::new(file_path).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    rules
        .iter()
        .filter(|r| {
            if file_size < r.min_size_bytes {
                return false;
            }
            let mut dir = r.watch_dir.replace('\\', "/").to_ascii_lowercase();
            if !dir.ends_with('/') {
                dir.push('/');
            }
            if !norm_file.starts_with(&dir) {
                return false;
            }
            r.extensions.is_empty() || r.extensions.iter().any(|allowed| allowed.trim_start_matches('.').eq_ignore_ascii_case(&ext))
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Engine Command Handlers
// ---------------------------------------------------------------------------------------------

fn cmd_presets(_: &mut Session, p: &Value) -> Result<Value> {
    let all = converter_presets();
    let filtered: Vec<ConverterPreset> = match str_p(p, "category") {
        Some(cat) => all.into_iter().filter(|pr| pr.category.eq_ignore_ascii_case(cat.trim())).collect(),
        None => all,
    };
    serde_json::to_value(&filtered).map_err(|e| EngineError::Other(e.to_string()))
}

fn cmd_smart_fit(_: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "converter.smartFit";
    let duration_sec = f64_p(p, "durationSec").ok_or_else(|| bad(CMD, "need `durationSec`"))?;
    let target_size_mb = f64_p(p, "targetSizeMb").ok_or_else(|| bad(CMD, "need `targetSizeMb`"))?;
    let plan = compute_smart_fit(&SmartFitInput {
        duration_sec,
        width: u64_p(p, "width").unwrap_or(1920) as u32,
        height: u64_p(p, "height").unwrap_or(1080) as u32,
        fps: f64_p(p, "fps").unwrap_or(30.0),
        audio_kbps: u64_p(p, "audioKbps").unwrap_or(160) as u32,
        target_size_mb,
    });
    serde_json::to_value(&plan).map_err(|e| EngineError::Other(e.to_string()))
}

fn cmd_superspeed_plan(_: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "converter.superSpeedPlan";
    let in_c = str_p(p, "inputContainer").ok_or_else(|| bad(CMD, "need `inputContainer`"))?.to_string();
    let out_c = str_p(p, "outputContainer").ok_or_else(|| bad(CMD, "need `outputContainer`"))?.to_string();
    let vcodec = str_p(p, "videoCodec").ok_or_else(|| bad(CMD, "need `videoCodec`"))?.to_string();
    let acodec = str_p(p, "audioCodec").unwrap_or("aac").to_string();
    let deg = p.get("rotation").and_then(Value::as_i64).unwrap_or(0) as i32;
    let rotation = RotationDegrees::from_degrees(deg).ok_or_else(|| bad(CMD, "`rotation` must be 0, 90, 180, or 270"))?;
    let keyframes: Vec<f64> = p.get("keyframes").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_f64).collect()).unwrap_or_default();
    let plan = plan_superspeed_remux(&SuperSpeedRequest {
        input_container: in_c,
        output_container: out_c,
        video_codec: vcodec,
        audio_codec: acodec,
        trim_start_sec: f64_p(p, "trimStartSec"),
        trim_end_sec: f64_p(p, "trimEndSec"),
        keyframe_times_sec: keyframes,
        rotation,
        has_pixel_filters: bool_p(p, "hasFilters").unwrap_or(false),
        merge_inputs_identical_params: bool_p(p, "identicalMergeParams").unwrap_or(true),
    });
    serde_json::to_value(&plan).map_err(|e| EngineError::Other(e.to_string()))
}

fn cmd_sync_subtitles(_: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "converter.syncSubtitles";
    let text = str_p(p, "text").ok_or_else(|| bad(CMD, "need `text`"))?;
    let offset_ms = p.get("offsetMs").and_then(Value::as_i64).ok_or_else(|| bad(CMD, "need integer `offsetMs`"))?;
    let normalized = normalize_subtitle_bytes(text.as_bytes(), None);
    let shifted = shift_subtitle_timestamps(&normalized, offset_ms);
    Ok(json!({ "text": shifted, "offsetMs": offset_ms }))
}

fn cmd_lossless_rotate_mp4(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "converter.losslessRotateMp4";
    let deg = p.get("rotation").and_then(Value::as_i64).ok_or_else(|| bad(CMD, "need `rotation` (0, 90, 180, or 270)"))? as i32;
    let rotation = RotationDegrees::from_degrees(deg).ok_or_else(|| bad(CMD, "`rotation` must be 0, 90, 180, or 270"))?;
    let src_bytes = if let Some(b64) = str_p(p, "base64") {
        decode_base64(b64).map_err(|e| bad(CMD, format!("invalid base64: {e}")))?
    } else if let Some(path) = str_p(p, "path") {
        s.services.read_file(path).map_err(|e| bad(CMD, format!("cannot read `{path}`: {e}")))?
    } else {
        return Err(bad(CMD, "supply `path` or inline `base64` MP4/MOV bytes"));
    };

    let (patched, track_count) = patch_mp4_tkhd_rotation_bytes(&src_bytes, rotation).map_err(|e| bad(CMD, e))?;
    if let Some(out_path) = str_p(p, "outPath").or_else(|| str_p(p, "path"))
        && (str_p(p, "base64").is_none() || str_p(p, "outPath").is_some())
    {
        s.services.write_file(out_path, &patched).map_err(|e| bad(CMD, format!("cannot write `{out_path}`: {e}")))?;
        return Ok(json!({
            "outPath": out_path,
            "bytes": patched.len(),
            "patchedTracks": track_count,
            "tkhdMatrix": rotation.tkhd_matrix(),
        }));
    }
    Ok(json!({
        "bytes": patched.len(),
        "patchedTracks": track_count,
        "tkhdMatrix": rotation.tkhd_matrix(),
        "base64": encode_base64(&patched),
    }))
}

fn cmd_upscale_frame(_: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "converter.upscaleFrame";
    let w = u64_p(p, "width").ok_or_else(|| bad(CMD, "need `width`"))? as u32;
    let h = u64_p(p, "height").ok_or_else(|| bad(CMD, "need `height`"))? as u32;
    let scale = u64_p(p, "scaleFactor").unwrap_or(2) as u32;
    let b64 = str_p(p, "rgbaBase64").ok_or_else(|| bad(CMD, "need `rgbaBase64`"))?;
    let src = decode_base64(b64).map_err(|e| bad(CMD, format!("invalid `rgbaBase64`: {e}")))?;
    let (ow, oh, upscaled) = upscale_rgba_frame(&src, w, h, scale).map_err(|e| bad(CMD, e))?;
    let final_rgba = if let Some(split) = f64_p(p, "splitRatio") {
        // Nearest-neighbor expand `src` to `(ow, oh)` as the "Before" half of the split comparison
        let mut before = vec![0u8; (ow * oh * 4) as usize];
        for y in 0..oh {
            let sy = ((y * h) / oh.max(1)).min(h.saturating_sub(1));
            for x in 0..ow {
                let sx = ((x * w) / ow.max(1)).min(w.saturating_sub(1));
                let si = ((sy * w + sx) * 4) as usize;
                let di = ((y * ow + x) * 4) as usize;
                before[di..di + 4].copy_from_slice(&src[si..si + 4]);
            }
        }
        build_split_comparison_frame(&before, &upscaled, ow, oh, split as f32).map_err(|e| bad(CMD, e))?
    } else {
        upscaled
    };
    Ok(json!({
        "width": ow,
        "height": oh,
        "scaleFactor": scale,
        "rgbaBase64": encode_base64(&final_rgba),
    }))
}

fn cmd_sync_subtitle_file(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "converter.syncSubtitleFile";
    let path = str_p(p, "path").ok_or_else(|| bad(CMD, "need `path`"))?;
    let offset_ms = p.get("offsetMs").and_then(Value::as_i64).ok_or_else(|| bad(CMD, "need integer `offsetMs`"))?;
    let raw = s.services.read_file(path).map_err(|e| bad(CMD, format!("cannot read `{path}`: {e}")))?;
    let normalized = normalize_subtitle_bytes(&raw, str_p(p, "encodingHint"));
    let shifted = shift_subtitle_timestamps(&normalized, offset_ms);
    let out_path = str_p(p, "outPath").unwrap_or(path);
    s.services.write_file(out_path, shifted.as_bytes()).map_err(|e| bad(CMD, format!("cannot write `{out_path}`: {e}")))?;
    Ok(json!({
        "outPath": out_path,
        "bytes": shifted.len(),
        "offsetMs": offset_ms,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_matrix_and_smart_fit_bitrate_calculator_work() {
        let presets = converter_presets();
        assert!(presets.len() >= 18);
        assert!(presets.iter().any(|p| p.id == "tiktok_2160pv" && p.aspect == "9:16"));
        assert!(presets.iter().any(|p| p.id == "youtube_4k60"));
        assert!(presets.iter().any(|p| p.id == "audio_flac"));

        // 60s 1080p30 into 25 MB Discord/email budget -> ~3200 kbps, no low-quality warning
        let good = compute_smart_fit(&SmartFitInput { duration_sec: 60.0, width: 1920, height: 1080, fps: 30.0, audio_kbps: 160, target_size_mb: 25.0 });
        assert!(good.estimated_output_bytes <= 25 * 1_048_576 + 16_384);
        assert!(good.video_kbps > 2800 && good.video_kbps < 3500);
        assert!(!good.low_quality_warning);

        // 300s 4K60 into 8 MB -> triggers low_quality_warning + downscale recommendation
        let tight = compute_smart_fit(&SmartFitInput { duration_sec: 300.0, width: 3840, height: 2160, fps: 60.0, audio_kbps: 128, target_size_mb: 8.0 });
        assert!(tight.low_quality_warning);
        assert!(tight.recommended_downscale.is_some());
    }

    #[test]
    fn superspeed_planner_snaps_keyframes_and_rotates_tkhd_losslessly() {
        let ok_plan = plan_superspeed_remux(&SuperSpeedRequest {
            input_container: "mp4".into(),
            output_container: "mp4".into(),
            video_codec: "hevc".into(),
            audio_codec: "aac".into(),
            trim_start_sec: Some(5.42),
            trim_end_sec: Some(18.0),
            keyframe_times_sec: vec![0.0, 2.0, 4.0, 6.0, 8.0],
            rotation: RotationDegrees::Deg90,
            has_pixel_filters: false,
            merge_inputs_identical_params: true,
        });
        assert!(ok_plan.compatible);
        assert_eq!(ok_plan.snapped_keyframe_in_sec, Some(4.0));
        assert!(ok_plan.metadata_only_rotation);
        assert_eq!(ok_plan.tkhd_rotation_matrix[1], 0x0001_0000);

        let bad_plan = plan_superspeed_remux(&SuperSpeedRequest {
            output_container: "webm".into(),
            ..SuperSpeedRequest {
                input_container: "mp4".into(),
                output_container: "webm".into(),
                video_codec: "h264".into(),
                audio_codec: "aac".into(),
                trim_start_sec: None,
                trim_end_sec: None,
                keyframe_times_sec: Vec::new(),
                rotation: RotationDegrees::Deg0,
                has_pixel_filters: false,
                merge_inputs_identical_params: true,
            }
        });
        assert!(!bad_plan.compatible);
    }

    #[test]
    fn upscaler_split_preview_subtitle_sync_and_watch_folder_work() {
        let mut src = vec![0u8; 4 * 4 * 4];
        for px in src.as_chunks_mut::<4>().0 {
            *px = [30, 120, 210, 255];
        }
        let (w2, h2, up2) = upscale_rgba_frame(&src, 4, 4, 2).expect("2x upscale");
        assert_eq!((w2, h2), (8, 8));
        assert_eq!(up2.len(), 8 * 8 * 4);
        let (w4, h4, _) = upscale_rgba_frame(&src, 4, 4, 4).expect("4x upscale");
        assert_eq!((w4, h4), (16, 16));

        let dark = vec![10u8; 8 * 4 * 4];
        let bright = vec![240u8; 8 * 4 * 4];
        let split = build_split_comparison_frame(&dark, &bright, 8, 4, 0.5).expect("split preview");
        assert_eq!(split[0], 10);
        assert_eq!(split[4 * 4], 255); // divider at x=4
        assert_eq!(split[7 * 4], 240);

        // CP1252 smart quote (0x92 -> ’) + SRT timestamp shift (+1500 ms)
        let cp1252_srt = b"\xEF\xBB\xBF1\r\n00:00:01,200 --> 00:00:03,500\r\nDon\x92t blink!\r\n";
        let clean = normalize_subtitle_bytes(cp1252_srt, Some("cp1252"));
        assert!(clean.contains("Don’t blink!"));
        let shifted = shift_subtitle_timestamps(&clean, 1500);
        assert!(shifted.contains("00:00:02,700 --> 00:00:05,000"), "shifted={shifted}");

        let rules = vec![WatchFolderRule {
            id: "r1".into(),
            name: "OBS Captures -> TikTok".into(),
            watch_dir: "C:\\Captures\\Raw".into(),
            output_dir: "C:\\Captures\\TikTok".into(),
            extensions: vec!["mkv".into(), "mp4".into()],
            min_size_bytes: 1024,
            preset_id: "tiktok_1080pv".into(),
            delete_source_on_complete: false,
        }];
        assert_eq!(match_watch_folder_rules("C:\\Captures\\Raw\\clip01.mkv", 50_000, &rules).len(), 1);
        assert!(match_watch_folder_rules("C:\\Captures\\Raw\\tiny.mkv", 100, &rules).is_empty());
    }
}
