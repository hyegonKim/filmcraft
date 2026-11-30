//! Cross-platform Adobe Premiere Pro `.prm`, After Effects `.aex`, OpenFX `.ofx` C++ binary video
//! effect host, and `.clap` / `.vst3` / Audition `.amio` C++ audio DLL host for FilmCraft
//! (`"native_adobe_plugin"`).
//!
//! Executes 64-bit PE32+ (`x86_64` / `ARM64`), Mach-O / Universal (`arm64` / `x86_64`), and ELF64
//! (`x86_64` / `AArch64` `.so`) C++ plug-in binaries (including multi-DLL companion libraries)
//! inside [`crate::native_vm`] with zero JIT (`W^X` compliant on iOS, Android, macOS, Linux,
//! Windows, and `wasm32-unknown-unknown`) and caches initialized VM host instances across frames.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use filmcraft_color::{linear_to_srgb, srgb_to_linear};
use filmcraft_project::{DctlParamKind, DctlUiParam, EffectInstance, PluginKind, ProjectPlugin, decode_base64};
use serde::{Deserialize, Serialize};

use crate::effects::{FxCtx, f, text};
use crate::image::Image;
pub use crate::native_vm::AudioDllSummary;
use crate::native_vm::{
    AeParamKind, AeParamSpec, AePrmHost, AudioDllHost, GuestArch, GuestOs, Limits, OfxHostRuntime, OfxParamSpec, PluginFormat, RgbaFrame, inspect_plugin_binary,
};

const MAX_CACHED_HOSTS: usize = 16;
#[cfg(not(target_arch = "wasm32"))]
const MAX_NATIVE_BINARY_BYTES: u64 = 64 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HostCacheKey {
    hash: u64,
    len: usize,
    format: PluginFormat,
}

type SharedHost = Arc<Mutex<AePrmHost>>;
type SharedOfxHost = Arc<OfxHostRuntime>;
type SharedAudioHost = Arc<AudioDllHost>;

fn host_cache() -> &'static Mutex<VecDeque<(HostCacheKey, SharedHost)>> {
    static CACHE: OnceLock<Mutex<VecDeque<(HostCacheKey, SharedHost)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::with_capacity(MAX_CACHED_HOSTS)))
}

fn ofx_host_cache() -> &'static Mutex<VecDeque<(HostCacheKey, SharedOfxHost)>> {
    static CACHE: OnceLock<Mutex<VecDeque<(HostCacheKey, SharedOfxHost)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::with_capacity(MAX_CACHED_HOSTS)))
}

fn audio_host_cache() -> &'static Mutex<VecDeque<(HostCacheKey, SharedAudioHost)>> {
    static CACHE: OnceLock<Mutex<VecDeque<(HostCacheKey, SharedAudioHost)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::with_capacity(MAX_CACHED_HOSTS)))
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn lru_get<V: Clone>(cache: &Mutex<VecDeque<(HostCacheKey, V)>>, key: HostCacheKey) -> Option<V> {
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    let pos = guard.iter().position(|(k, _)| *k == key)?;
    let entry = guard.remove(pos)?;
    let val = entry.1.clone();
    guard.push_back(entry);
    Some(val)
}

fn lru_put<V: Clone>(cache: &Mutex<VecDeque<(HostCacheKey, V)>>, key: HostCacheKey, val: V) -> V {
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = guard.iter().position(|(k, _)| *k == key)
        && let Some(entry) = guard.remove(pos)
    {
        let existing = entry.1.clone();
        guard.push_back(entry);
        return existing;
    }
    if guard.len() >= MAX_CACHED_HOSTS {
        let _ = guard.pop_front();
    }
    guard.push_back((key, val.clone()));
    val
}

fn cached_host_for(bytes: &[u8], file_hint: Option<&str>) -> Result<SharedHost, String> {
    let fmt = file_hint.and_then(PluginFormat::from_extension).unwrap_or(PluginFormat::AfterEffectsAex);
    let key = HostCacheKey { hash: fnv1a64(bytes), len: bytes.len(), format: fmt };
    if let Some(hit) = lru_get(host_cache(), key) {
        return Ok(hit);
    }
    let loaded = AePrmHost::from_bytes(bytes.to_vec(), file_hint, Limits::default()).map_err(|e| e.to_string())?;
    Ok(lru_put(host_cache(), key, Arc::new(Mutex::new(loaded))))
}

fn cached_ofx_host_for(bytes: &[u8], file_hint: Option<&str>) -> Result<SharedOfxHost, String> {
    let key = HostCacheKey { hash: fnv1a64(bytes), len: bytes.len(), format: PluginFormat::OpenFx };
    if let Some(hit) = lru_get(ofx_host_cache(), key) {
        return Ok(hit);
    }
    let loaded = OfxHostRuntime::from_bytes(bytes.to_vec(), file_hint, Limits::default()).map_err(|e| e.to_string())?;
    Ok(lru_put(ofx_host_cache(), key, Arc::new(loaded)))
}

fn cached_audio_host_for(bytes: &[u8], file_hint: Option<&str>) -> Result<SharedAudioHost, String> {
    let fmt = file_hint.and_then(PluginFormat::from_extension).unwrap_or(PluginFormat::ClapAudio);
    let key = HostCacheKey { hash: fnv1a64(bytes), len: bytes.len(), format: fmt };
    if let Some(hit) = lru_get(audio_host_cache(), key) {
        return Ok(hit);
    }
    let loaded = AudioDllHost::from_bytes(bytes.to_vec(), file_hint, Limits::default()).map_err(|e| e.to_string())?;
    Ok(lru_put(audio_host_cache(), key, Arc::new(loaded)))
}

fn is_openfx_binary(bytes: &[u8], file_hint: Option<&str>) -> bool {
    if let Some(h) = file_hint {
        let lower = h.trim().to_ascii_lowercase();
        if lower.ends_with(".ofx") || lower.contains(".ofx.bundle") {
            return true;
        }
    }
    if let Ok(desc) = inspect_plugin_binary(bytes, file_hint) {
        if desc.plugin_format == PluginFormat::OpenFx {
            return true;
        }
        if desc.exported_symbols.iter().any(|s| s == "OfxGetPlugin" || s == "_OfxGetPlugin") {
            return true;
        }
    }
    false
}

/// Static + `PF_Cmd_PARAMS_SETUP` / OpenFX `DescribeInContext` inspection summary for a `.prm`,
/// `.aex`, or `.ofx` C++ binary video plug-in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeAdobePluginSummary {
    pub name: String,
    pub category: String,
    pub match_name: String,
    pub kind: PluginKind,
    pub arch: GuestArch,
    pub guest_os: GuestOs,
    pub entrypoint_symbol: String,
    pub ui_params: Vec<DctlUiParam>,
    pub ae_params: Vec<AeParamSpec>,
}

/// Validates and inspects a compiled `.prm`, `.aex`, or OpenFX `.ofx` C++ binary plug-in on any target platform.
pub fn inspect_native_adobe_plugin(bytes: &[u8], file_hint: Option<&str>) -> Result<NativeAdobePluginSummary, String> {
    if is_openfx_binary(bytes, file_hint) {
        return inspect_openfx_plugin(bytes, file_hint);
    }
    let host = AePrmHost::from_bytes(bytes.to_vec(), file_hint, Limits::default()).map_err(|e| e.to_string())?;
    let desc = host.descriptor();
    let fallback_name = file_hint
        .and_then(|h| Path::new(h).file_stem())
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Adobe C++ Plug-in".to_string());
    let name = if !desc.pipl.name.trim().is_empty() { desc.pipl.name.trim().to_string() } else { fallback_name };
    let category = if !desc.pipl.category.trim().is_empty() { desc.pipl.category.trim().to_string() } else { "Adobe Plug-ins".to_string() };
    let kind = match desc.plugin_format {
        PluginFormat::PremierePrm => PluginKind::NativePremierePrm,
        _ => PluginKind::NativeAfterEffectsAex,
    };
    let ae_params = host.params().to_vec();
    let ui_params = ae_params.iter().enumerate().map(|(i, sp)| ae_spec_to_ui_param(i, sp)).collect();
    Ok(NativeAdobePluginSummary {
        name,
        category,
        match_name: desc.pipl.match_name.clone(),
        kind,
        arch: desc.arch,
        guest_os: desc.guest_os,
        entrypoint_symbol: desc.entrypoint_symbol.clone(),
        ui_params,
        ae_params,
    })
}

fn inspect_openfx_plugin(bytes: &[u8], file_hint: Option<&str>) -> Result<NativeAdobePluginSummary, String> {
    let host = OfxHostRuntime::from_bytes(bytes.to_vec(), file_hint, Limits::default()).map_err(|e| e.to_string())?;
    let sum = host.summary();
    let hint_stem = file_hint
        .and_then(|h| Path::new(h).file_stem())
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.trim().is_empty() && s != "inline" && s != "plugin");
    let id_tail = sum
        .plugin_identifier
        .rsplit(['.', ':', '/'])
        .find(|seg| !seg.trim().is_empty() && !seg.eq_ignore_ascii_case("ofx") && !seg.eq_ignore_ascii_case("plugin"))
        .map(str::to_string);
    let name = hint_stem.or(id_tail).unwrap_or_else(|| "OpenFX C++ Plug-in".to_string());
    let ui_params = sum.params.iter().enumerate().map(|(i, sp)| ofx_spec_to_ui_param(i, sp)).collect();
    Ok(NativeAdobePluginSummary {
        name,
        category: "OpenFX Plug-ins".to_string(),
        match_name: sum.plugin_identifier.clone(),
        kind: PluginKind::OpenFxVideo,
        arch: sum.arch,
        guest_os: sum.guest_os,
        entrypoint_symbol: "OfxGetPlugin".to_string(),
        ui_params,
        ae_params: Vec::new(),
    })
}

