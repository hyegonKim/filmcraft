//! Multi-module dynamic linker for C++ binary plugins that depend on companion `.dll`, `.dylib`,
//! or `.so` shared libraries in the same directory or bundle.

#[cfg(not(target_arch = "wasm32"))]
use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::crt::GuestVm;
use super::mem::PagedMemory;
use super::{ImportSymbol, LoadedImageInfo, PluginHostError, Result, elf, macho, pe};

/// Virtual base address for the first companion shared library (`+4 GiB` sparse stride per module).
pub const COMPANION_BASE_START: u64 = 0x0000_0010_0000_0000;
pub const COMPANION_STRIDE: u64 = 0x0000_0001_0000_0000;
pub const MAX_COMPANION_MODULES: usize = 12;

/// One companion shared library (`.dll`, `.dylib`, `.so`) packaged alongside a C++ plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanionLibrary {
    pub name: String,
    pub bytes: Vec<u8>,
}

/// Normalizes a dynamic library filename (`"FooCore.DLL"` -> `"foocore"`, `"libfoo.so.2"` -> `"foo"`).
pub fn normalize_lib_stem(raw: &str) -> String {
    let fname = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim().to_ascii_lowercase();
    let without_ver = if let Some((prefix, _)) = fname.split_once(".so.") {
        prefix
    } else {
        fname
            .strip_suffix(".dll")
            .or_else(|| fname.strip_suffix(".dylib"))
            .or_else(|| fname.strip_suffix(".so"))
            .or_else(|| fname.strip_suffix(".bundle"))
            .or_else(|| fname.strip_suffix(".framework"))
            .unwrap_or(&fname)
    };
    without_ver.strip_prefix("lib").filter(|s| !s.is_empty()).unwrap_or(without_ver).to_string()
}

/// Returns `true` if `lib_name` is an OS, CRT, or built-in Adobe host SDK library handled by `crt.rs`.
pub fn is_system_or_host_shim_library(lib_name: &str) -> bool {
    let lower = lib_name.rsplit(['/', '\\']).next().unwrap_or(lib_name).trim().to_ascii_lowercase();
    if lower.is_empty()
        || lower.starts_with("api-ms-win-")
        || lower.starts_with("ext-ms-win-")
        || lower.starts_with("vcruntime")
        || lower.starts_with("msvcp")
        || lower.starts_with("msvcr")
        || lower.starts_with("ucrtbase")
        || lower.starts_with("concrt")
        || lower.starts_with("vcomp")
        || lower.starts_with("libsystem")
        || lower.starts_with("libc++")
        || lower.starts_with("libstdc++")
        || lower.starts_with("libobjc")
        || lower.starts_with("libc.so")
        || lower.starts_with("libm.so")
        || lower.starts_with("libdl.so")
        || lower.starts_with("libpthread.so")
        || lower.starts_with("librt.so")
        || lower.starts_with("libgcc_s")
        || lower.starts_with("ld-linux")
        || lower.starts_with("liblog.so")
        || lower.starts_with("libandroid")
    {
        return true;
    }
    matches!(
        lower.as_str(),
        "kernel32.dll"
            | "kernelbase.dll"
            | "ntdll.dll"
            | "user32.dll"
            | "gdi32.dll"
            | "gdiplus.dll"
            | "advapi32.dll"
            | "ole32.dll"
            | "oleaut32.dll"
            | "shell32.dll"
            | "comdlg32.dll"
            | "comctl32.dll"
            | "shlwapi.dll"
            | "imm32.dll"
            | "version.dll"
            | "winmm.dll"
            | "ws2_32.dll"
            | "crypt32.dll"
            | "bcrypt.dll"
            | "secur32.dll"
            | "rpcrt4.dll"
            | "uxtheme.dll"
            | "dwmapi.dll"
            | "dbghelp.dll"
            | "mscoree.dll"
            | "opengl32.dll"
            | "d3d11.dll"
            | "dxgi.dll"
            | "plugin.dll"
            | "spbasic.dll"
            | "aifm.dll"
            | "pf.dll"
            | "u.dll"
            | "corefoundation"
            | "foundation"
            | "appkit"
            | "coregraphics"
            | "coreservices"
            | "accelerate"
    )
}

pub(crate) fn load_any_image_at<'a>(bytes: &'a [u8], mem: &mut PagedMemory, base_override: Option<u64>) -> Result<(LoadedImageInfo, Vec<&'a [u8]>)> {
    if pe::is_pe_binary(bytes) {
        pe::load_pe64_at(bytes, mem, base_override)
    } else if macho::is_macho_or_fat(bytes) {
        macho::load_macho64_at(bytes, mem, base_override)
    } else if elf::is_elf64(bytes) {
        elf::load_elf64_at(bytes, mem, base_override)
    } else {
        Err(PluginHostError::InvalidBinary("expected 64-bit PE32+, Mach-O/Universal, or ELF64 shared library".into()))
    }
}

