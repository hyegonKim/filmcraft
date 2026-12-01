//! Memory-safe, zero-JIT cross-platform C++ binary plugin loader, multi-DLL dynamic linker,
//! dual-ISA (`x86_64` + `AArch64`) user-mode CPU emulator, and Host SDK runtime for `.8bf`,
//! `.8bi`, `.prm`, `.aex`, `.aip`, `.ofx`, `Frei0r`, `VapourSynth`, `.clap`, `.vst3`, `LADSPA`,
//! `.amio`, `.apln`, `.api`, `.arx`, `.xll`, and `Movavi` C++ modules across **iOS, Android,
//! macOS, Linux, Windows, and WebAssembly**.

#![allow(clippy::cognitive_complexity, dead_code)]

pub mod aarch64;
pub mod bundle;
pub mod crt;
pub mod elf;
pub mod host_8bf;
pub mod host_8bi;
pub mod host_ae_prm;
pub mod host_aip;
pub mod host_audio;
pub mod host_doc_cad;
pub mod host_frei0r;
pub mod host_ofx;
pub mod host_video_ext;
pub mod linker;
pub mod macho;
pub mod mem;
pub mod pe;
pub mod pipl;
pub mod x86_64;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[cfg(not(target_arch = "wasm32"))]
pub use bundle::load_plugin_package_from_path;
pub use bundle::{
    PreparedPluginPackage, extract_apple_rsrc_fork_items, is_supported_executable, is_zip_archive, pack_portable_plugin_bundle, prepare_plugin_input,
};

pub use host_8bf::{Filter8bfHost, ImageBuffer8bf, PixelDepth8bf};
pub use host_8bi::Format8biHost;
pub use host_ae_prm::{AeParamKind, AeParamSpec, AePrmHost, RgbaFrame};
pub use host_aip::{AipBezierSegment, AipHost, AipRegistrationProbe, AipSubpath};
pub use host_audio::{AudioDllHost, AudioDllSummary};
pub use host_doc_cad::{DocCadDllHost, DocCadDllSummary};
pub use host_frei0r::{
    F0R_COLOR_MODEL_BGRA8888, F0R_COLOR_MODEL_PACKED32, F0R_COLOR_MODEL_RGBA8888, F0R_PARAM_BOOL, F0R_PARAM_COLOR, F0R_PARAM_DOUBLE, F0R_PARAM_POSITION,
    F0R_PARAM_STRING, F0R_PLUGIN_TYPE_FILTER, F0R_PLUGIN_TYPE_MIXER2, F0R_PLUGIN_TYPE_MIXER3, F0R_PLUGIN_TYPE_SOURCE, Frei0rHost, Frei0rParamSpec,
    Frei0rPluginSummary,
};
pub use host_ofx::{OfxHostRuntime, OfxParamSpec, OfxPluginSummary};
pub use host_video_ext::{SynthFilterSpec, VideoExtDllHost, VideoExtDllSummary};
pub use linker::{CompanionLibrary, discover_companions_from_path, link_and_init_all};
pub use pipl::PiplMetadata;

/// Errors returned by the cross-platform C++ binary plugin loader and VM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginHostError {
    InvalidBinary(String),
    UnsupportedArch(String),
    MissingEntrypoint(String),
    MemoryFault(String),
    CpuTrap(String),
    Limit(String),
    Abi(String),
    PluginError(i32),
}

impl std::fmt::Display for PluginHostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidBinary(msg) => write!(f, "invalid binary plugin image: {msg}"),
            Self::UnsupportedArch(msg) => write!(f, "unsupported binary architecture: {msg}"),
            Self::MissingEntrypoint(msg) => write!(f, "plugin entrypoint not found: {msg}"),
            Self::MemoryFault(msg) => write!(f, "guest memory fault: {msg}"),
            Self::CpuTrap(msg) => write!(f, "CPU trap: {msg}"),
            Self::Limit(msg) => write!(f, "resource limit exceeded: {msg}"),
            Self::Abi(msg) => write!(f, "host SDK ABI error: {msg}"),
            Self::PluginError(code) => write!(f, "plugin returned error code {code}"),
        }
    }
}

impl std::error::Error for PluginHostError {}

pub type Result<T> = std::result::Result<T, PluginHostError>;

/// Resource caps enforced on untrusted third-party C++ binary plugins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    pub max_binary_bytes: usize,
    pub max_memory_bytes: usize,
    pub instruction_budget: u64,
    pub max_call_depth: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_binary_bytes: 64 << 20,  // 64 MiB binary cap
            max_memory_bytes: 256 << 20, // 256 MiB guest address space cap
            instruction_budget: 25_000_000,
            max_call_depth: 128,
        }
    }
}

