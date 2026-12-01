//! Cross-platform macOS CFBundle directory (`*.plugin`, `*.bundle`, `*.vst3`, `*.clap`,
//! `*.ofx.bundle`, `*.aex`, `*.prm`, `*.aip`, `*.framework`), Apple `.rsrc` resource-fork `PiPL`
//! extractor, and portable `.craftpkg` / `.zip` in-memory package unpacker & packer for **macOS,
//! iPadOS (`iOS`), Android (`Galaxy Tab`), Linux, Windows, and WebAssembly**.

#[cfg(not(target_arch = "wasm32"))]
use super::Limits;
#[cfg(not(target_arch = "wasm32"))]
use super::linker::discover_companions_from_path;
use super::linker::{CompanionLibrary, is_system_or_host_shim_library};
use super::{PluginHostError, Result, elf, macho, pe};

const MAX_ZIP_ENTRIES: usize = 256;
const MAX_RSRC_ITEMS: usize = 128;

/// Unpacked cross-platform plugin package ready for any Zero-JIT host (`from_bytes_with_companions`).
#[derive(Clone, Debug)]
pub struct PreparedPluginPackage {
    pub primary_name: String,
    pub primary_bytes: Vec<u8>,
    pub companions: Vec<CompanionLibrary>,
    pub extra_rsrc_blobs: Vec<Vec<u8>>,
}

#[derive(Clone, Debug)]
struct ArchiveEntry {
    name: String,
    data: Vec<u8>,
}

/// Returns `true` if `bytes` begins with a PKZIP local-header or empty-archive signature.
pub fn is_zip_archive(bytes: &[u8]) -> bool {
    bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06")
}

/// Returns `true` if `bytes` is a 64-bit `PE32+`, `Mach-O` / Universal Fat, or `ELF64` binary.
pub fn is_supported_executable(bytes: &[u8]) -> bool {
    pe::is_pe_binary(bytes) || macho::is_macho_or_fat(bytes) || elf::is_elf64(bytes)
}

/// Prepares `bytes` (either a raw `PE64`/`Mach-O`/`ELF64` binary, a `.zip`/`.craftpkg` bundle from
/// iPadOS/Android document pickers, or an empty buffer paired with a macOS bundle directory path in
/// `file_hint`) into a primary binary, companion libraries, and Apple `.rsrc` `PiPL` resource blobs.
pub fn prepare_plugin_input(
    bytes: Vec<u8>,
    companions: Vec<CompanionLibrary>,
    file_hint: Option<&str>,
    max_binary_bytes: usize,
) -> Result<PreparedPluginPackage> {
    #[cfg(not(target_arch = "wasm32"))]
    let mut companions = companions;
    if bytes.len() > max_binary_bytes {
        return Err(PluginHostError::Limit(format!("plugin package size {} exceeds limit {max_binary_bytes}", bytes.len())));
    }

    #[cfg(not(target_arch = "wasm32"))]
    if bytes.is_empty()
        && let Some(hint) = file_hint
    {
        let path = std::path::Path::new(hint);
        if path.exists() {
            let mut pkg = load_plugin_package_from_path(path, Limits { max_binary_bytes, ..Limits::default() })?;
            for c in companions {
                if !pkg.companions.iter().any(|existing| existing.name.eq_ignore_ascii_case(&c.name)) {
                    pkg.companions.push(c);
                }
            }
            return Ok(pkg);
        }
    }

    if bytes.is_empty() {
        return Err(PluginHostError::InvalidBinary("plugin binary is empty (0 bytes)".into()));
    }

    if is_zip_archive(&bytes) {
        let mut pkg = unpack_zip_plugin_package(&bytes, file_hint, max_binary_bytes)?;
        for c in companions {
            if !pkg.companions.iter().any(|existing| existing.name.eq_ignore_ascii_case(&c.name)) {
                pkg.companions.push(c);
            }
        }
        return Ok(pkg);
    }

    let primary_name = file_hint.and_then(|h| h.rsplit(['/', '\\']).next()).filter(|s| !s.is_empty()).unwrap_or("plugin.bin").to_string();

    #[cfg(not(target_arch = "wasm32"))]
    let mut extra_rsrc_blobs = Vec::new();
    #[cfg(target_arch = "wasm32")]
    let extra_rsrc_blobs = Vec::new();

    #[cfg(not(target_arch = "wasm32"))]
    if let Some(hint) = file_hint {
        let p = std::path::Path::new(hint);
        // If `hint` points inside `MyPlugin.plugin/Contents/MacOS/MyPlugin`, also load sibling
        // `Contents/Resources/*.rsrc` for macOS PiPL metadata and `Contents/Frameworks/*` dylibs!
        if let Some(contents_dir) = p.parent().and_then(std::path::Path::parent) {
            collect_rsrc_files_in_dir(&contents_dir.join("Resources"), &mut extra_rsrc_blobs, max_binary_bytes);
            if companions.is_empty() {
                collect_companion_binaries_in_dir(&contents_dir.join("Frameworks"), p.file_name(), &mut companions, max_binary_bytes);
            }
        }
        if companions.is_empty() {
            let mut probe_mem = super::mem::PagedMemory::new(64 << 20);
            if let Ok((info, _)) = super::load_any_image(&bytes, &mut probe_mem) {
                companions = discover_companions_from_path(p, &info.imports, max_binary_bytes);
            }
        }
    }

    Ok(PreparedPluginPackage { primary_name, primary_bytes: bytes, companions, extra_rsrc_blobs })
}