/// Discovers non-system companion `.dll`/`.dylib`/`.so` libraries next to `plugin_path` on native hosts.
#[cfg(not(target_arch = "wasm32"))]
pub fn discover_companions_from_path(plugin_path: &std::path::Path, primary_imports: &[ImportSymbol], max_binary_bytes: usize) -> Vec<CompanionLibrary> {
    let Some(parent) = plugin_path.parent() else {
        return Vec::new();
    };
    let mut search_dirs = vec![parent.to_path_buf()];
    if let Some(grand) = parent.parent() {
        search_dirs.push(grand.to_path_buf());
        search_dirs.push(grand.join("Frameworks"));
        search_dirs.push(grand.join("Libraries"));
    }

    let mut visited = HashSet::new();
    if let Some(self_name) = plugin_path.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()) {
        visited.insert(self_name);
    }

    let mut queue: Vec<String> = primary_imports.iter().map(|i| i.library.clone()).filter(|lib| !is_system_or_host_shim_library(lib)).collect();

    let mut out = Vec::new();
    while let Some(req_lib) = queue.pop() {
        if out.len() >= MAX_COMPANION_MODULES {
            break;
        }
        let base_name = req_lib.rsplit(['/', '\\']).next().unwrap_or(&req_lib).trim();
        if base_name.is_empty() || is_system_or_host_shim_library(base_name) {
            continue;
        }
        let key = base_name.to_ascii_lowercase();
        if !visited.insert(key) {
            continue;
        }
        let Some((found_name, bytes)) = find_library_in_dirs(&search_dirs, base_name, max_binary_bytes) else {
            continue;
        };
        // Inspect transitive imports so 2-hop companion chains (`Plugin.aex` -> `A.dll` -> `B.dll`) also load.
        let mut probe_mem = PagedMemory::new(64 << 20);
        if let Ok((info, _)) = load_any_image_at(&bytes, &mut probe_mem, Some(COMPANION_BASE_START)) {
            for imp in &info.imports {
                if !is_system_or_host_shim_library(&imp.library) {
                    queue.push(imp.library.clone());
                }
            }
        }
        out.push(CompanionLibrary { name: found_name, bytes });
    }
    out
}

#[cfg(target_arch = "wasm32")]
pub fn discover_companions_from_path(_plugin_path: &std::path::Path, _primary_imports: &[ImportSymbol], _max_binary_bytes: usize) -> Vec<CompanionLibrary> {
    Vec::new()
}

#[cfg(not(target_arch = "wasm32"))]
fn find_library_in_dirs(dirs: &[std::path::PathBuf], requested: &str, max_bytes: usize) -> Option<(String, Vec<u8>)> {
    let req_lower = requested.to_ascii_lowercase();
    for dir in dirs {
        let direct = dir.join(requested);
        if let Some(res) = read_bounded_library(&direct, max_bytes) {
            return Some(res);
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let fname = entry.file_name().to_string_lossy().into_owned();
            if fname.to_ascii_lowercase() == req_lower
                && let Some(res) = read_bounded_library(&entry.path(), max_bytes)
            {
                return Some(res);
            }
        }
    }
    None
}

#[cfg(not(target_arch = "wasm32"))]
fn read_bounded_library(path: &std::path::Path, max_bytes: usize) -> Option<(String, Vec<u8>)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > max_bytes as u64 {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if !(pe::is_pe_binary(&bytes) || macho::is_macho_or_fat(&bytes) || elf::is_elf64(&bytes)) {
        return None;
    }
    let name = path.file_name()?.to_string_lossy().into_owned();
    Some((name, bytes))
}

/// Maps all compatible companion libraries into `vm`, binds companion + primary imports, and runs
/// `DllMain(DLL_PROCESS_ATTACH)` initializers in dependency order before returning.
pub fn link_and_init_all(vm: &mut GuestVm, primary: &LoadedImageInfo, companions: &[CompanionLibrary], run_primary_dll_attach: bool) -> Result<()> {
    let mut loaded_companions: Vec<LoadedImageInfo> = Vec::new();
    for (idx, comp) in companions.iter().take(MAX_COMPANION_MODULES).enumerate() {
        let target_base = COMPANION_BASE_START + (idx as u64) * COMPANION_STRIDE;
        let Ok((info, _)) = load_any_image_at(&comp.bytes, &mut vm.mem, Some(target_base)) else {
            continue;
        };
        if info.arch != primary.arch {
            continue;
        }
        vm.register_companion_module(&comp.name, info.image_base, info.exports.clone());
        loaded_companions.push(info);
    }
    // Also expose primary exports for GetModuleHandle(NULL) + GetProcAddress self-lookups.
    vm.register_companion_module("__primary__", primary.image_base, primary.exports.clone());

    for comp_info in &loaded_companions {
        vm.bind_imports(&comp_info.imports)?;
    }
    vm.bind_imports(&primary.imports)?;

    // Initialize companions in reverse discovery order (leaf dependencies first).
    for comp_info in loaded_companions.iter().rev() {
        vm.run_dll_attach(comp_info.image_base, comp_info.dll_entry)?;
    }
    if run_primary_dll_attach {
        vm.run_dll_attach(primary.image_base, primary.dll_entry)?;
    }
    Ok(())
}