/// CPU instruction set of the compiled C++ binary plugin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestArch {
    X86_64,
    AArch64,
}

/// Original target OS ABI of the compiled C++ binary plugin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestOs {
    Windows,
    MacOs,
    Linux,
    Android,
}

/// Executable container format of the C++ binary plugin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BinaryFormat {
    Pe64,
    MachO64,
    Elf64,
}

/// Supported third-party C++ binary DLL/bundle plugin families across the Craft Suite.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginFormat {
    Photoshop8bf,
    Photoshop8bi,
    PremierePrm,
    AfterEffectsAex,
    IllustratorAip,
    OpenFx,
    Frei0r,
    VapourSynth,
    ClapAudio,
    Vst3Audio,
    LadspaAudio,
    AuditionAmio,
    InDesignApln,
    AcrobatApi,
    AutoCadArx,
    ExcelXll,
    MovaviModule,
}

impl PluginFormat {
    pub fn from_extension(path_or_name: &str) -> Option<Self> {
        let lower = path_or_name.trim().to_ascii_lowercase();
        if lower.ends_with(".8bf") {
            Some(Self::Photoshop8bf)
        } else if lower.ends_with(".8bi") || lower.ends_with(".8ba") || lower.ends_with(".8li") {
            Some(Self::Photoshop8bi)
        } else if lower.ends_with(".prm") {
            Some(Self::PremierePrm)
        } else if lower.ends_with(".aex") {
            Some(Self::AfterEffectsAex)
        } else if lower.ends_with(".aip") {
            Some(Self::IllustratorAip)
        } else if lower.ends_with(".ofx") {
            Some(Self::OpenFx)
        } else if lower.ends_with(".frei0r") || lower.contains("frei0r") {
            Some(Self::Frei0r)
        } else if lower.ends_with(".vpydll") || lower.contains("vapoursynth") {
            Some(Self::VapourSynth)
        } else if lower.ends_with(".clap") {
            Some(Self::ClapAudio)
        } else if lower.ends_with(".vst3") {
            Some(Self::Vst3Audio)
        } else if lower.ends_with(".ladspa") || lower.contains("ladspa") {
            Some(Self::LadspaAudio)
        } else if lower.ends_with(".amio") {
            Some(Self::AuditionAmio)
        } else if lower.ends_with(".apln") || lower.ends_with(".rpln") || lower.ends_with(".pln") {
            Some(Self::InDesignApln)
        } else if lower.ends_with(".api") {
            Some(Self::AcrobatApi)
        } else if lower.ends_with(".arx") || lower.ends_with(".crx") || lower.ends_with(".dbx") {
            Some(Self::AutoCadArx)
        } else if lower.ends_with(".xll") {
            Some(Self::ExcelXll)
        } else {
            None
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Photoshop8bf => "8bf",
            Self::Photoshop8bi => "8bi",
            Self::PremierePrm => "prm",
            Self::AfterEffectsAex => "aex",
            Self::IllustratorAip => "aip",
            Self::OpenFx => "ofx",
            Self::Frei0r => "frei0r",
            Self::VapourSynth => "dll",
            Self::ClapAudio => "clap",
            Self::Vst3Audio => "vst3",
            Self::LadspaAudio => "ladspa",
            Self::AuditionAmio => "amio",
            Self::InDesignApln => "apln",
            Self::AcrobatApi => "api",
            Self::AutoCadArx => "arx",
            Self::ExcelXll => "xll",
            Self::MovaviModule => "dll",
        }
    }
}

/// One imported dynamic symbol slot (`IAT` entry on PE32+, `__got` / `__stubs` on Mach-O, `.got.plt` on ELF64).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportSymbol {
    pub library: String,
    pub name: String,
    pub slot_addr: u64,
}

/// Mapped binary image summary inside guest memory.
#[derive(Clone, Debug)]
pub struct LoadedImageInfo {
    pub format: BinaryFormat,
    pub arch: GuestArch,
    pub os: GuestOs,
    pub image_base: u64,
    pub dll_entry: Option<u64>,
    pub exports: BTreeMap<String, u64>,
    pub imports: Vec<ImportSymbol>,
}

/// Static inspection summary for any supported C++ binary DLL/bundle plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginDescriptor {
    pub plugin_format: PluginFormat,
    pub binary_format: BinaryFormat,
    pub arch: GuestArch,
    pub guest_os: GuestOs,
    pub entrypoint_symbol: String,
    pub entrypoint_addr: u64,
    pub pipl: PiplMetadata,
    pub exported_symbols: Vec<String>,
}

