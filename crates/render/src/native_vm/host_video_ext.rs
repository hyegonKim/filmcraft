//! Cross-platform Zero-JIT host & binary inspector for **VapourSynth R4 (`VapourSynthPluginInit2`)**,
//! **AviSynth+ (`AvisynthPluginInit3`)**, and **Movavi C++ Core/Effect/Filter DLLs (`Movavi::*`)**.

use serde::{Deserialize, Serialize};

use super::crt::{GuestVm, HostCallbackHandler, ThunkCallCtx, ThunkOutcome};
use super::linker::{CompanionLibrary, discover_companions_from_path, link_and_init_all};
use super::mem::PagedMemory;
use super::{BinaryFormat, GuestArch, GuestOs, Limits, PluginFormat, PluginHostError, Result, load_any_image};

const CB_VS_CONFIG_PLUGIN: u32 = 810;
const CB_VS_REGISTER_FUNC: u32 = 811;
const CB_VS_NOOP: u32 = 812;

/// Registered VapourSynth / AviSynth filter function signature discovered inside a C++ DLL.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SynthFilterSpec {
    pub name: String,
    pub args: String,
    pub return_type: String,
}

/// Summary of a VapourSynth / AviSynth+ or Movavi C++ binary plugin module.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoExtDllSummary {
    pub plugin_format: PluginFormat,
    pub binary_format: BinaryFormat,
    pub arch: GuestArch,
    pub guest_os: GuestOs,
    pub identifier: String,
    pub plugin_namespace: String,
    pub description: String,
    pub module_category: String,
    pub registered_filters: Vec<SynthFilterSpec>,
    pub rtti_classes: Vec<String>,
    pub companion_libraries: Vec<String>,
}

struct VsInitState {
    identifier: String,
    namespace: String,
    description: String,
    filters: Vec<SynthFilterSpec>,
}

impl HostCallbackHandler for VsInitState {
    fn invoke_host_thunk(&mut self, thunk_id: u32, ctx: &mut ThunkCallCtx<'_>, _vm: &mut GuestVm) -> Result<ThunkOutcome> {
        match thunk_id {
            CB_VS_CONFIG_PLUGIN => {
                // VSPLUGINAPI.configPlugin(identifier, pluginNamespace, name, pluginVersion, apiVersion, flags, plugin)
                let id_ptr = ctx.arg(0);
                let ns_ptr = ctx.arg(1);
                let desc_ptr = ctx.arg(2);
                if id_ptr > 0x1000 {
                    self.identifier = ctx.mem.read_cstring(id_ptr, 256).unwrap_or_default();
                }
                if ns_ptr > 0x1000 {
                    self.namespace = ctx.mem.read_cstring(ns_ptr, 128).unwrap_or_default();
                }
                if desc_ptr > 0x1000 {
                    self.description = ctx.mem.read_cstring(desc_ptr, 256).unwrap_or_default();
                }
                Ok(ThunkOutcome::Int(1))
            }
            CB_VS_REGISTER_FUNC => {
                // VSPLUGINAPI.registerFunction(name, args, returnType, argsFunc, functionData, plugin)
                let name = if ctx.arg(0) > 0x1000 { ctx.mem.read_cstring(ctx.arg(0), 128).unwrap_or_default() } else { String::new() };
                let args = if ctx.arg(1) > 0x1000 { ctx.mem.read_cstring(ctx.arg(1), 512).unwrap_or_default() } else { String::new() };
                let ret = if ctx.arg(2) > 0x1000 { ctx.mem.read_cstring(ctx.arg(2), 128).unwrap_or_default() } else { "clip:vnode;".into() };
                if !name.is_empty() && self.filters.len() < 128 {
                    self.filters.push(SynthFilterSpec { name, args, return_type: ret });
                }
                Ok(ThunkOutcome::Int(1))
            }
            CB_VS_NOOP => Ok(ThunkOutcome::Int(4 << 16)),
            other => Err(PluginHostError::Abi(format!("unknown VapourSynth callback {other}"))),
        }
    }
}