/// Validates and inspects a compiled C/C++ `.clap`, `.vst3`, or Audition `.amio` audio plug-in binary.
pub fn inspect_native_audio_dll(bytes: &[u8], file_hint: Option<&str>) -> Result<AudioDllSummary, String> {
    let host = cached_audio_host_for(bytes, file_hint)?;
    Ok(host.summary().clone())
}

/// Processes planar `f32` audio channels (`[channel][frame]`) through a compiled `.clap`, `.vst3`,
/// or Audition `.amio` C/C++ audio DLL inside the zero-JIT sandboxed VM.
pub fn process_native_audio_dll(bytes: &[u8], file_hint: Option<&str>, inputs: &[Vec<f32>], sample_rate: f64) -> Result<Vec<Vec<f32>>, String> {
    let sr = if sample_rate.is_finite() && sample_rate > 0.0 { sample_rate } else { 48_000.0 };
    let host = cached_audio_host_for(bytes, file_hint)?;
    let mut outputs = host.process_f32(inputs, sr).map_err(|e| e.to_string())?;
    for chan in &mut outputs {
        for sample in chan.iter_mut() {
            if !sample.is_finite() {
                *sample = 0.0;
            }
        }
    }
    Ok(outputs)
}

fn sanitize_ident(raw: &str, idx: usize) -> String {
    let clean: String =
        raw.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect::<String>().trim_matches('_').to_string();
    if clean.is_empty() { format!("p{}", idx + 1) } else { clean }
}

fn ae_spec_to_ui_param(idx: usize, sp: &AeParamSpec) -> DctlUiParam {
    let name = sanitize_ident(&sp.name, idx);
    let label = if sp.name.trim().is_empty() { format!("Param {}", idx + 1) } else { sp.name.clone() };
    let kind = match &sp.kind {
        AeParamKind::Slider { default, min, max } => {
            let lo = if min.is_finite() { *min as f32 } else { 0.0 };
            let hi = if max.is_finite() && (*max as f32) > lo { *max as f32 } else { lo + 100.0 };
            let def = if default.is_finite() { (*default as f32).clamp(lo, hi) } else { lo };
            DctlParamKind::Float { default: def, min: lo, max: hi, step: 0.01 }
        }
        AeParamKind::Angle { default } => {
            let def = if default.is_finite() { *default as f32 } else { 0.0 };
            DctlParamKind::Float { default: def, min: -360.0, max: 360.0, step: 0.5 }
        }
        AeParamKind::Checkbox { default } => DctlParamKind::Bool { default: *default },
        AeParamKind::Popup { default, count } => {
            let n = (*count).clamp(1, 64) as usize;
            let ids: Vec<String> = (1..=n).map(|i| format!("OPT_{i}")).collect();
            let labels: Vec<String> = (1..=n).map(|i| format!("Option {i}")).collect();
            DctlParamKind::Combo { default: (*default as usize).min(n - 1), ids, labels }
        }
        AeParamKind::Color { default } => DctlParamKind::Color { default: [default[0] as f32, default[1] as f32, default[2] as f32] },
        AeParamKind::Point { default } => DctlParamKind::Float { default: default[0] as f32, min: -4096.0, max: 4096.0, step: 1.0 },
    };
    DctlUiParam { name, label, kind }
}

fn ofx_spec_to_ui_param(idx: usize, sp: &OfxParamSpec) -> DctlUiParam {
    let name = sanitize_ident(&sp.name, idx);
    let label = if sp.name.trim().is_empty() { format!("Param {}", idx + 1) } else { sp.name.clone() };
    let def0 = sp.default_values.first().copied().filter(|v| v.is_finite()).unwrap_or(1.0);
    let kind = match sp.param_type.as_str() {
        "OfxParamTypeBoolean" => DctlParamKind::Bool { default: def0 != 0.0 },
        "OfxParamTypeChoice" => {
            let ids: Vec<String> = (1..=8).map(|i| format!("OPT_{i}")).collect();
            let labels: Vec<String> = (1..=8).map(|i| format!("Option {i}")).collect();
            DctlParamKind::Combo { default: (def0.max(0.0) as usize).min(7), ids, labels }
        }
        "OfxParamTypeInteger" => DctlParamKind::Int { default: def0.round() as i32, min: -1000, max: 1000, step: 1 },
        "OfxParamTypeRGB" | "OfxParamTypeRGBA" => {
            let r = (def0 as f32).clamp(0.0, 1.0);
            let g = sp.default_values.get(1).copied().filter(|v| v.is_finite()).map_or(r, |v| (v as f32).clamp(0.0, 1.0));
            let b = sp.default_values.get(2).copied().filter(|v| v.is_finite()).map_or(r, |v| (v as f32).clamp(0.0, 1.0));
            DctlParamKind::Color { default: [r, g, b] }
        }
        _ => {
            let def = def0 as f32;
            let lo = def.min(0.0);
            let hi = def.max(10.0);
            DctlParamKind::Float { default: def, min: lo, max: hi, step: 0.01 }
        }
    };
    DctlUiParam { name, label, kind }
}

#[cfg(not(target_arch = "wasm32"))]
fn read_bounded_disk_binary(path_str: &str) -> Option<Vec<u8>> {
    let path = Path::new(path_str);
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_NATIVE_BINARY_BYTES {
        return None;
    }
    std::fs::read(path).ok()
}

#[cfg(target_arch = "wasm32")]
fn read_bounded_disk_binary(_path_str: &str) -> Option<Vec<u8>> {
    None
}

fn resolve_plugin_bytes(plug: &ProjectPlugin) -> Option<(Vec<u8>, String)> {
    let default_hint = match plug.kind {
        PluginKind::NativePremierePrm => "plugin.prm",
        PluginKind::OpenFxVideo | PluginKind::OpenFxTransition => "plugin.ofx",
        _ => "plugin.aex",
    };
    let hint = plug.source_path.clone().or_else(|| plug.binary_path.as_deref().map(str::to_string)).unwrap_or_else(|| default_hint.to_string());
    if let Some(b64) = plug.binary_base64.as_deref()
        && !b64.trim().is_empty()
        && let Ok(bytes) = decode_base64(b64)
    {
        return Some((bytes, hint));
    }
    if let Some(bpath) = plug.binary_path.as_deref().or(plug.source_path.as_deref())
        && let Some(bytes) = read_bounded_disk_binary(bpath)
    {
        return Some((bytes, hint));
    }
    None
}

fn resolve_effect_binary(e: &EffectInstance, cx: &FxCtx) -> Option<(Vec<u8>, String)> {
    let pref = text(e, "plugin_ref").trim();
    if pref.is_empty() {
        return None;
    }
    if let Some(id) = pref.strip_prefix("plugin:") {
        let plug = cx.project?.plugins.iter().find(|p| p.id == id)?;
        if !plug.enabled {
            return None;
        }
        return resolve_plugin_bytes(plug);
    }
    if let Some(b64) = pref.strip_prefix("base64:") {
        let bytes = decode_base64(b64).ok()?;
        let hint = if is_openfx_binary(&bytes, None) { "inline.ofx" } else { "inline.aex" };
        return Some((bytes, hint.into()));
    }
    let bytes = read_bounded_disk_binary(pref)?;
    Some((bytes, pref.to_string()))
}

fn read_slot_or(e: &EffectInstance, cx: &FxCtx, slot_idx: usize, fallback: f64) -> f64 {
    const SLOTS: [&str; 8] = ["p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8"];
    SLOTS.get(slot_idx).and_then(|&pid| e.param(pid).map(|_| e.f64_at(pid, cx.t))).unwrap_or(fallback)
}

fn flatten_clip_params(e: &EffectInstance, cx: &FxCtx, specs: &[AeParamSpec]) -> Vec<f64> {
    let mut out = Vec::new();
    let mut slot_idx = 0usize;
    for spec in specs {
        match &spec.kind {
            AeParamKind::Slider { default, .. } | AeParamKind::Angle { default } => {
                out.push(read_slot_or(e, cx, slot_idx, *default));
                slot_idx += 1;
            }
            AeParamKind::Checkbox { default } => {
                out.push(read_slot_or(e, cx, slot_idx, if *default { 1.0 } else { 0.0 }));
                slot_idx += 1;
            }
            AeParamKind::Popup { default, .. } => {
                out.push(read_slot_or(e, cx, slot_idx, f64::from(*default)));
                slot_idx += 1;
            }
            AeParamKind::Color { default } => {
                let r = read_slot_or(e, cx, slot_idx, default[0]);
                let g = read_slot_or(e, cx, slot_idx + 1, default[1]);
                let b = read_slot_or(e, cx, slot_idx + 2, default[2]);
                slot_idx += 3;
                out.extend_from_slice(&[r, g, b]);
            }
            AeParamKind::Point { default } => {
                let x = read_slot_or(e, cx, slot_idx, default[0]);
                let y = read_slot_or(e, cx, slot_idx + 1, default[1]);
                slot_idx += 2;
                out.push(x);
                out.push(y);
            }
        }
    }
    out
}