/// Inspects a compiled C++ binary plugin (or macOS `.plugin`/`.vst3`/`.ofx.bundle` directory /
/// mobile `.zip`/`.craftpkg` archive) on any platform without executing it.
pub fn inspect_plugin_binary(bytes: &[u8], file_hint: Option<&str>) -> Result<PluginDescriptor> {
    let max_bytes = Limits::default().max_binary_bytes;
    if bytes.len() > max_bytes {
        return Err(PluginHostError::Limit(format!("binary size {} exceeds limit", bytes.len())));
    }
    let pkg = bundle::prepare_plugin_input(bytes.to_vec(), Vec::new(), file_hint, max_bytes)?;
    let eff_hint = Some(pkg.primary_name.as_str()).or(file_hint);
    let mut mem = mem::PagedMemory::new(64 << 20);
    let (info, mut rsrc_blobs) = load_any_image(&pkg.primary_bytes, &mut mem)?;
    for extra in &pkg.extra_rsrc_blobs {
        rsrc_blobs.push(extra.as_slice());
    }
    let pipl = pipl::parse_pipl_from_blobs(&rsrc_blobs, &pkg.primary_bytes);
    let hint_fmt = eff_hint.and_then(PluginFormat::from_extension).or_else(|| file_hint.and_then(PluginFormat::from_extension));
    let plugin_format = pipl.format_hint.or(hint_fmt).unwrap_or_else(|| infer_format_from_exports_and_image(&info, &pkg.primary_bytes));
    let (ep_name, ep_addr) = resolve_plugin_entrypoint(&info, &pipl, plugin_format)?;
    Ok(PluginDescriptor {
        plugin_format,
        binary_format: info.format,
        arch: info.arch,
        guest_os: info.os,
        entrypoint_symbol: ep_name,
        entrypoint_addr: ep_addr,
        pipl,
        exported_symbols: info.exports.keys().cloned().collect(),
    })
}

pub(crate) fn load_any_image<'a>(bytes: &'a [u8], mem: &mut mem::PagedMemory) -> Result<(LoadedImageInfo, Vec<&'a [u8]>)> {
    if pe::is_pe_binary(bytes) {
        pe::load_pe64(bytes, mem)
    } else if macho::is_macho_or_fat(bytes) {
        macho::load_macho64(bytes, mem)
    } else if elf::is_elf64(bytes) {
        elf::load_elf64(bytes, mem)
    } else {
        Err(PluginHostError::InvalidBinary(
            "expected 64-bit PE32+ (.8bf/.8bi/.prm/.aex/.aip/.ofx/.frei0r/.vst3/.clap/.ladspa/.amio/.apln/.api/.arx/.xll/.dll), Mach-O/Universal, or ELF64 (.so) binary"
                .into(),
        ))
    }
}

fn infer_format_from_exports_and_image(info: &LoadedImageInfo, bytes: &[u8]) -> PluginFormat {
    let exports = &info.exports;
    if exports.contains_key("OfxGetPlugin") || exports.contains_key("_OfxGetPlugin") {
        PluginFormat::OpenFx
    } else if exports.contains_key("f0r_get_plugin_info") || exports.contains_key("_f0r_get_plugin_info") {
        PluginFormat::Frei0r
    } else if exports.contains_key("VapourSynthPluginInit2")
        || exports.contains_key("_VapourSynthPluginInit2")
        || exports.contains_key("AvisynthPluginInit3")
        || exports.contains_key("_AvisynthPluginInit3")
    {
        PluginFormat::VapourSynth
    } else if exports.contains_key("clap_entry") || exports.contains_key("_clap_entry") {
        PluginFormat::ClapAudio
    } else if exports.contains_key("GetPluginFactory") || exports.contains_key("_GetPluginFactory") {
        PluginFormat::Vst3Audio
    } else if exports.contains_key("ladspa_descriptor") || exports.contains_key("_ladspa_descriptor") {
        PluginFormat::LadspaAudio
    } else if exports.contains_key("acrxEntryPoint") || exports.contains_key("_acrxEntryPoint") {
        PluginFormat::AutoCadArx
    } else if exports.contains_key("xlAutoOpen") || exports.contains_key("_xlAutoOpen") {
        PluginFormat::ExcelXll
    } else if exports.contains_key("GetPlugIn") || exports.contains_key("_GetPlugIn") {
        PluginFormat::InDesignApln
    } else if exports.contains_key("EntryPointFunc")
        || exports.contains_key("EffectMain")
        || exports.contains_key("EffectMainExtra")
        || exports.contains_key("MainEntry")
    {
        PluginFormat::AfterEffectsAex
    } else if exports.contains_key("xFilter") || exports.contains_key("xGPUFilterEntry") {
        PluginFormat::PremierePrm
    } else if host_video_ext::is_movavi_module(info, bytes) {
        PluginFormat::MovaviModule
    } else {
        PluginFormat::Photoshop8bf
    }
}