/// Cross-platform Zero-JIT host & inspector for VapourSynth R4, AviSynth+, and Movavi C++ DLLs.
#[derive(Clone)]
pub struct VideoExtDllHost {
    summary: VideoExtDllSummary,
    companions: Vec<CompanionLibrary>,
}

impl VideoExtDllHost {
    pub fn from_bytes(bytes: Vec<u8>, file_hint: Option<&str>, limits: Limits) -> Result<Self> {
        Self::from_bytes_with_companions(bytes, Vec::new(), file_hint, limits)
    }

    pub fn from_bytes_with_companions(bytes: Vec<u8>, mut companions: Vec<CompanionLibrary>, file_hint: Option<&str>, limits: Limits) -> Result<Self> {
        if bytes.len() > limits.max_binary_bytes {
            return Err(PluginHostError::Limit(format!("binary size {} exceeds limit", bytes.len())));
        }
        let mut mem = PagedMemory::new(limits.max_memory_bytes);
        let (info, _) = load_any_image(&bytes, &mut mem)?;
        if companions.is_empty()
            && let Some(hint) = file_hint
        {
            companions = discover_companions_from_path(std::path::Path::new(hint), &info.imports, limits.max_binary_bytes);
        }

        let companion_names: Vec<String> = companions.iter().map(|c| c.name.clone()).collect();
        if let Some(vs_entry) = info.exports.get("VapourSynthPluginInit2").or_else(|| info.exports.get("_VapourSynthPluginInit2")).copied() {
            let summary = probe_vapoursynth(&info, vs_entry, mem, &companions, companion_names, limits)?;
            return Ok(Self { summary, companions });
        }

        if info.exports.contains_key("AvisynthPluginInit3") || info.exports.contains_key("_AvisynthPluginInit3") {
            let stem = stem_from_hint(file_hint, "AviSynthPlugin");
            return Ok(Self {
                summary: VideoExtDllSummary {
                    plugin_format: PluginFormat::VapourSynth,
                    binary_format: info.format,
                    arch: info.arch,
                    guest_os: info.os,
                    identifier: format!("avs.{stem}"),
                    plugin_namespace: stem.to_ascii_lowercase(),
                    description: format!("AviSynth+ 64-bit C++ filter plugin ({stem})"),
                    module_category: "VideoFilter".into(),
                    registered_filters: Vec::new(),
                    rtti_classes: scan_movavi_or_cpp_rtti(&bytes),
                    companion_libraries: companion_names,
                },
                companions,
            });
        }

        if is_movavi_module(&info, &bytes) {
            let summary = inspect_movavi_module(&info, &bytes, file_hint, companion_names);
            return Ok(Self { summary, companions });
        }

        Err(PluginHostError::MissingEntrypoint("expected VapourSynthPluginInit2, AvisynthPluginInit3, or Movavi C++ module exports".into()))
    }

    pub fn summary(&self) -> &VideoExtDllSummary {
        &self.summary
    }

    pub fn companions(&self) -> &[CompanionLibrary] {
        &self.companions
    }
}