fn build_ofx_param_overrides(e: &EffectInstance, cx: &FxCtx, specs: &[OfxParamSpec]) -> Vec<(String, Vec<f64>)> {
    let mut out = Vec::with_capacity(specs.len());
    let mut slot_idx = 0usize;
    for spec in specs {
        let d0 = spec.default_values.first().copied().unwrap_or(1.0);
        let vals = match spec.param_type.as_str() {
            "OfxParamTypeRGB" | "OfxParamTypeRGBA" => {
                let r = read_slot_or(e, cx, slot_idx, d0);
                let g = read_slot_or(e, cx, slot_idx + 1, spec.default_values.get(1).copied().unwrap_or(d0));
                let b = read_slot_or(e, cx, slot_idx + 2, spec.default_values.get(2).copied().unwrap_or(d0));
                let a = spec.default_values.get(3).copied().unwrap_or(1.0);
                slot_idx += 3;
                vec![r, g, b, a]
            }
            t if t.ends_with("2D") => {
                let x = read_slot_or(e, cx, slot_idx, d0);
                let y = read_slot_or(e, cx, slot_idx + 1, spec.default_values.get(1).copied().unwrap_or(d0));
                slot_idx += 2;
                vec![x, y]
            }
            t if t.ends_with("3D") => {
                let x = read_slot_or(e, cx, slot_idx, d0);
                let y = read_slot_or(e, cx, slot_idx + 1, spec.default_values.get(1).copied().unwrap_or(0.0));
                let z = read_slot_or(e, cx, slot_idx + 2, spec.default_values.get(2).copied().unwrap_or(0.0));
                slot_idx += 3;
                vec![x, y, z]
            }
            _ => {
                let v = read_slot_or(e, cx, slot_idx, d0);
                slot_idx += 1;
                vec![v]
            }
        };
        out.push((spec.name.clone(), vals));
    }
    out
}

/// Applies `"native_adobe_plugin"` in-place on linear-light premultiplied `img` (routing OpenFX
/// `.ofx` binaries to [`OfxHostRuntime`] in linear `f32` space and `.prm`/`.aex` binaries to
/// [`AePrmHost`]).
pub fn apply(img: &mut Image, e: &EffectInstance, cx: &FxCtx) {
    let mix = (f(e, "mix", cx) / 100.0).clamp(0.0, 1.0);
    if mix <= 0.0 || img.w == 0 || img.h == 0 {
        return;
    }
    let Some((bytes, hint)) = resolve_effect_binary(e, cx) else { return };
    if is_openfx_binary(&bytes, Some(&hint)) {
        apply_openfx_linear(img, e, cx, &bytes, &hint, mix);
    } else {
        apply_ae_prm(img, e, cx, &bytes, &hint, mix);
    }
}

fn apply_openfx_linear(img: &mut Image, e: &EffectInstance, cx: &FxCtx, bytes: &[u8], hint: &str, mix: f32) {
    let Ok(ofx_host) = cached_ofx_host_for(bytes, Some(hint)) else { return };
    let mut in_pixels = Vec::with_capacity(img.w * img.h);
    for px in img.px.as_chunks::<4>().0 {
        let a = if px[3].is_finite() { px[3].clamp(0.0, 1.0) } else { 0.0 };
        if a > 1e-6 {
            let r = if px[0].is_finite() { px[0] / a } else { 0.0 };
            let g = if px[1].is_finite() { px[1] / a } else { 0.0 };
            let b = if px[2].is_finite() { px[2] / a } else { 0.0 };
            in_pixels.push([r, g, b, a]);
        } else {
            in_pixels.push([0.0; 4]);
        }
    }
    let Ok(rgba_in) = RgbaFrame::new(img.w as u32, img.h as u32, in_pixels) else { return };
    let overrides = build_ofx_param_overrides(e, cx, &ofx_host.summary().params);
    let fps = if cx.frame_rate.is_finite() && cx.frame_rate > 0.0 { cx.frame_rate } else { 24.0 };
    let Ok(out_frame) = ofx_host.render(&rgba_in, &overrides, cx.seconds * fps) else { return };

    for (dst, out_px) in img.px.as_chunks_mut::<4>().0.iter_mut().zip(out_frame.pixels.iter()) {
        let orig = *dst;
        let out_a = if out_px[3].is_finite() { out_px[3].clamp(0.0, 1.0) } else { 0.0 };
        let lin_r = (if out_px[0].is_finite() { out_px[0] } else { 0.0 }) * out_a;
        let lin_g = (if out_px[1].is_finite() { out_px[1] } else { 0.0 }) * out_a;
        let lin_b = (if out_px[2].is_finite() { out_px[2] } else { 0.0 }) * out_a;
        dst[0] = orig[0] * (1.0 - mix) + lin_r * mix;
        dst[1] = orig[1] * (1.0 - mix) + lin_g * mix;
        dst[2] = orig[2] * (1.0 - mix) + lin_b * mix;
        dst[3] = orig[3] * (1.0 - mix) + out_a * mix;
    }
}