pub(crate) fn resolve_plugin_entrypoint(info: &LoadedImageInfo, pipl: &PiplMetadata, format: PluginFormat) -> Result<(String, u64)> {
    let mut candidates: Vec<&str> = Vec::new();
    match (info.os, info.arch) {
        (GuestOs::Windows, _) => {
            if let Some(s) = pipl.entry_win64.as_deref() {
                candidates.push(s);
            }
        }
        (GuestOs::MacOs | GuestOs::Linux | GuestOs::Android, GuestArch::AArch64) => {
            if let Some(s) = pipl.entry_mac_arm64.as_deref() {
                candidates.push(s);
            }
            if let Some(s) = pipl.entry_mac_x86_64.as_deref() {
                candidates.push(s);
            }
            if let Some(s) = pipl.entry_win64.as_deref() {
                candidates.push(s);
            }
        }
        (GuestOs::MacOs | GuestOs::Linux | GuestOs::Android, GuestArch::X86_64) => {
            if let Some(s) = pipl.entry_mac_x86_64.as_deref() {
                candidates.push(s);
            }
            if let Some(s) = pipl.entry_mac_arm64.as_deref() {
                candidates.push(s);
            }
            if let Some(s) = pipl.entry_win64.as_deref() {
                candidates.push(s);
            }
        }
    }
    let defaults: &[&str] = match format {
        PluginFormat::Photoshop8bf | PluginFormat::Photoshop8bi => &["PluginMain", "_PluginMain", "FilterMain"],
        PluginFormat::PremierePrm => &["EffectMain", "EffectMainExtra", "EntryPointFunc", "MainEntry", "xFilter", "PluginMain"],
        PluginFormat::AfterEffectsAex => &["EntryPointFunc", "EffectMain", "EffectMainExtra", "MainEntry", "PluginMain"],
        PluginFormat::IllustratorAip => &["PluginMain", "_PluginMain", "Main"],
        PluginFormat::OpenFx => &["OfxGetPlugin", "OfxGetNumberOfPlugins"],
        PluginFormat::Frei0r => &["f0r_get_plugin_info", "f0r_init", "f0r_construct"],
        PluginFormat::VapourSynth => &["VapourSynthPluginInit2", "AvisynthPluginInit3"],
        PluginFormat::ClapAudio => &["clap_entry"],
        PluginFormat::Vst3Audio => &["GetPluginFactory"],
        PluginFormat::LadspaAudio => &["ladspa_descriptor"],
        PluginFormat::AuditionAmio => &["AmioEntryPoint", "GetAmioInterface", "PluginMain"],
        PluginFormat::InDesignApln => &["GetPlugIn", "CraftFilterText", "PlugInMain"],
        PluginFormat::AcrobatApi => &["PlugInMain", "CraftFilterText"],
        PluginFormat::AutoCadArx => &["acrxEntryPoint"],
        PluginFormat::ExcelXll => &["xlAutoOpen"],
        PluginFormat::MovaviModule => &["qt_plugin_instance", "qt_plugin_query_metadata", "CreatePlugin"],
    };
    candidates.extend_from_slice(defaults);
    for cand in candidates {
        if let Some(&addr) = info.exports.get(cand) {
            return Ok((cand.to_string(), addr));
        }
        let underscored = format!("_{cand}");
        if let Some(&addr) = info.exports.get(&underscored) {
            return Ok((cand.to_string(), addr));
        }
    }
    if let Some((first_name, &first_addr)) = info.exports.iter().find(|(k, _)| !k.starts_with("PluginDataEntry") && !k.starts_with("NvOptimus")) {
        return Ok((first_name.clone(), first_addr));
    }
    if format == PluginFormat::MovaviModule {
        if let Some(ep) = info.dll_entry {
            return Ok(("DllMain".to_string(), ep));
        }
        return Ok(("ModuleBase".to_string(), info.image_base));
    }
    Err(PluginHostError::MissingEntrypoint(format!("no entrypoint found for {format:?}")))
}