fn probe_vapoursynth(
    info: &super::LoadedImageInfo,
    vs_entry: u64,
    mem: PagedMemory,
    companions: &[CompanionLibrary],
    companion_libraries: Vec<String>,
    limits: Limits,
) -> Result<VideoExtDllSummary> {
    let mut vm = GuestVm::new(info.arch, info.os, mem, limits);
    link_and_init_all(&mut vm, info, companions, true)?;

    // VSPLUGINAPI v4 struct:
    // +0x00 getAPIVersion()
    // +0x08 configPlugin(...)
    // +0x10 registerFunction(...)
    let vspapi = vm.mem.heap_alloc(32, true)?;
    let get_ver = vm.register_host_callback(CB_VS_NOOP);
    let cfg_fn = vm.register_host_callback(CB_VS_CONFIG_PLUGIN);
    let reg_fn = vm.register_host_callback(CB_VS_REGISTER_FUNC);
    vm.mem.write_u64(vspapi, get_ver)?;
    vm.mem.write_u64(vspapi + 0x08, cfg_fn)?;
    vm.mem.write_u64(vspapi + 0x10, reg_fn)?;

    let plugin_handle = vm.mem.heap_alloc(16, true)?;
    let mut state = VsInitState { identifier: String::new(), namespace: String::new(), description: String::new(), filters: Vec::new() };
    let _ = vm.call_guest(vs_entry, &[plugin_handle, vspapi], &mut state)?;

    Ok(VideoExtDllSummary {
        plugin_format: PluginFormat::VapourSynth,
        binary_format: info.format,
        arch: info.arch,
        guest_os: info.os,
        identifier: if state.identifier.is_empty() { "org.vapoursynth.plugin".into() } else { state.identifier },
        plugin_namespace: if state.namespace.is_empty() { "vs".into() } else { state.namespace },
        description: state.description,
        module_category: "VapourSynthR4".into(),
        registered_filters: state.filters,
        rtti_classes: Vec::new(),
        companion_libraries,
    })
}

pub(crate) fn is_movavi_module(info: &super::LoadedImageInfo, bytes: &[u8]) -> bool {
    info.exports.keys().any(|k| k.contains("Movavi@@"))
        || info.imports.iter().any(|imp| imp.name.contains("Movavi@@") || imp.library.starts_with("Fnd"))
        || bytes.windows(8).any(|w| w == b"Movavi@@")
}

fn inspect_movavi_module(info: &super::LoadedImageInfo, bytes: &[u8], file_hint: Option<&str>, companion_libraries: Vec<String>) -> VideoExtDllSummary {
    let stem = stem_from_hint(file_hint, "MovaviModule");
    let rtti_classes = scan_movavi_or_cpp_rtti(bytes);
    let lower = stem.to_ascii_lowercase();
    let category = if lower.contains("effect") || rtti_classes.iter().any(|c| c.starts_with("Effect")) {
        "MovaviEffect"
    } else if lower.contains("filter") {
        "MovaviFilter"
    } else if lower.contains("analyzer") || lower.contains("beat") || lower.contains("whisper") {
        "MovaviAnalyzer"
    } else if lower.contains("encoder") || lower.contains("decoder") || lower.contains("muxer") || lower.contains("codec") {
        "MovaviCodec"
    } else if lower.contains("capture") || lower.starts_with("scutil") {
        "MovaviCapture"
    } else if lower.contains("plugin") {
        "MovaviPluginLoader"
    } else {
        "MovaviCoreModule"
    };

    VideoExtDllSummary {
        plugin_format: PluginFormat::MovaviModule,
        binary_format: info.format,
        arch: info.arch,
        guest_os: info.os,
        identifier: format!("com.movavi.module.{lower}"),
        plugin_namespace: "movavi".into(),
        description: format!("Movavi C++ 64-bit module `{stem}` ({} C++ classes, {} exports)", rtti_classes.len(), info.exports.len()),
        module_category: category.into(),
        registered_filters: Vec::new(),
        rtti_classes,
        companion_libraries,
    }
}

fn scan_movavi_or_cpp_rtti(bytes: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 8 < bytes.len() && out.len() < 96 {
        if (bytes[i..i + 4] == *b".?AV" || bytes[i..i + 4] == *b".?AU")
            && let Some(end) = bytes[i + 4..bytes.len().min(i + 128)].iter().position(|&b| b == b'@' || !b.is_ascii_graphic())
        {
            let cls = &bytes[i + 4..i + 4 + end];
            if cls.len() >= 3
                && cls.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_')
                && let Ok(s) = std::str::from_utf8(cls)
                && !out.iter().any(|x| x == s)
            {
                out.push(s.to_string());
            }
            i += 4 + end;
            continue;
        }
        i += 1;
    }
    out.sort();
    out
}

fn stem_from_hint(file_hint: Option<&str>, fallback: &str) -> String {
    file_hint
        .and_then(|p| std::path::Path::new(p).file_stem())
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback.into())
}