fn apply_ae_prm(img: &mut Image, e: &EffectInstance, cx: &FxCtx, bytes: &[u8], hint: &str, mix: f32) {
    let Ok(shared_host) = cached_host_for(bytes, Some(hint)) else { return };
    let mut in_pixels = Vec::with_capacity(img.w * img.h);
    for px in img.px.as_chunks::<4>().0 {
        let a = if px[3].is_finite() { px[3].clamp(0.0, 1.0) } else { 0.0 };
        if a > 1e-6 {
            in_pixels.push([
                linear_to_srgb((px[0] / a).max(0.0)).clamp(0.0, 1.0),
                linear_to_srgb((px[1] / a).max(0.0)).clamp(0.0, 1.0),
                linear_to_srgb((px[2] / a).max(0.0)).clamp(0.0, 1.0),
                a,
            ]);
        } else {
            in_pixels.push([0.0; 4]);
        }
    }
    let Ok(rgba_in) = RgbaFrame::new(img.w as u32, img.h as u32, in_pixels) else { return };

    let out_frame = {
        let mut guard = shared_host.lock().unwrap_or_else(|err| err.into_inner());
        let flat_params = flatten_clip_params(e, cx, guard.params());
        let Ok(rendered) = guard.render_reusing_setup(&rgba_in, &flat_params, cx.seconds, cx.frame_rate) else {
            return;
        };
        rendered
    };

    for (dst, out_px) in img.px.as_chunks_mut::<4>().0.iter_mut().zip(out_frame.pixels.iter()) {
        let orig = *dst;
        let out_a = if out_px[3].is_finite() { out_px[3].clamp(0.0, 1.0) } else { 0.0 };
        let lin_r = srgb_to_linear(if out_px[0].is_finite() { out_px[0].clamp(0.0, 1.0) } else { 0.0 }) * out_a;
        let lin_g = srgb_to_linear(if out_px[1].is_finite() { out_px[1].clamp(0.0, 1.0) } else { 0.0 }) * out_a;
        let lin_b = srgb_to_linear(if out_px[2].is_finite() { out_px[2].clamp(0.0, 1.0) } else { 0.0 }) * out_a;
        dst[0] = orig[0] * (1.0 - mix) + lin_r * mix;
        dst[1] = orig[1] * (1.0 - mix) + lin_g * mix;
        dst[2] = orig[2] * (1.0 - mix) + lin_b * mix;
        dst[3] = orig[3] * (1.0 - mix) + out_a * mix;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use filmcraft_color::WorkingSpace;
    use filmcraft_project::{Param, ParamValue, PluginKind, Project, ProjectPlugin, encode_base64, find_effect};
    use filmcraft_time::Tick;

    use super::{cached_host_for, inspect_native_adobe_plugin, inspect_native_audio_dll, process_native_audio_dll};
    use crate::effects::{FxCtx, apply};
    use crate::image::Image;
    use crate::native_vm::PluginFormat;

    fn build_test_pe64(export_name: &str, code: &[u8]) -> Vec<u8> {
        let mut img = vec![0u8; 0x3000];
        img[0..2].copy_from_slice(b"MZ");
        img[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        let pe = 0x80usize;
        img[pe..pe + 4].copy_from_slice(b"PE\0\0");
        img[pe + 4..pe + 6].copy_from_slice(&0x8664u16.to_le_bytes());
        img[pe + 6..pe + 8].copy_from_slice(&2u16.to_le_bytes());
        img[pe + 20..pe + 22].copy_from_slice(&0xF0u16.to_le_bytes());
        img[pe + 22..pe + 24].copy_from_slice(&0x2022u16.to_le_bytes());

        let opt = pe + 24;
        img[opt..opt + 2].copy_from_slice(&0x020Bu16.to_le_bytes());
        img[opt + 24..opt + 32].copy_from_slice(&0x0000_0001_8000_0000u64.to_le_bytes());
        img[opt + 32..opt + 36].copy_from_slice(&0x1000u32.to_le_bytes());
        img[opt + 36..opt + 40].copy_from_slice(&0x0400u32.to_le_bytes());
        img[opt + 56..opt + 60].copy_from_slice(&0x4000u32.to_le_bytes());
        img[opt + 60..opt + 64].copy_from_slice(&0x0400u32.to_le_bytes());
        img[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes());
        let dd = opt + 112;
        img[dd..dd + 4].copy_from_slice(&0x2000u32.to_le_bytes());
        img[dd + 4..dd + 8].copy_from_slice(&0x200u32.to_le_bytes());

        let sh = opt + 0xF0;
        img[sh..sh + 5].copy_from_slice(b".text");
        img[sh + 8..sh + 12].copy_from_slice(&0x1000u32.to_le_bytes());
        img[sh + 12..sh + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        img[sh + 16..sh + 20].copy_from_slice(&0x0800u32.to_le_bytes());
        img[sh + 20..sh + 24].copy_from_slice(&0x0400u32.to_le_bytes());

        let sh1 = sh + 40;
        img[sh1..sh1 + 6].copy_from_slice(b".edata");
        img[sh1 + 8..sh1 + 12].copy_from_slice(&0x1000u32.to_le_bytes());
        img[sh1 + 12..sh1 + 16].copy_from_slice(&0x2000u32.to_le_bytes());
        img[sh1 + 16..sh1 + 20].copy_from_slice(&0x0400u32.to_le_bytes());
        img[sh1 + 20..sh1 + 24].copy_from_slice(&0x0C00u32.to_le_bytes());

        img[0x0400..0x0400 + code.len()].copy_from_slice(code);

        let eo = 0x0C00usize;
        img[eo + 16..eo + 20].copy_from_slice(&1u32.to_le_bytes());
        img[eo + 20..eo + 24].copy_from_slice(&1u32.to_le_bytes());
        img[eo + 24..eo + 28].copy_from_slice(&1u32.to_le_bytes());
        img[eo + 28..eo + 32].copy_from_slice(&0x2040u32.to_le_bytes());
        img[eo + 32..eo + 36].copy_from_slice(&0x2044u32.to_le_bytes());
        img[eo + 36..eo + 40].copy_from_slice(&0x2048u32.to_le_bytes());
        img[eo + 0x40..eo + 0x44].copy_from_slice(&0x1000u32.to_le_bytes());
        img[eo + 0x44..eo + 0x48].copy_from_slice(&0x2050u32.to_le_bytes());
        img[eo + 0x48..eo + 0x4A].copy_from_slice(&0u16.to_le_bytes());
        let nb = export_name.as_bytes();
        img[eo + 0x50..eo + 0x50 + nb.len()].copy_from_slice(nb);
        img
    }

    fn red_boost_aex_bytes() -> Vec<u8> {
        let code: &[u8] = &[
            0x83, 0xF9, 0x02, // cmp ecx, 2 (PARAMS_SETUP)
            0x75, 0x53, // jne check_render
            0x48, 0x81, 0xEC, 0xD8, 0x00, 0x00, 0x00, // sub rsp, 0xD8
            0x57, // push rdi
            0x49, 0x89, 0xD2, // mov r10, rdx
            0x48, 0x8D, 0x7C, 0x24, 0x28, // lea rdi, [rsp+0x28]
            0x31, 0xC0, // xor eax, eax
            0xB9, 0xB0, 0x00, 0x00, 0x00, // mov ecx, 0xB0
            0xF3, 0xAA, // rep stosb
            0x5F, // pop rdi
            0xC7, 0x44, 0x24, 0x20, 0x01, 0x00, 0x00, 0x00, // uu_id = 1
            0xC7, 0x44, 0x24, 0x2C, 0x02, 0x00, 0x00, 0x00, // FIX_SLIDER
            0xC7, 0x44, 0x24, 0x58, 0x00, 0x80, 0x00, 0x00, // default 0.5
            0x49, 0x8B, 0x42, 0x10, // mov rax, [r10 + 0x10] (add_param)
            0x49, 0x8B, 0x8A, 0xB8, 0x00, 0x00, 0x00, // mov rcx, [r10 + 0xB8]
            0xBA, 0xFF, 0xFF, 0xFF, 0xFF, // mov edx, -1
            0x4C, 0x8D, 0x44, 0x24, 0x20, // lea r8, [rsp+0x20]
            0xFF, 0xD0, // call rax
            0x48, 0x81, 0xC4, 0xD8, 0x00, 0x00, 0x00, // add rsp, 0xD8
            0x31, 0xC0, // xor eax, eax
            0xC3, // ret
            // check_render:
            0x83, 0xF9, 0x0B, // cmp ecx, 11 (PF_Cmd_RENDER)
            0x75, 0x29, // jne ok_ret
            0x49, 0x8B, 0x01, // mov rax, [r9] (params[0])
            0x48, 0x8B, 0x40, 0x50, // mov rax, [rax + 0x50] (src data)
            0x49, 0x8B, 0x49, 0x08, // mov rcx, [r9 + 8] (params[1])
            0x8B, 0x49, 0x38, // mov ecx, [rcx + 0x38]
            0xC1, 0xF9, 0x08, // sar ecx, 8
            0x4C, 0x8B, 0x54, 0x24, 0x28, // mov r10, [rsp + 0x28]
            0x4D, 0x8B, 0x52, 0x18, // mov r10, [r10 + 0x18]
            0x8B, 0x10, // mov edx, [rax]
            0x41, 0x89, 0x12, // mov [r10], edx
            0x0F, 0xB6, 0x50, 0x01, // movzx edx, byte ptr [rax + 1]
            0x01, 0xCA, // add edx, ecx
            0x41, 0x88, 0x52, 0x01, // mov [r10 + 1], dl
            // ok_ret:
            0x31, 0xC0, // xor eax, eax
            0xC3, // ret
        ];
        build_test_pe64("EntryPointFunc", code)
    }

    #[test]
    fn native_prm_and_aex_execute_on_linear_images_with_cached_global_setup_and_mix() {
        let bin = red_boost_aex_bytes();
        let summary = inspect_native_adobe_plugin(&bin, Some("RedBoost.prm")).expect("inspect .prm");
        assert_eq!(summary.kind, PluginKind::NativePremierePrm);
        assert_eq!(summary.ui_params.len(), 1);

        let mut proj = Project::default();
        proj.plugins.push(ProjectPlugin {
            id: "prm1".into(),
            name: "RedBoost".into(),
            kind: PluginKind::NativePremierePrm,
            enabled: true,
            source_path: Some("RedBoost.prm".into()),
            binary_base64: Some(Arc::from(encode_base64(&bin))),
            binary_path: None,
            params: summary.ui_params.clone(),
            code: Arc::from(""),
        });

        let def = find_effect("native_adobe_plugin").expect("native_adobe_plugin registered");
        let mut inst = def.instance();
        inst.params.insert("plugin_ref".into(), Param::new(ParamValue::Text("plugin:prm1".into())));
        inst.params.insert("p1".into(), Param::new(ParamValue::Float(0.5)));

        let cx = FxCtx {
            t: Tick::ZERO,
            px_scale: 1.0,
            mask_scale: 1.0,
            seconds: 0.5,
            timecode: "00:00:00:12",
            clip_name: "Clip",
            project: Some(&proj),
            env: None,
            frame_rate: 24.0,
            working: WorkingSpace::Rec709,
        };

        // Render multiple frames and verify bounded cache reuses GLOBAL_SETUP (count == 1)
        let mut img_full = Image::filled(1, 1, [0.05, 0.1, 0.2, 1.0]);
        apply(&mut img_full, &inst, &cx);
        let mut img_second = Image::filled(1, 1, [0.05, 0.1, 0.2, 1.0]);
        apply(&mut img_second, &inst, &cx);
        assert!(img_full.px[0] > 0.45, "linear red boosted: {:?}", img_full.px);
        assert_eq!(img_full.px, img_second.px);

        let shared = cached_host_for(&bin, Some("RedBoost.prm")).expect("cached host");
        let setup_runs = shared.lock().unwrap_or_else(|e| e.into_inner()).global_setup_count();
        assert_eq!(setup_runs, 1, "cached AePrmHost ran GLOBAL_SETUP only once across frames");

        // Verify 50% mix blends between original and plugin output
        inst.params.insert("mix".into(), Param::new(ParamValue::Float(50.0)));
        let mut img_half = Image::filled(1, 1, [0.05, 0.1, 0.2, 1.0]);
        apply(&mut img_half, &inst, &cx);
        assert!(img_half.px[0] > 0.20 && img_half.px[0] < img_full.px[0], "50% mix: {:?}", img_half.px);
    }

    #[test]
    fn inspects_real_adobe_threshold_rgb_aex_if_installed() {
        for cand in [
            r"C:\Program Files\Adobe\Adobe After Effects 2026\Support Files\Plug-ins\Effects\CycoreFXHD\ThresholdRGB.aex",
            r"C:\Program Files\Adobe\Adobe After Effects 2027\Support Files\Plug-ins\Effects\CycoreFXHD\ThresholdRGB.aex",
        ] {
            let p = std::path::Path::new(cand);
            if p.is_file() {
                let bytes = std::fs::read(p).expect("read ThresholdRGB.aex");
                let sum = inspect_native_adobe_plugin(&bytes, Some("ThresholdRGB.aex")).expect("inspect ThresholdRGB.aex");
                assert_eq!(sum.kind, PluginKind::NativeAfterEffectsAex);
                assert!(!sum.name.is_empty());
                assert_eq!(sum.ui_params.len(), 7);

                let mut proj = Project::default();
                proj.plugins.push(ProjectPlugin {
                    id: "thresh_rgb".into(),
                    name: sum.name.clone(),
                    kind: sum.kind,
                    enabled: true,
                    source_path: Some("ThresholdRGB.aex".into()),
                    binary_base64: None,
                    binary_path: Some(Arc::from(cand)),
                    params: sum.ui_params.clone(),
                    code: Arc::from(""),
                });
                let def = find_effect("native_adobe_plugin").expect("native_adobe_plugin");
                let mut inst = def.instance();
                inst.params.insert("plugin_ref".into(), Param::new(ParamValue::Text("plugin:thresh_rgb".into())));
                inst.params.insert("p1".into(), Param::new(ParamValue::Float(0.5)));
                inst.params.insert("p2".into(), Param::new(ParamValue::Float(0.5)));
                inst.params.insert("p3".into(), Param::new(ParamValue::Float(0.5)));
                inst.params.insert("p4".into(), Param::new(ParamValue::Float(0.0)));
                inst.params.insert("p5".into(), Param::new(ParamValue::Float(0.0)));
                inst.params.insert("p6".into(), Param::new(ParamValue::Float(0.0)));
                let cx = FxCtx {
                    t: Tick::ZERO,
                    px_scale: 1.0,
                    mask_scale: 1.0,
                    seconds: 0.0,
                    timecode: "00:00:00:00",
                    clip_name: "Clip",
                    project: Some(&proj),
                    env: None,
                    frame_rate: 24.0,
                    working: WorkingSpace::Rec709,
                };
                let mut img = Image::filled(1, 1, [0.02, 0.8, 0.02, 1.0]);
                apply(&mut img, &inst, &cx);
                assert!(img.px[0] < 0.05 && img.px[1] > 0.90 && img.px[2] < 0.05, "real ThresholdRGB.aex output: {:?}", img.px);
                break;
            }
        }
    }

    struct CodeAsm {
        rva_base: u32,
        buf: Vec<u8>,
    }

    impl CodeAsm {
        fn new(rva_base: u32) -> Self {
            Self { rva_base, buf: Vec::new() }
        }

        fn cur_rva(&self) -> u32 {
            self.rva_base + self.buf.len() as u32
        }

        fn emit(&mut self, bytes: &[u8]) {
            self.buf.extend_from_slice(bytes);
        }

        fn emit_rip(&mut self, op_bytes: &[u8], target_rva: u32) {
            self.buf.extend_from_slice(op_bytes);
            let next_rva = self.cur_rva() + 4;
            let disp = (target_rva as i64 - next_rva as i64) as i32;
            self.buf.extend_from_slice(&disp.to_le_bytes());
        }

        fn emit_jne_rel32(&mut self) -> usize {
            self.buf.extend_from_slice(&[0x0F, 0x85, 0, 0, 0, 0]);
            self.buf.len() - 4
        }

        fn emit_jmp_rel32(&mut self) -> usize {
            self.buf.extend_from_slice(&[0xE9, 0, 0, 0, 0]);
            self.buf.len() - 4
        }

        fn patch_rel32(&mut self, disp_pos: usize) {
            let next_off = disp_pos + 4;
            let target_off = self.buf.len();
            let rel = (target_off as isize - next_off as isize) as i32;
            self.buf[disp_pos..disp_pos + 4].copy_from_slice(&rel.to_le_bytes());
        }
    }

    fn build_ofx_linear_gain_pe64(plugin_id: &str) -> Vec<u8> {
        const BASE: u64 = 0x0000_0001_8000_0000;
        let mut img = vec![0u8; 0x4000];
        img[0..2].copy_from_slice(b"MZ");
        img[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        let pe = 0x80usize;
        img[pe..pe + 4].copy_from_slice(b"PE\0\0");
        img[pe + 4..pe + 6].copy_from_slice(&0x8664u16.to_le_bytes());
        img[pe + 6..pe + 8].copy_from_slice(&3u16.to_le_bytes());
        img[pe + 20..pe + 22].copy_from_slice(&0xF0u16.to_le_bytes());
        img[pe + 22..pe + 24].copy_from_slice(&0x2022u16.to_le_bytes());

        let opt = pe + 24;
        img[opt..opt + 2].copy_from_slice(&0x020Bu16.to_le_bytes());
        img[opt + 24..opt + 32].copy_from_slice(&BASE.to_le_bytes());
        img[opt + 32..opt + 36].copy_from_slice(&0x1000u32.to_le_bytes());
        img[opt + 36..opt + 40].copy_from_slice(&0x0400u32.to_le_bytes());
        img[opt + 56..opt + 60].copy_from_slice(&0x5000u32.to_le_bytes());
        img[opt + 60..opt + 64].copy_from_slice(&0x0400u32.to_le_bytes());
        img[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes());
        img[opt + 112..opt + 116].copy_from_slice(&0x2000u32.to_le_bytes());
        img[opt + 116..opt + 120].copy_from_slice(&0x200u32.to_le_bytes());

        let sh = opt + 0xF0;
        let write_sec = |buf: &mut [u8], idx: usize, name: &[u8], vsize: u32, rva: u32, raw_sz: u32, raw_off: u32| {
            let o = sh + idx * 40;
            buf[o..o + name.len()].copy_from_slice(name);
            buf[o + 8..o + 12].copy_from_slice(&vsize.to_le_bytes());
            buf[o + 12..o + 16].copy_from_slice(&rva.to_le_bytes());
            buf[o + 16..o + 20].copy_from_slice(&raw_sz.to_le_bytes());
            buf[o + 20..o + 24].copy_from_slice(&raw_off.to_le_bytes());
        };
        write_sec(&mut img, 0, b".text", 0x1000, 0x1000, 0x0800, 0x0400);
        write_sec(&mut img, 1, b".edata", 0x1000, 0x2000, 0x0400, 0x0C00);
        write_sec(&mut img, 2, b".data", 0x1000, 0x3000, 0x0800, 0x1000);

        let d = 0x1000usize;
        let put_str = |buf: &mut [u8], rva: u32, s: &str| {
            let off = d + (rva - 0x3000) as usize;
            buf[off..off + s.len()].copy_from_slice(s.as_bytes());
            buf[off + s.len()] = 0;
        };
        put_str(&mut img, 0x3100, "OfxImageEffectPluginAPI");
        put_str(&mut img, 0x3130, plugin_id);
        put_str(&mut img, 0x3180, "OfxImageEffectSuite");
        put_str(&mut img, 0x31A0, "OfxParameterSuite");
        put_str(&mut img, 0x31C0, "OfxPropertySuite");
        put_str(&mut img, 0x31E0, "OfxParamTypeDouble");
        put_str(&mut img, 0x3200, "exposure");
        put_str(&mut img, 0x3210, "OfxParamPropDefault");
        put_str(&mut img, 0x3230, "Source");
        put_str(&mut img, 0x3240, "Output");
        put_str(&mut img, 0x3250, "OfxImagePropData");
        put_str(&mut img, 0x3270, "OfxImagePropBounds");

        img[d..d + 8].copy_from_slice(&(BASE + 0x3100).to_le_bytes());
        img[d + 0x08..d + 0x0C].copy_from_slice(&1i32.to_le_bytes());
        img[d + 0x10..d + 0x18].copy_from_slice(&(BASE + 0x3130).to_le_bytes());
        img[d + 0x18..d + 0x1C].copy_from_slice(&1u32.to_le_bytes());
        img[d + 0x1C..d + 0x20].copy_from_slice(&4u32.to_le_bytes());
        img[d + 0x20..d + 0x28].copy_from_slice(&(BASE + 0x1020).to_le_bytes());
        img[d + 0x28..d + 0x30].copy_from_slice(&(BASE + 0x1030).to_le_bytes());
        img[d + 0x40..d + 0x48].copy_from_slice(&2.0f64.to_bits().to_le_bytes());

        img[0x0400..0x0406].copy_from_slice(&[0xB8, 0x01, 0x00, 0x00, 0x00, 0xC3]);
        let mut get_plug = CodeAsm::new(0x1010);
        get_plug.emit_rip(&[0x48, 0x8D, 0x05], 0x3000);
        get_plug.emit(&[0xC3]);
        img[0x0410..0x0410 + get_plug.buf.len()].copy_from_slice(&get_plug.buf);

        let mut set_host = CodeAsm::new(0x1020);
        set_host.emit_rip(&[0x48, 0x89, 0x0D], 0x3300);
        set_host.emit(&[0xC3]);
        img[0x0420..0x0420 + set_host.buf.len()].copy_from_slice(&set_host.buf);

        let mut m = CodeAsm::new(0x1030);
        m.emit(&[0x80, 0x79, 0x03, b'I']);
        let not_ie = m.emit_jne_rel32();

        m.emit(&[0x53, 0x56, 0x57, 0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57]);
        m.emit(&[0x48, 0x83, 0xEC, 0x60]);
        m.emit(&[0x48, 0x89, 0xCB, 0x48, 0x89, 0xD6]);
        m.emit_rip(&[0x4C, 0x8B, 0x25], 0x3300);
        m.emit(&[0x49, 0x8B, 0x7C, 0x24, 0x08]);

        m.emit(&[0x49, 0x8B, 0x0C, 0x24]);
        m.emit_rip(&[0x48, 0x8D, 0x15], 0x3180);
        m.emit(&[0x41, 0xB8, 0x01, 0x00, 0x00, 0x00, 0xFF, 0xD7, 0x49, 0x89, 0xC5]);
        m.emit(&[0x49, 0x8B, 0x0C, 0x24]);
        m.emit_rip(&[0x48, 0x8D, 0x15], 0x31A0);
        m.emit(&[0x41, 0xB8, 0x01, 0x00, 0x00, 0x00, 0xFF, 0xD7, 0x49, 0x89, 0xC6]);
        m.emit(&[0x49, 0x8B, 0x0C, 0x24]);
        m.emit_rip(&[0x48, 0x8D, 0x15], 0x31C0);
        m.emit(&[0x41, 0xB8, 0x01, 0x00, 0x00, 0x00, 0xFF, 0xD7, 0x49, 0x89, 0xC7]);

        m.emit(&[0x80, 0x7B, 20, b'D']);
        let not_desc = m.emit_jne_rel32();
        m.emit(&[0x48, 0x89, 0xF1, 0x48, 0x8D, 0x54, 0x24, 0x20, 0x41, 0xFF, 0x55, 0x08]);
        m.emit(&[0x48, 0x8B, 0x4C, 0x24, 0x20]);
        m.emit_rip(&[0x48, 0x8D, 0x15], 0x31E0);
        m.emit_rip(&[0x4C, 0x8D, 0x05], 0x3200);
        m.emit(&[0x4C, 0x8D, 0x4C, 0x24, 0x28, 0x41, 0xFF, 0x56, 0x00]);
        m.emit(&[0x48, 0x8B, 0x4C, 0x24, 0x28]);
        m.emit_rip(&[0x48, 0x8D, 0x15], 0x3210);
        m.emit(&[0x45, 0x31, 0xC0]);
        m.emit_rip(&[0xF2, 0x0F, 0x10, 0x1D], 0x3040);
        m.emit(&[0x41, 0xFF, 0x57, 0x10]);
        let done_from_desc = m.emit_jmp_rel32();

        m.patch_rel32(not_desc);
        m.emit(&[0x80, 0x7B, 20, b'R']);
        let not_render = m.emit_jne_rel32();

        m.emit(&[0x48, 0x89, 0xF1, 0x48, 0x8D, 0x54, 0x24, 0x20, 0x41, 0xFF, 0x55, 0x08]);
        m.emit(&[0x48, 0x8B, 0x4C, 0x24, 0x20]);
        m.emit_rip(&[0x48, 0x8D, 0x15], 0x3200);
        m.emit(&[0x4C, 0x8D, 0x44, 0x24, 0x28, 0x45, 0x31, 0xC9, 0x41, 0xFF, 0x56, 0x08]);
        m.emit(&[0x48, 0x8B, 0x4C, 0x24, 0x28, 0x48, 0x8D, 0x54, 0x24, 0x30, 0x41, 0xFF, 0x56, 0x20]);

        m.emit(&[0x48, 0x89, 0xF1]);
        m.emit_rip(&[0x48, 0x8D, 0x15], 0x3230);
        m.emit(&[0x4C, 0x8D, 0x44, 0x24, 0x38, 0x45, 0x31, 0xC9, 0x41, 0xFF, 0x55, 0x18]);
        m.emit(&[0x48, 0x8B, 0x4C, 0x24, 0x38, 0x31, 0xD2, 0x45, 0x31, 0xC0, 0x4C, 0x8D, 0x4C, 0x24, 0x40, 0x41, 0xFF, 0x55, 0x28]);
        m.emit(&[0x48, 0x8B, 0x4C, 0x24, 0x40]);
        m.emit_rip(&[0x48, 0x8D, 0x15], 0x3250);
        m.emit(&[0x45, 0x31, 0xC0, 0x4C, 0x8D, 0x4C, 0x24, 0x48, 0x41, 0xFF, 0x57, 0x40]);
        m.emit(&[0x48, 0x8B, 0x4C, 0x24, 0x40]);
        m.emit_rip(&[0x48, 0x8D, 0x15], 0x3270);
        m.emit(&[0x41, 0xB8, 0x02, 0x00, 0x00, 0x00, 0x4C, 0x8D, 0x4C, 0x24, 0x50, 0x41, 0xFF, 0x57, 0x58]);
        m.emit(&[0x48, 0x8B, 0x4C, 0x24, 0x40]);
        m.emit_rip(&[0x48, 0x8D, 0x15], 0x3270);
        m.emit(&[0x41, 0xB8, 0x03, 0x00, 0x00, 0x00, 0x4C, 0x8D, 0x4C, 0x24, 0x54, 0x41, 0xFF, 0x57, 0x58]);

        m.emit(&[0x48, 0x89, 0xF1]);
        m.emit_rip(&[0x48, 0x8D, 0x15], 0x3240);
        m.emit(&[0x4C, 0x8D, 0x44, 0x24, 0x38, 0x45, 0x31, 0xC9, 0x41, 0xFF, 0x55, 0x18]);
        m.emit(&[0x48, 0x8B, 0x4C, 0x24, 0x38, 0x31, 0xD2, 0x45, 0x31, 0xC0, 0x4C, 0x8D, 0x4C, 0x24, 0x40, 0x41, 0xFF, 0x55, 0x28]);
        m.emit(&[0x48, 0x8B, 0x4C, 0x24, 0x40]);
        m.emit_rip(&[0x48, 0x8D, 0x15], 0x3250);
        m.emit(&[0x45, 0x31, 0xC0, 0x4C, 0x8D, 0x4C, 0x24, 0x58, 0x41, 0xFF, 0x57, 0x40]);

        m.emit(&[0x8B, 0x5C, 0x24, 0x50, 0x0F, 0xAF, 0x5C, 0x24, 0x54, 0x85, 0xDB]);
        let has_px = m.emit_jne_rel32();
        let skip_px = m.emit_jmp_rel32();
        m.patch_rel32(has_px);

        m.emit(&[0x48, 0x8B, 0x74, 0x24, 0x48, 0x48, 0x8B, 0x7C, 0x24, 0x58]);
        let loop_top = m.buf.len();
        m.emit(&[0x0F, 0x10, 0x06, 0x0F, 0x11, 0x07]); // copy RGBA f32
        m.emit(&[0xF3, 0x0F, 0x10, 0x06]); // movss xmm0, [rsi]
        m.emit(&[0xF2, 0x0F, 0x5A, 0x4C, 0x24, 0x30]); // cvtsd2ss xmm1, [rsp+0x30]
        m.emit(&[0xF3, 0x0F, 0x59, 0xC1]); // mulss xmm0, xmm1
        m.emit(&[0xF3, 0x0F, 0x11, 0x07]); // movss [rdi], xmm0
        m.emit(&[0x48, 0x83, 0xC6, 0x10, 0x48, 0x83, 0xC7, 0x10, 0x83, 0xEB, 0x01, 0x0F, 0x85]);
        let back_rel = (loop_top as isize - (m.buf.len() as isize + 4)) as i32;
        m.emit(&back_rel.to_le_bytes());

        m.patch_rel32(skip_px);
        m.patch_rel32(done_from_desc);
        m.patch_rel32(not_render);
        m.emit(&[0x48, 0x83, 0xC4, 0x60]);
        m.emit(&[0x41, 0x5F, 0x41, 0x5E, 0x41, 0x5D, 0x41, 0x5C, 0x5F, 0x5E, 0x5B]);
        m.patch_rel32(not_ie);
        m.emit(&[0x31, 0xC0, 0xC3]);
        img[0x0430..0x0430 + m.buf.len()].copy_from_slice(&m.buf);

        let eo = 0x0C00usize;
        img[eo + 16..eo + 20].copy_from_slice(&1u32.to_le_bytes());
        img[eo + 20..eo + 24].copy_from_slice(&2u32.to_le_bytes());
        img[eo + 24..eo + 28].copy_from_slice(&2u32.to_le_bytes());
        img[eo + 28..eo + 32].copy_from_slice(&0x2040u32.to_le_bytes());
        img[eo + 32..eo + 36].copy_from_slice(&0x2048u32.to_le_bytes());
        img[eo + 36..eo + 40].copy_from_slice(&0x2050u32.to_le_bytes());
        img[eo + 0x40..eo + 0x44].copy_from_slice(&0x1000u32.to_le_bytes());
        img[eo + 0x44..eo + 0x48].copy_from_slice(&0x1010u32.to_le_bytes());
        img[eo + 0x48..eo + 0x4C].copy_from_slice(&0x2060u32.to_le_bytes());
        img[eo + 0x4C..eo + 0x50].copy_from_slice(&0x2080u32.to_le_bytes());
        img[eo + 0x50..eo + 0x52].copy_from_slice(&0u16.to_le_bytes());
        img[eo + 0x52..eo + 0x54].copy_from_slice(&1u16.to_le_bytes());
        img[eo + 0x60..eo + 0x60 + 21].copy_from_slice(b"OfxGetNumberOfPlugins");
        img[eo + 0x80..eo + 0x80 + 12].copy_from_slice(b"OfxGetPlugin");
        img
    }

    fn build_amio_half_gain_pe64() -> Vec<u8> {
        // AmioEntryPoint(cmd [rcx], buf_struct [rdx], frames [r8], channels [r9]):
        // Multiplies every sample across all planar `f32` channels by 0.5f.
        let mut m = CodeAsm::new(0x1000);
        m.emit(&[0x4D, 0x85, 0xC9]); // test r9, r9
        let has_ch = m.emit_jne_rel32();
        let done_all = m.emit_jmp_rel32();
        m.patch_rel32(has_ch);
        m.emit(&[0x4C, 0x8B, 0x12]); // mov r10, [rdx] (float** ptrs_arr)
        m.emit(&[0xB8, 0x00, 0x00, 0x00, 0x3F]); // mov eax, 0.5f32
        m.emit(&[0x66, 0x0F, 0x6E, 0xC8]); // movd xmm1, eax

        let ch_loop = m.buf.len();
        m.emit(&[0x4D, 0x8B, 0x1A]); // mov r11, [r10]
        m.emit(&[0x4C, 0x89, 0xC0]); // mov rax, r8 (frames)
        let fr_loop = m.buf.len();
        m.emit(&[0xF3, 0x41, 0x0F, 0x10, 0x03]); // movss xmm0, [r11]
        m.emit(&[0xF3, 0x0F, 0x59, 0xC1]); // mulss xmm0, xmm1
        m.emit(&[0xF3, 0x41, 0x0F, 0x11, 0x03]); // movss [r11], xmm0
        m.emit(&[0x49, 0x83, 0xC3, 0x04]); // add r11, 4
        m.emit(&[0x48, 0x83, 0xE8, 0x01]); // sub rax, 1
        m.emit(&[0x0F, 0x85]);
        let rel_fr = (fr_loop as isize - (m.buf.len() as isize + 4)) as i32;
        m.emit(&rel_fr.to_le_bytes());

        m.emit(&[0x49, 0x83, 0xC2, 0x08]); // add r10, 8
        m.emit(&[0x49, 0x83, 0xE9, 0x01]); // sub r9, 1
        m.emit(&[0x0F, 0x85]);
        let rel_ch = (ch_loop as isize - (m.buf.len() as isize + 4)) as i32;
        m.emit(&rel_ch.to_le_bytes());

        m.patch_rel32(done_all);
        m.emit(&[0x31, 0xC0, 0xC3]);
        build_test_pe64("AmioEntryPoint", &m.buf)
    }

    fn build_clap_phase_invert_pe64() -> Vec<u8> {
        const BASE: u64 = 0x0000_0001_8000_0000;
        let mut img = vec![0u8; 0x4000];
        img[0..2].copy_from_slice(b"MZ");
        img[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        let pe = 0x80usize;
        img[pe..pe + 4].copy_from_slice(b"PE\0\0");
        img[pe + 4..pe + 6].copy_from_slice(&0x8664u16.to_le_bytes());
        img[pe + 6..pe + 8].copy_from_slice(&3u16.to_le_bytes());
        img[pe + 20..pe + 22].copy_from_slice(&0xF0u16.to_le_bytes());
        img[pe + 22..pe + 24].copy_from_slice(&0x2022u16.to_le_bytes());

        let opt = pe + 24;
        img[opt..opt + 2].copy_from_slice(&0x020Bu16.to_le_bytes());
        img[opt + 24..opt + 32].copy_from_slice(&BASE.to_le_bytes());
        img[opt + 32..opt + 36].copy_from_slice(&0x1000u32.to_le_bytes());
        img[opt + 36..opt + 40].copy_from_slice(&0x0400u32.to_le_bytes());
        img[opt + 56..opt + 60].copy_from_slice(&0x5000u32.to_le_bytes());
        img[opt + 60..opt + 64].copy_from_slice(&0x0400u32.to_le_bytes());
        img[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes());
        img[opt + 112..opt + 116].copy_from_slice(&0x2000u32.to_le_bytes());
        img[opt + 116..opt + 120].copy_from_slice(&0x200u32.to_le_bytes());

        let sh = opt + 0xF0;
        let write_sec = |buf: &mut [u8], idx: usize, name: &[u8], vsize: u32, rva: u32, raw_sz: u32, raw_off: u32| {
            let o = sh + idx * 40;
            buf[o..o + name.len()].copy_from_slice(name);
            buf[o + 8..o + 12].copy_from_slice(&vsize.to_le_bytes());
            buf[o + 12..o + 16].copy_from_slice(&rva.to_le_bytes());
            buf[o + 16..o + 20].copy_from_slice(&raw_sz.to_le_bytes());
            buf[o + 20..o + 24].copy_from_slice(&raw_off.to_le_bytes());
        };
        write_sec(&mut img, 0, b".text", 0x1000, 0x1000, 0x0800, 0x0400);
        write_sec(&mut img, 1, b".edata", 0x1000, 0x2000, 0x0400, 0x0C00);
        write_sec(&mut img, 2, b".data", 0x1000, 0x3000, 0x0800, 0x1000);

        // .text functions:
        // 0x1000: ret_one (mov eax, 1; ret)
        img[0x0400..0x0406].copy_from_slice(&[0xB8, 0x01, 0x00, 0x00, 0x00, 0xC3]);
        // 0x1008: noop_ret (ret)
        img[0x0408] = 0xC3;
        // 0x1010: get_factory -> &factory (0x3040)
        let mut gf = CodeAsm::new(0x1010);
        gf.emit_rip(&[0x48, 0x8D, 0x05], 0x3040);
        gf.emit(&[0xC3]);
        img[0x0410..0x0410 + gf.buf.len()].copy_from_slice(&gf.buf);
        // 0x1020: get_plugin_descriptor -> &desc (0x3080)
        let mut gd = CodeAsm::new(0x1020);
        gd.emit_rip(&[0x48, 0x8D, 0x05], 0x3080);
        gd.emit(&[0xC3]);
        img[0x0420..0x0420 + gd.buf.len()].copy_from_slice(&gd.buf);
        // 0x1030: create_plugin -> &plugin (0x3100)
        let mut cp = CodeAsm::new(0x1030);
        cp.emit_rip(&[0x48, 0x8D, 0x05], 0x3100);
        cp.emit(&[0xC3]);
        img[0x0430..0x0430 + cp.buf.len()].copy_from_slice(&cp.buf);

        // 0x1040: process(plugin [rcx], proc_struct [rdx]) -> scales planar channels by -0.5f
        let mut pr = CodeAsm::new(0x1040);
        pr.emit(&[0x44, 0x8B, 0x42, 0x08]); // mov r8d, [rdx + 0x08] (frames_count)
        pr.emit(&[0x4C, 0x8B, 0x4A, 0x18]); // mov r9, [rdx + 0x18] (audio_inputs)
        pr.emit(&[0x4C, 0x8B, 0x52, 0x20]); // mov r10, [rdx + 0x20] (audio_outputs)
        pr.emit(&[0x41, 0x8B, 0x49, 0x10]); // mov ecx, [r9 + 0x10] (channel_count)
        pr.emit(&[0x4D, 0x8B, 0x09]); // mov r9, [r9] (in data32)
        pr.emit(&[0x4D, 0x8B, 0x12]); // mov r10, [r10] (out data32)
        pr.emit(&[0xB8, 0x00, 0x00, 0x00, 0xBF]); // mov eax, -0.5f32
        pr.emit(&[0x66, 0x0F, 0x6E, 0xC8]); // movd xmm1, eax

        let ch_loop = pr.buf.len();
        pr.emit(&[0x49, 0x8B, 0x11]); // mov rdx, [r9] (src_ch)
        pr.emit(&[0x4D, 0x8B, 0x1A]); // mov r11, [r10] (dst_ch)
        pr.emit(&[0x44, 0x89, 0xC0]); // mov eax, r8d (frames)
        let fr_loop = pr.buf.len();
        pr.emit(&[0xF3, 0x0F, 0x10, 0x02]); // movss xmm0, [rdx]
        pr.emit(&[0xF3, 0x0F, 0x59, 0xC1]); // mulss xmm0, xmm1
        pr.emit(&[0xF3, 0x41, 0x0F, 0x11, 0x03]); // movss [r11], xmm0
        pr.emit(&[0x48, 0x83, 0xC2, 0x04]); // add rdx, 4
        pr.emit(&[0x49, 0x83, 0xC3, 0x04]); // add r11, 4
        pr.emit(&[0x83, 0xE8, 0x01]); // sub eax, 1
        pr.emit(&[0x0F, 0x85]);
        let rel_fr = (fr_loop as isize - (pr.buf.len() as isize + 4)) as i32;
        pr.emit(&rel_fr.to_le_bytes());

        pr.emit(&[0x49, 0x83, 0xC1, 0x08]); // add r9, 8
        pr.emit(&[0x49, 0x83, 0xC2, 0x08]); // add r10, 8
        pr.emit(&[0x83, 0xE9, 0x01]); // sub ecx, 1
        pr.emit(&[0x0F, 0x85]);
        let rel_ch = (ch_loop as isize - (pr.buf.len() as isize + 4)) as i32;
        pr.emit(&rel_ch.to_le_bytes());
        pr.emit(&[0xB8, 0x01, 0x00, 0x00, 0x00, 0xC3]); // mov eax, 1; ret
        img[0x0440..0x0440 + pr.buf.len()].copy_from_slice(&pr.buf);

        // .data structs (RVA 0x3000, file offset 0x1000)
        let d = 0x1000usize;
        let put_str = |buf: &mut [u8], rva: u32, s: &str| {
            let off = d + (rva - 0x3000) as usize;
            buf[off..off + s.len()].copy_from_slice(s.as_bytes());
            buf[off + s.len()] = 0;
        };
        put_str(&mut img, 0x3200, "com.artcraft.clap.PhaseGain");
        put_str(&mut img, 0x3230, "CLAP Phase Gain");
        put_str(&mut img, 0x3250, "ArtCraft Audio");
        put_str(&mut img, 0x3270, "1.2.0");

        // clap_entry at 0x3000
        img[d..d + 4].copy_from_slice(&1u32.to_le_bytes());
        img[d + 4..d + 8].copy_from_slice(&2u32.to_le_bytes());
        img[d + 0x10..d + 0x18].copy_from_slice(&(BASE + 0x1000).to_le_bytes()); // init
        img[d + 0x18..d + 0x20].copy_from_slice(&(BASE + 0x1008).to_le_bytes()); // deinit
        img[d + 0x20..d + 0x28].copy_from_slice(&(BASE + 0x1010).to_le_bytes()); // get_factory

        // clap_plugin_factory_t at 0x3040
        img[d + 0x40..d + 0x48].copy_from_slice(&(BASE + 0x1000).to_le_bytes());
        img[d + 0x48..d + 0x50].copy_from_slice(&(BASE + 0x1020).to_le_bytes());
        img[d + 0x50..d + 0x58].copy_from_slice(&(BASE + 0x1030).to_le_bytes());

        // clap_plugin_descriptor_t at 0x3080
        img[d + 0x80..d + 0x84].copy_from_slice(&1u32.to_le_bytes());
        img[d + 0x84..d + 0x88].copy_from_slice(&2u32.to_le_bytes());
        img[d + 0x90..d + 0x98].copy_from_slice(&(BASE + 0x3200).to_le_bytes()); // id
        img[d + 0x98..d + 0xA0].copy_from_slice(&(BASE + 0x3230).to_le_bytes()); // name
        img[d + 0xA0..d + 0xA8].copy_from_slice(&(BASE + 0x3250).to_le_bytes()); // vendor
        img[d + 0xC0..d + 0xC8].copy_from_slice(&(BASE + 0x3270).to_le_bytes()); // version

        // clap_plugin_t at 0x3100
        img[d + 0x100..d + 0x108].copy_from_slice(&(BASE + 0x3080).to_le_bytes());
        img[d + 0x110..d + 0x118].copy_from_slice(&(BASE + 0x1000).to_le_bytes()); // init
        img[d + 0x118..d + 0x120].copy_from_slice(&(BASE + 0x1008).to_le_bytes()); // destroy
        img[d + 0x120..d + 0x128].copy_from_slice(&(BASE + 0x1000).to_le_bytes()); // activate
        img[d + 0x128..d + 0x130].copy_from_slice(&(BASE + 0x1008).to_le_bytes()); // deactivate
        img[d + 0x130..d + 0x138].copy_from_slice(&(BASE + 0x1000).to_le_bytes()); // start
        img[d + 0x138..d + 0x140].copy_from_slice(&(BASE + 0x1008).to_le_bytes()); // stop
        img[d + 0x148..d + 0x150].copy_from_slice(&(BASE + 0x1040).to_le_bytes()); // process

        // .edata exporting `clap_entry` -> RVA 0x3000
        let eo = 0x0C00usize;
        img[eo + 16..eo + 20].copy_from_slice(&1u32.to_le_bytes());
        img[eo + 20..eo + 24].copy_from_slice(&1u32.to_le_bytes());
        img[eo + 24..eo + 28].copy_from_slice(&1u32.to_le_bytes());
        img[eo + 28..eo + 32].copy_from_slice(&0x2040u32.to_le_bytes());
        img[eo + 32..eo + 36].copy_from_slice(&0x2044u32.to_le_bytes());
        img[eo + 36..eo + 40].copy_from_slice(&0x2048u32.to_le_bytes());
        img[eo + 0x40..eo + 0x44].copy_from_slice(&0x3000u32.to_le_bytes());
        img[eo + 0x44..eo + 0x48].copy_from_slice(&0x2050u32.to_le_bytes());
        img[eo + 0x48..eo + 0x4A].copy_from_slice(&0u16.to_le_bytes());
        img[eo + 0x50..eo + 0x50 + 10].copy_from_slice(b"clap_entry");
        img
    }

    #[test]
    fn openfx_ofx_executes_on_linear_images_preserving_hdr_and_mix() {
        let ofx_bin = build_ofx_linear_gain_pe64("com.artcraft.LinearExposureOfx");
        let sum = inspect_native_adobe_plugin(&ofx_bin, Some("LinearExposure.ofx")).expect("inspect .ofx");
        assert_eq!(sum.kind, PluginKind::OpenFxVideo);
        assert_eq!(sum.entrypoint_symbol, "OfxGetPlugin");
        assert_eq!(sum.match_name, "com.artcraft.LinearExposureOfx");
        assert_eq!(sum.ui_params.len(), 1);
        assert_eq!(sum.ui_params[0].name, "exposure");

        let mut proj = Project::default();
        proj.plugins.push(ProjectPlugin {
            id: "ofx1".into(),
            name: sum.name.clone(),
            kind: PluginKind::OpenFxVideo,
            enabled: true,
            source_path: Some("LinearExposure.ofx".into()),
            binary_base64: Some(Arc::from(encode_base64(&ofx_bin))),
            binary_path: None,
            params: sum.ui_params.clone(),
            code: Arc::from(""),
        });

        let def = find_effect("native_adobe_plugin").expect("native_adobe_plugin");
        let mut inst = def.instance();
        inst.params.insert("plugin_ref".into(), Param::new(ParamValue::Text("plugin:ofx1".into())));
        inst.params.insert("p1".into(), Param::new(ParamValue::Float(3.0)));

        let cx = FxCtx {
            t: Tick::ZERO,
            px_scale: 1.0,
            mask_scale: 1.0,
            seconds: 0.25,
            timecode: "00:00:00:06",
            clip_name: "Clip",
            project: Some(&proj),
            env: None,
            frame_rate: 24.0,
            working: WorkingSpace::Rec709,
        };

        // Scene-referred linear HDR: 0.6 * 3.0 = 1.8 (> 1.0 preserved without 8-bit clamping!)
        let mut img_hdr = Image::filled(1, 1, [0.6, 0.25, 0.1, 1.0]);
        apply(&mut img_hdr, &inst, &cx);
        assert!((img_hdr.px[0] - 1.8).abs() < 1e-4, "linear HDR Red = 1.8: {:?}", img_hdr.px);
        assert!((img_hdr.px[1] - 0.25).abs() < 1e-4);
        assert!((img_hdr.px[2] - 0.1).abs() < 1e-4);

        // 50% mix blends linear original (0.6) and OpenFX output (1.8) -> 1.2
        inst.params.insert("mix".into(), Param::new(ParamValue::Float(50.0)));
        let mut img_mix = Image::filled(1, 1, [0.6, 0.25, 0.1, 1.0]);
        apply(&mut img_mix, &inst, &cx);
        assert!((img_mix.px[0] - 1.2).abs() < 1e-4, "50% mix linear Red = 1.2: {:?}", img_mix.px);
    }

    #[test]
    fn native_amio_and_clap_audio_dlls_inspect_and_process_planar_f32() {
        // 1. Audition `.amio` planar f32 attenuation (0.5x)
        let amio_bin = build_amio_half_gain_pe64();
        let amio_sum = inspect_native_audio_dll(&amio_bin, Some("HalfGain.amio")).expect("inspect .amio");
        assert_eq!(amio_sum.plugin_format, PluginFormat::AuditionAmio);
        assert_eq!(amio_sum.entrypoint_symbol, "AmioEntryPoint");

        let stereo_in = vec![vec![0.8_f32, -0.4, 0.2, 1.0], vec![-0.6_f32, 0.5, -0.2, 0.0]];
        let amio_out = process_native_audio_dll(&amio_bin, Some("HalfGain.amio"), &stereo_in, 48_000.0).expect("process .amio");
        assert_eq!(amio_out.len(), 2);
        assert!((amio_out[0][0] - 0.4).abs() < 1e-5 && (amio_out[0][1] - (-0.2)).abs() < 1e-5);
        assert!((amio_out[1][0] - (-0.3)).abs() < 1e-5 && (amio_out[1][1] - 0.25).abs() < 1e-5);

        // 2. CLAP `.clap` factory descriptor inspection + multi-channel planar f32 DSP (-0.5x)
        let clap_bin = build_clap_phase_invert_pe64();
        let clap_sum = inspect_native_audio_dll(&clap_bin, Some("PhaseGain.clap")).expect("inspect .clap");
        assert_eq!(clap_sum.plugin_format, PluginFormat::ClapAudio);
        assert_eq!(clap_sum.plugin_id, "com.artcraft.clap.PhaseGain");
        assert_eq!(clap_sum.name, "CLAP Phase Gain");
        assert_eq!(clap_sum.vendor, "ArtCraft Audio");
        assert_eq!(clap_sum.version, "1.2.0");

        let clap_out = process_native_audio_dll(&clap_bin, Some("PhaseGain.clap"), &stereo_in, 48_000.0).expect("process .clap");
        assert_eq!(clap_out.len(), 2);
        assert!((clap_out[0][0] - (-0.4)).abs() < 1e-5 && (clap_out[0][1] - 0.2).abs() < 1e-5);
        assert!((clap_out[1][0] - 0.3).abs() < 1e-5 && (clap_out[1][1] - (-0.25)).abs() < 1e-5);
    }
}