/// Loads a plugin from a filesystem path: supports flat binaries (`.8bf`, `.prm`, `.aex`, `.aip`,
/// `.dll`, `.dylib`, `.so`), **macOS / VST3 / CLAP / OpenFX directory bundles** (`*.plugin`,
/// `*.bundle`, `*.vst3`, `*.clap`, `*.ofx.bundle`), and **mobile `.zip` / `.craftpkg` packages**.
#[cfg(not(target_arch = "wasm32"))]
pub fn load_plugin_package_from_path(path: &std::path::Path, limits: Limits) -> Result<PreparedPluginPackage> {
    if path.is_file() {
        let meta = std::fs::metadata(path).map_err(|e| PluginHostError::InvalidBinary(format!("{}: {e}", path.display())))?;
        if meta.len() == 0 {
            return Err(PluginHostError::InvalidBinary(format!("{} is empty (0 bytes)", path.display())));
        }
        if meta.len() > limits.max_binary_bytes as u64 {
            return Err(PluginHostError::Limit(format!("{} exceeds {} bytes", path.display(), limits.max_binary_bytes)));
        }
        let bytes = std::fs::read(path).map_err(|e| PluginHostError::InvalidBinary(format!("{}: {e}", path.display())))?;
        if bytes.is_empty() {
            return Err(PluginHostError::InvalidBinary(format!("{} is empty (0 bytes)", path.display())));
        }
        let hint = path.to_string_lossy().into_owned();
        return prepare_plugin_input(bytes, Vec::new(), Some(&hint), limits.max_binary_bytes);
    }
    if !path.is_dir() {
        return Err(PluginHostError::InvalidBinary(format!("plugin path `{}` does not exist", path.display())));
    }

    let contents = if path.join("Contents").is_dir() { path.join("Contents") } else { path.to_path_buf() };
    let exec_subdirs = [
        "MacOS",
        "MacOS-arm64",
        "MacOS-x86-64",
        "MacOS-universal",
        "aarch64-linux",
        "arm64-v8a",
        "arm64-android",
        "x86_64-linux",
        "x86_64-win",
        "Win64",
        "arm64ec-win",
    ];
    let mut candidates: Vec<(i32, String, std::path::PathBuf, Vec<u8>)> = Vec::new();
    for (prio_idx, sub) in exec_subdirs.iter().enumerate() {
        let dir = contents.join(sub);
        collect_exec_candidates_in_dir(&dir, (exec_subdirs.len() - prio_idx) as i32 * 10, &mut candidates, limits.max_binary_bytes);
    }
    if candidates.is_empty() {
        collect_exec_candidates_in_dir(&contents, 1, &mut candidates, limits.max_binary_bytes);
    }
    if candidates.is_empty() {
        return Err(PluginHostError::InvalidBinary(format!("bundle `{}` contains no supported 64-bit executable binary", path.display())));
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let (_, primary_name_raw, primary_path, primary_bytes) = candidates.remove(0);

    // Preserve bundle extension hint (e.g. `Solarize.plugin` or `Blur.ofx.bundle` or `Synth.vst3`)
    let bundle_file_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(primary_name_raw);
    let mut companions = Vec::new();
    for (_, cname, _, cbytes) in candidates {
        if !is_system_or_host_shim_library(&cname) && companions.len() < super::linker::MAX_COMPANION_MODULES {
            companions.push(CompanionLibrary { name: cname, bytes: cbytes });
        }
    }
    collect_companion_binaries_in_dir(&contents.join("Frameworks"), primary_path.file_name(), &mut companions, limits.max_binary_bytes);
    collect_companion_binaries_in_dir(&contents.join("Libraries"), primary_path.file_name(), &mut companions, limits.max_binary_bytes);

    let mut extra_rsrc_blobs = Vec::new();
    collect_rsrc_files_in_dir(&contents.join("Resources"), &mut extra_rsrc_blobs, limits.max_binary_bytes);

    Ok(PreparedPluginPackage { primary_name: bundle_file_name, primary_bytes, companions, extra_rsrc_blobs })
}

#[cfg(not(target_arch = "wasm32"))]
fn collect_exec_candidates_in_dir(dir: &std::path::Path, base_score: i32, out: &mut Vec<(i32, String, std::path::PathBuf, Vec<u8>)>, max_bytes: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for ent in rd.flatten() {
        let p = ent.path();
        if p.is_file() {
            let Ok(meta) = ent.metadata() else { continue };
            if meta.len() == 0 || meta.len() > max_bytes as u64 {
                continue;
            }
            let Ok(bytes) = std::fs::read(&p) else { continue };
            if is_supported_executable(&bytes) {
                let fname = ent.file_name().to_string_lossy().into_owned();
                let bonus = score_binary_candidate(&fname, &bytes);
                out.push((base_score + bonus, fname, p, bytes));
            }
        } else if p.is_dir() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("vst3") || e.eq_ignore_ascii_case("framework")) {
            collect_exec_candidates_in_dir(&p, base_score, out, max_bytes);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn collect_companion_binaries_in_dir(dir: &std::path::Path, skip_name: Option<&std::ffi::OsStr>, companions: &mut Vec<CompanionLibrary>, max_bytes: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for ent in rd.flatten() {
        if companions.len() >= super::linker::MAX_COMPANION_MODULES {
            break;
        }
        let p = ent.path();
        if p.is_file() {
            if skip_name.is_some_and(|s| s == ent.file_name()) {
                continue;
            }
            let fname = ent.file_name().to_string_lossy().into_owned();
            if is_system_or_host_shim_library(&fname) || companions.iter().any(|c| c.name.eq_ignore_ascii_case(&fname)) {
                continue;
            }
            let Ok(meta) = ent.metadata() else { continue };
            if meta.len() == 0 || meta.len() > max_bytes as u64 {
                continue;
            }
            if let Ok(bytes) = std::fs::read(&p)
                && is_supported_executable(&bytes)
            {
                companions.push(CompanionLibrary { name: fname, bytes });
            }
        } else if p.is_dir() {
            collect_companion_binaries_in_dir(&p, skip_name, companions, max_bytes);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn collect_rsrc_files_in_dir(dir: &std::path::Path, out: &mut Vec<Vec<u8>>, max_bytes: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for ent in rd.flatten() {
        if out.len() >= MAX_RSRC_ITEMS {
            break;
        }
        let p = ent.path();
        if p.is_file()
            && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("rsrc"))
            && let Ok(meta) = ent.metadata()
            && meta.len() <= max_bytes as u64
            && let Ok(bytes) = std::fs::read(&p)
        {
            extract_apple_rsrc_fork_items(&bytes, out);
        }
    }
}

/// Extracts individual resource items from an Apple Resource Manager `.rsrc` fork (big-endian
/// `[data_offset, map_offset, data_len, map_len]` header), plus retains the raw `.rsrc` buffer as
/// a fallback so both `8BIM` binary `PiPL` and `JSON_PIPL` scanners succeed.
pub fn extract_apple_rsrc_fork_items(rsrc_bytes: &[u8], out: &mut Vec<Vec<u8>>) {
    if rsrc_bytes.len() >= 16 {
        let data_off = u32::from_be_bytes([rsrc_bytes[0], rsrc_bytes[1], rsrc_bytes[2], rsrc_bytes[3]]) as usize;
        let data_len = u32::from_be_bytes([rsrc_bytes[8], rsrc_bytes[9], rsrc_bytes[10], rsrc_bytes[11]]) as usize;
        if let Some(end) = data_off.checked_add(data_len)
            && end <= rsrc_bytes.len()
            && data_len >= 4
        {
            let mut cur = data_off;
            while cur + 4 <= end && out.len() < MAX_RSRC_ITEMS {
                let item_len = u32::from_be_bytes([rsrc_bytes[cur], rsrc_bytes[cur + 1], rsrc_bytes[cur + 2], rsrc_bytes[cur + 3]]) as usize;
                cur += 4;
                if item_len == 0 || cur + item_len > end {
                    break;
                }
                out.push(rsrc_bytes[cur..cur + item_len].to_vec());
                cur += item_len;
            }
        }
    }
    if !rsrc_bytes.is_empty() && out.len() < MAX_RSRC_ITEMS {
        out.push(rsrc_bytes.to_vec());
    }
}

/// Packs a primary plugin binary + all companion `.dll`/`.dylib`/`.so` modules + `.rsrc` `PiPL`
/// blobs into a single self-contained `.craftpkg` Stored ZIP archive so projects saved on Windows
/// run identically on **macOS, iPadOS, Android, Linux, and WebAssembly** with zero `.dll` files!
pub fn pack_portable_plugin_bundle(primary_name: &str, primary_bytes: &[u8], companions: &[CompanionLibrary], extra_rsrc_blobs: &[Vec<u8>]) -> Vec<u8> {
    let clean_primary = primary_name.rsplit(['/', '\\']).next().filter(|s| !s.is_empty()).unwrap_or("plugin.bin");
    let mut entries: Vec<(String, &[u8])> = Vec::with_capacity(1 + companions.len() + extra_rsrc_blobs.len());
    entries.push((format!("Contents/Binaries/{clean_primary}"), primary_bytes));
    for comp in companions {
        let cname = comp.name.rsplit(['/', '\\']).next().filter(|s| !s.is_empty()).unwrap_or("companion.bin");
        entries.push((format!("Contents/Frameworks/{cname}"), comp.bytes.as_slice()));
    }
    let mut rsrc_names = Vec::with_capacity(extra_rsrc_blobs.len());
    for idx in 0..extra_rsrc_blobs.len() {
        rsrc_names.push(format!("Contents/Resources/pipl_{idx}.rsrc"));
    }
    for (idx, blob) in extra_rsrc_blobs.iter().enumerate() {
        entries.push((rsrc_names[idx].clone(), blob.as_slice()));
    }
    build_stored_zip(&entries)
}

fn build_stored_zip(entries: &[(String, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    let mut count = 0u16;
    for (name, data) in entries {
        if count == u16::MAX {
            break;
        }
        let nb = name.as_bytes();
        let local_off = out.len() as u32;
        let sz = data.len() as u32;
        let crc = crc32_ieee(data);

        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // Stored (method 0)
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&sz.to_le_bytes());
        out.extend_from_slice(&sz.to_le_bytes());
        out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(nb);
        out.extend_from_slice(data);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&sz.to_le_bytes());
        central.extend_from_slice(&sz.to_le_bytes());
        central.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&local_off.to_le_bytes());
        central.extend_from_slice(nb);
        count += 1;
    }
    let cd_off = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn score_binary_candidate(entry_path: &str, bytes: &[u8]) -> i32 {
    let low = entry_path.to_ascii_lowercase();
    let mut score = 0i32;
    if low.contains("/binaries/") || low.contains("/macos/") || low.contains("/macos-arm64/") {
        score += 50;
    } else if low.contains("-win/") || low.contains("/win64/") || low.contains("-linux/") || low.contains("arm64") {
        score += 40;
    }
    if low.contains("/frameworks/") || low.contains("/libraries/") {
        score -= 80;
    }
    let fname = low.rsplit('/').next().unwrap_or(&low);
    if super::PluginFormat::from_extension(fname).is_some() {
        score += 35;
    }
    if fname.starts_with("lib") && (fname.ends_with(".dylib") || fname.ends_with(".so")) && !fname.contains("ladspa") && !fname.contains("frei0r") {
        score -= 15;
    }
    if macho::is_macho_or_fat(bytes) {
        score += 10;
    }
    score
}

fn unpack_zip_plugin_package(archive: &[u8], file_hint: Option<&str>, max_bytes: usize) -> Result<PreparedPluginPackage> {
    let entries = read_zip_entries(archive, max_bytes)?;
    let mut execs: Vec<(i32, String, Vec<u8>)> = Vec::new();
    let mut extra_rsrc_blobs: Vec<Vec<u8>> = Vec::new();

    for ent in entries {
        let fname = ent.name.rsplit('/').next().unwrap_or(&ent.name);
        if ent.name.starts_with("__MACOSX/") || fname.starts_with("._") {
            continue;
        }
        if fname.to_ascii_lowercase().ends_with(".rsrc") {
            extract_apple_rsrc_fork_items(&ent.data, &mut extra_rsrc_blobs);
            continue;
        }
        if is_supported_executable(&ent.data) {
            let sc = score_binary_candidate(&ent.name, &ent.data);
            execs.push((sc, ent.name, ent.data));
        }
    }
    if execs.is_empty() {
        return Err(PluginHostError::InvalidBinary("ZIP/craftpkg bundle contains no 64-bit PE32+, Mach-O, or ELF64 plugin binary".into()));
    }
    execs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let (_, primary_entry_path, primary_bytes) = execs.remove(0);

    let inferred_name = infer_bundle_hint_from_entry(&primary_entry_path, file_hint);
    let mut companions = Vec::new();
    for (_, path, data) in execs {
        let cname = path.rsplit('/').next().unwrap_or(&path).to_string();
        if !is_system_or_host_shim_library(&cname) && companions.len() < super::linker::MAX_COMPANION_MODULES {
            companions.push(CompanionLibrary { name: cname, bytes: data });
        }
    }
    Ok(PreparedPluginPackage { primary_name: inferred_name, primary_bytes, companions, extra_rsrc_blobs })
}

fn infer_bundle_hint_from_entry(entry_path: &str, outer_hint: Option<&str>) -> String {
    let leaf = entry_path.rsplit('/').next().unwrap_or(entry_path);
    if super::PluginFormat::from_extension(leaf).is_some() {
        return leaf.to_string();
    }
    // Check if an ancestor folder in the ZIP is e.g. `MyEffect.ofx.bundle` or `MySynth.vst3` or `Solarize.plugin`
    for seg in entry_path.split('/') {
        let low = seg.to_ascii_lowercase();
        if low.ends_with(".ofx.bundle") {
            return format!("{}.ofx", &seg[..seg.len() - 11]);
        }
        if super::PluginFormat::from_extension(seg).is_some() || low.ends_with(".plugin") || low.ends_with(".bundle") {
            return seg.to_string();
        }
    }
    if let Some(h) = outer_hint {
        let stripped = h.trim_end_matches(".zip").trim_end_matches(".ZIP").trim_end_matches(".craftpkg").trim_end_matches(".CRAFTPKG");
        if let Some(base) = stripped.rsplit(['/', '\\']).next().filter(|s| !s.is_empty()) {
            return base.to_string();
        }
    }
    leaf.to_string()
}

// ---------------------------------------------------------------------------
// Bounded Pure-Rust ZIP + RFC 1951 DEFLATE Reader (Zero External Crates)
// ---------------------------------------------------------------------------

fn u16_le(b: &[u8], off: usize) -> Option<u16> {
    let s = b.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn u32_le(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_zip_entries(archive: &[u8], max_total_bytes: usize) -> Result<Vec<ArchiveEntry>> {
    if archive.len() < 4 {
        return Err(PluginHostError::InvalidBinary("ZIP archive truncated".into()));
    }
    if let Some((cd_off, cd_count)) = find_eocd(archive) {
        return read_central_dir(archive, cd_off, cd_count, max_total_bytes);
    }
    read_local_headers(archive, max_total_bytes)
}

fn find_eocd(b: &[u8]) -> Option<(usize, usize)> {
    if b.len() < 22 {
        return None;
    }
    let min_off = b.len().saturating_sub(22 + 65_535);
    let mut pos = b.len() - 22;
    loop {
        if u32_le(b, pos) == Some(0x0605_4b50) {
            let count = u16_le(b, pos + 10)? as usize;
            let cd_off = u32_le(b, pos + 16)? as usize;
            if cd_off <= pos {
                return Some((cd_off, count));
            }
        }
        if pos <= min_off {
            break;
        }
        pos -= 1;
    }
    None
}

fn read_central_dir(b: &[u8], mut off: usize, count: usize, max_total: usize) -> Result<Vec<ArchiveEntry>> {
    let cap = count.min(MAX_ZIP_ENTRIES);
    let mut out = Vec::new();
    let mut total_uncomp = 0usize;
    for _ in 0..cap {
        if u32_le(b, off) != Some(0x0201_4b50) {
            break;
        }
        let method = u16_le(b, off + 10).ok_or_else(|| PluginHostError::InvalidBinary("truncated ZIP central header".into()))?;
        let comp_sz = u32_le(b, off + 20).ok_or_else(|| PluginHostError::InvalidBinary("truncated ZIP central header".into()))? as usize;
        let uncomp_sz = u32_le(b, off + 24).ok_or_else(|| PluginHostError::InvalidBinary("truncated ZIP central header".into()))? as usize;
        let name_len = u16_le(b, off + 28).ok_or_else(|| PluginHostError::InvalidBinary("truncated ZIP central header".into()))? as usize;
        let extra_len = u16_le(b, off + 30).ok_or_else(|| PluginHostError::InvalidBinary("truncated ZIP central header".into()))? as usize;
        let comment_len = u16_le(b, off + 32).ok_or_else(|| PluginHostError::InvalidBinary("truncated ZIP central header".into()))? as usize;
        let local_off = u32_le(b, off + 42).ok_or_else(|| PluginHostError::InvalidBinary("truncated ZIP central header".into()))? as usize;

        let name_start = off.checked_add(46).ok_or_else(|| PluginHostError::InvalidBinary("ZIP offset overflow".into()))?;
        let name_end = name_start.checked_add(name_len).ok_or_else(|| PluginHostError::InvalidBinary("ZIP offset overflow".into()))?;
        let name_bytes = b.get(name_start..name_end).ok_or_else(|| PluginHostError::InvalidBinary("truncated ZIP name".into()))?;
        let name = sanitize_zip_path(&String::from_utf8_lossy(name_bytes));
        off = name_end
            .checked_add(extra_len)
            .and_then(|x| x.checked_add(comment_len))
            .ok_or_else(|| PluginHostError::InvalidBinary("ZIP central header overflow".into()))?;
        if name.is_empty() || name.ends_with('/') {
            continue;
        }
        let data = extract_zip_payload(b, local_off, method, comp_sz, uncomp_sz, &mut total_uncomp, max_total)?;
        out.push(ArchiveEntry { name, data });
    }
    Ok(out)
}

fn read_local_headers(b: &[u8], max_total: usize) -> Result<Vec<ArchiveEntry>> {
    let mut off = 0usize;
    let mut out = Vec::new();
    let mut total_uncomp = 0usize;
    for _ in 0..MAX_ZIP_ENTRIES {
        let Some(sig) = u32_le(b, off) else { break };
        if sig != 0x0403_4b50 {
            break;
        }
        let method = u16_le(b, off + 8).ok_or_else(|| PluginHostError::InvalidBinary("truncated ZIP local header".into()))?;
        let comp_sz = u32_le(b, off + 18).ok_or_else(|| PluginHostError::InvalidBinary("truncated ZIP local header".into()))? as usize;
        let uncomp_sz = u32_le(b, off + 22).ok_or_else(|| PluginHostError::InvalidBinary("truncated ZIP local header".into()))? as usize;
        let name_len = u16_le(b, off + 26).ok_or_else(|| PluginHostError::InvalidBinary("truncated ZIP local header".into()))? as usize;
        let extra_len = u16_le(b, off + 28).ok_or_else(|| PluginHostError::InvalidBinary("truncated ZIP local header".into()))? as usize;
        let name_start = off.checked_add(30).ok_or_else(|| PluginHostError::InvalidBinary("ZIP local overflow".into()))?;
        let name_end = name_start.checked_add(name_len).ok_or_else(|| PluginHostError::InvalidBinary("ZIP local overflow".into()))?;
        let data_start = name_end.checked_add(extra_len).ok_or_else(|| PluginHostError::InvalidBinary("ZIP local overflow".into()))?;
        let data_end = data_start.checked_add(comp_sz).ok_or_else(|| PluginHostError::InvalidBinary("ZIP local overflow".into()))?;
        let name_bytes = b.get(name_start..name_end).ok_or_else(|| PluginHostError::InvalidBinary("truncated ZIP local name".into()))?;
        let name = sanitize_zip_path(&String::from_utf8_lossy(name_bytes));
        if !name.is_empty() && !name.ends_with('/') {
            let data = extract_zip_payload(b, off, method, comp_sz, uncomp_sz, &mut total_uncomp, max_total)?;
            out.push(ArchiveEntry { name, data });
        }
        off = data_end;
    }
    Ok(out)
}

fn sanitize_zip_path(raw: &str) -> String {
    let norm = raw.replace('\\', "/");
    let mut parts = Vec::new();
    for seg in norm.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            let _ = parts.pop();
            continue;
        }
        parts.push(seg);
    }
    let mut res = parts.join("/");
    if norm.ends_with('/') && !res.is_empty() {
        res.push('/');
    }
    res
}

fn extract_zip_payload(
    b: &[u8],
    local_off: usize,
    method: u16,
    comp_sz: usize,
    uncomp_sz: usize,
    total_uncomp: &mut usize,
    max_total: usize,
) -> Result<Vec<u8>> {
    if u32_le(b, local_off) != Some(0x0403_4b50) {
        return Err(PluginHostError::InvalidBinary("missing ZIP local file signature".into()));
    }
    let name_len = u16_le(b, local_off + 26).ok_or_else(|| PluginHostError::InvalidBinary("truncated ZIP local header".into()))? as usize;
    let extra_len = u16_le(b, local_off + 28).ok_or_else(|| PluginHostError::InvalidBinary("truncated ZIP local header".into()))? as usize;
    let start = local_off
        .checked_add(30)
        .and_then(|x| x.checked_add(name_len))
        .and_then(|x| x.checked_add(extra_len))
        .ok_or_else(|| PluginHostError::InvalidBinary("ZIP payload offset overflow".into()))?;
    let end = start.checked_add(comp_sz).ok_or_else(|| PluginHostError::InvalidBinary("ZIP payload size overflow".into()))?;
    let slice = b.get(start..end).ok_or_else(|| PluginHostError::InvalidBinary("truncated ZIP entry payload".into()))?;

    let next_total = total_uncomp.checked_add(uncomp_sz).ok_or_else(|| PluginHostError::Limit("ZIP uncompressed size overflow".into()))?;
    if next_total > max_total {
        return Err(PluginHostError::Limit(format!("ZIP uncompressed payload exceeds {max_total}-byte limit")));
    }

    let out = match method {
        0 => slice.to_vec(),
        8 => inflate_rfc1951(slice, max_total.saturating_sub(*total_uncomp))?,
        other => return Err(PluginHostError::InvalidBinary(format!("unsupported ZIP compression method {other}"))),
    };
    *total_uncomp = total_uncomp.saturating_add(out.len());
    if *total_uncomp > max_total {
        return Err(PluginHostError::Limit(format!("ZIP uncompressed payload exceeds {max_total}-byte limit")));
    }
    Ok(out)
}

struct BitReader<'a> {
    buf: &'a [u8],
    pos: usize,
    bit_buf: u64,
    bit_cnt: u32,
}

impl<'a> BitReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0, bit_buf: 0, bit_cnt: 0 }
    }

    fn refill(&mut self) {
        while self.bit_cnt <= 56 && self.pos < self.buf.len() {
            self.bit_buf |= u64::from(self.buf[self.pos]) << self.bit_cnt;
            self.pos += 1;
            self.bit_cnt += 8;
        }
    }

    fn read_bits(&mut self, n: u32) -> Result<u32> {
        if n == 0 {
            return Ok(0);
        }
        self.refill();
        if self.bit_cnt < n {
            return Err(PluginHostError::InvalidBinary("truncated DEFLATE bitstream".into()));
        }
        let val = (self.bit_buf & ((1u64 << n) - 1)) as u32;
        self.bit_buf >>= n;
        self.bit_cnt -= n;
        Ok(val)
    }

    fn align_byte(&mut self) {
        let drop_bits = self.bit_cnt & 7;
        self.bit_buf >>= drop_bits;
        self.bit_cnt -= drop_bits;
    }

    fn read_aligned_bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        self.align_byte();
        let rewind = (self.bit_cnt / 8) as usize;
        self.pos = self.pos.saturating_sub(rewind);
        self.bit_buf = 0;
        self.bit_cnt = 0;
        let end = self.pos.checked_add(len).ok_or_else(|| PluginHostError::InvalidBinary("DEFLATE stored block overflow".into()))?;
        let s = self.buf.get(self.pos..end).ok_or_else(|| PluginHostError::InvalidBinary("truncated DEFLATE stored block".into()))?;
        self.pos = end;
        Ok(s)
    }
}

struct HuffTable {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl HuffTable {
    fn from_lengths(lengths: &[u8]) -> Result<Self> {
        let mut counts = [0u16; 16];
        for &l in lengths {
            if usize::from(l) > 15 {
                return Err(PluginHostError::InvalidBinary("invalid Huffman code length".into()));
            }
            if l > 0 {
                counts[usize::from(l)] += 1;
            }
        }
        let mut offsets = [0usize; 16];
        let mut total = 0usize;
        for bits in 1..=15 {
            offsets[bits] = total;
            total += usize::from(counts[bits]);
        }
        let mut symbols = vec![0u16; total];
        for (sym, &l) in lengths.iter().enumerate() {
            if l > 0 {
                let idx = offsets[usize::from(l)];
                offsets[usize::from(l)] += 1;
                symbols[idx] = sym as u16;
            }
        }
        Ok(Self { counts, symbols })
    }

    fn decode(&self, br: &mut BitReader<'_>) -> Result<u16> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0usize;
        for len in 1..=15 {
            code |= br.read_bits(1)? as i32;
            let count = i32::from(self.counts[len]);
            if code - count < first {
                let sym_idx = index + (code - first) as usize;
                return self.symbols.get(sym_idx).copied().ok_or_else(|| PluginHostError::InvalidBinary("Huffman symbol out of bounds".into()));
            }
            index += count as usize;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err(PluginHostError::InvalidBinary("invalid Huffman code in DEFLATE stream".into()))
    }
}

fn fixed_huff_tables() -> Result<(HuffTable, HuffTable)> {
    let mut lit = vec![8u8; 288];
    lit[144..256].fill(9);
    lit[256..280].fill(7);
    let dist = vec![5u8; 32];
    Ok((HuffTable::from_lengths(&lit)?, HuffTable::from_lengths(&dist)?))
}

fn dynamic_huff_tables(br: &mut BitReader<'_>) -> Result<(HuffTable, HuffTable)> {
    let hlit = br.read_bits(5)? as usize + 257;
    let hdist = br.read_bits(5)? as usize + 1;
    let hclen = br.read_bits(4)? as usize + 4;
    const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
    let mut cl_lens = [0u8; 19];
    for i in 0..hclen {
        cl_lens[ORDER[i]] = br.read_bits(3)? as u8;
    }
    let cl_tab = HuffTable::from_lengths(&cl_lens)?;
    let total = hlit + hdist;
    let mut lens = Vec::with_capacity(total);
    while lens.len() < total {
        let sym = cl_tab.decode(br)?;
        match sym {
            0..=15 => lens.push(sym as u8),
            16 => {
                let prev = *lens.last().ok_or_else(|| PluginHostError::InvalidBinary("DEFLATE repeat with no previous length".into()))?;
                let rep = br.read_bits(2)? as usize + 3;
                for _ in 0..rep {
                    if lens.len() < total {
                        lens.push(prev);
                    }
                }
            }
            17 => {
                let rep = br.read_bits(3)? as usize + 3;
                lens.resize((lens.len() + rep).min(total), 0);
            }
            18 => {
                let rep = br.read_bits(7)? as usize + 11;
                lens.resize((lens.len() + rep).min(total), 0);
            }
            _ => return Err(PluginHostError::InvalidBinary("invalid DEFLATE code-length symbol".into())),
        }
    }
    Ok((HuffTable::from_lengths(&lens[..hlit])?, HuffTable::from_lengths(&lens[hlit..])?))
}

fn inflate_rfc1951(input: &[u8], max_out: usize) -> Result<Vec<u8>> {
    const LEN_BASE: [usize; 29] = [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
    const LEN_EXTRA: [u32; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
    const DIST_BASE: [usize; 30] =
        [1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577];
    const DIST_EXTRA: [u32; 30] = [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];

    let mut br = BitReader::new(input);
    let mut out = Vec::new();
    loop {
        let bfinal = br.read_bits(1)?;
        let btype = br.read_bits(2)?;
        match btype {
            0 => {
                let hdr = br.read_aligned_bytes(4)?;
                let len = u16::from_le_bytes([hdr[0], hdr[1]]) as usize;
                let nlen = u16::from_le_bytes([hdr[2], hdr[3]]);
                if (len as u16) != !nlen {
                    return Err(PluginHostError::InvalidBinary("corrupt DEFLATE stored block length".into()));
                }
                if out.len().saturating_add(len) > max_out {
                    return Err(PluginHostError::Limit("DEFLATE output exceeds size limit".into()));
                }
                let data = br.read_aligned_bytes(len)?;
                out.extend_from_slice(data);
            }
            1 | 2 => {
                let (lit_tab, dist_tab) = if btype == 1 { fixed_huff_tables()? } else { dynamic_huff_tables(&mut br)? };
                loop {
                    let sym = lit_tab.decode(&mut br)? as usize;
                    if sym < 256 {
                        if out.len() >= max_out {
                            return Err(PluginHostError::Limit("DEFLATE output exceeds size limit".into()));
                        }
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else {
                        let l_idx = sym - 257;
                        if l_idx >= 29 {
                            return Err(PluginHostError::InvalidBinary("invalid DEFLATE length symbol".into()));
                        }
                        let length = LEN_BASE[l_idx] + br.read_bits(LEN_EXTRA[l_idx])? as usize;
                        let d_sym = dist_tab.decode(&mut br)? as usize;
                        if d_sym >= 30 {
                            return Err(PluginHostError::InvalidBinary("invalid DEFLATE distance symbol".into()));
                        }
                        let dist = DIST_BASE[d_sym] + br.read_bits(DIST_EXTRA[d_sym])? as usize;
                        if dist == 0 || dist > out.len() {
                            return Err(PluginHostError::InvalidBinary("DEFLATE back-reference out of range".into()));
                        }
                        if out.len().saturating_add(length) > max_out {
                            return Err(PluginHostError::Limit("DEFLATE output exceeds size limit".into()));
                        }
                        for _ in 0..length {
                            let b = out[out.len() - dist];
                            out.push(b);
                        }
                    }
                }
            }
            _ => return Err(PluginHostError::InvalidBinary("reserved DEFLATE block type 3".into())),
        }
        if bfinal != 0 {
            break;
        }
    }
    Ok(out)
}
