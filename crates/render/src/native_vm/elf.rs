//! Portable Linux & Android 64-bit ELF (`ELF64` `x86_64` SysV AMD64 & `AArch64` AAPCS64) shared
//! object (`.so`, `.8bf`, `.prm`, `.aex`, `.aip`) loader, `.dynsym` export/import resolver, and
//! `RELA` (`GOT` / `PLT` / `RELATIVE`) relocation binder.

use std::collections::BTreeMap;

use super::mem::{DEFAULT_IMAGE_BASE, PagedMemory};
use super::{BinaryFormat, GuestArch, GuestOs, ImportSymbol, LoadedImageInfo, PluginHostError, Result};

const ELF_MAGIC: &[u8; 4] = b"\x7FELF";
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;

const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;

const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;

const PT_LOAD: u32 = 1;

const SHT_SYMTAB: u32 = 2;
const SHT_RELA: u32 = 4;
const SHT_NOTE: u32 = 7;
const SHT_DYNSYM: u32 = 11;

const STT_SECTION: u8 = 3;
const STT_FILE: u8 = 4;

const R_X86_64_64: u32 = 1;
const R_X86_64_GLOB_DAT: u32 = 6;
const R_X86_64_JUMP_SLOT: u32 = 7;
const R_X86_64_RELATIVE: u32 = 8;

const R_AARCH64_ABS64: u32 = 257;
const R_AARCH64_GLOB_DAT: u32 = 1025;
const R_AARCH64_JUMP_SLOT: u32 = 1026;
const R_AARCH64_RELATIVE: u32 = 1027;

fn u16_le(b: &[u8], off: usize) -> Result<u16> {
    let s = b.get(off..off + 2).ok_or_else(|| PluginHostError::InvalidBinary("truncated ELF64 u16".into()))?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn u32_le(b: &[u8], off: usize) -> Result<u32> {
    let s = b.get(off..off + 4).ok_or_else(|| PluginHostError::InvalidBinary("truncated ELF64 u32".into()))?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn u64_le(b: &[u8], off: usize) -> Result<u64> {
    let s = b.get(off..off + 8).ok_or_else(|| PluginHostError::InvalidBinary("truncated ELF64 u64".into()))?;
    Ok(u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
}

fn i64_le(b: &[u8], off: usize) -> Result<i64> {
    Ok(u64_le(b, off)? as i64)
}

fn cstr_at(strtab: &[u8], off: usize) -> String {
    let Some(tail) = strtab.get(off..) else { return String::new() };
    let end = tail.iter().position(|&c| c == 0).unwrap_or(tail.len()).min(2048);
    String::from_utf8_lossy(&tail[..end]).into_owned()
}

/// Returns `true` when `bytes` begins with a valid 64-bit little-endian ELF header (`\x7FELF`)
/// containing at least one program header (`e_phnum > 0`).
pub fn is_elf64(bytes: &[u8]) -> bool {
    bytes.len() >= 120 && &bytes[0..4] == ELF_MAGIC && bytes[4] == ELFCLASS64 && bytes[5] == ELFDATA2LSB && u16::from_le_bytes([bytes[56], bytes[57]]) > 0
}

#[derive(Clone, Debug)]
struct ElfSection {
    name: String,
    sh_type: u32,
    sh_addr: u64,
    sh_offset: usize,
    sh_size: usize,
    sh_link: usize,
    sh_entsize: usize,
}

#[derive(Clone, Debug)]
struct ElfSym {
    name: String,
    st_info: u8,
    st_shndx: u16,
    st_value: u64,
}

/// Loads a 64-bit Linux or Android ELF shared library (`.so`, `.8bf`, `.prm`, `.aex`, `.aip`).
pub fn load_elf64<'a>(bytes: &'a [u8], mem: &mut PagedMemory) -> Result<(LoadedImageInfo, Vec<&'a [u8]>)> {
    load_elf64_at(bytes, mem, None)
}

/// Loads a 64-bit Linux or Android ELF shared library, optionally relocating it to `base_override`.
pub fn load_elf64_at<'a>(bytes: &'a [u8], mem: &mut PagedMemory, base_override: Option<u64>) -> Result<(LoadedImageInfo, Vec<&'a [u8]>)> {
    if !is_elf64(bytes) {
        return Err(PluginHostError::InvalidBinary("not a 64-bit little-endian ELF binary".into()));
    }
    let e_type = u16_le(bytes, 16)?;
    if e_type != ET_DYN && e_type != ET_EXEC {
        return Err(PluginHostError::InvalidBinary(format!("unsupported ELF e_type {e_type} (expected ET_DYN or ET_EXEC)")));
    }
    let arch = match u16_le(bytes, 18)? {
        EM_X86_64 => GuestArch::X86_64,
        EM_AARCH64 => GuestArch::AArch64,
        other => return Err(PluginHostError::UnsupportedArch(format!("unsupported ELF e_machine {other}"))),
    };

    let (load_bias, image_base) = map_load_segments(bytes, mem, base_override)?;
    let sections = parse_sections(bytes)?;
    let mut os = GuestOs::Linux;
    let mut rsrc_blobs: Vec<&'a [u8]> = Vec::new();
    collect_notes_and_resources(bytes, &sections, &mut os, &mut rsrc_blobs);

    let mut exports = BTreeMap::new();
    let mut imports = Vec::new();
    process_symbols_and_relocs(bytes, &sections, load_bias, mem, &mut os, &mut exports, &mut imports)?;

    Ok((LoadedImageInfo { format: BinaryFormat::Elf64, arch, os, image_base, dll_entry: None, exports, imports }, rsrc_blobs))
}

fn map_load_segments(bytes: &[u8], mem: &mut PagedMemory, base_override: Option<u64>) -> Result<(u64, u64)> {
    let phoff = u64_le(bytes, 32)? as usize;
    let phentsize = u16_le(bytes, 54)? as usize;
    let phnum = (u16_le(bytes, 56)? as usize).min(128);
    if phnum == 0 || phentsize < 56 {
        return Err(PluginHostError::InvalidBinary("ELF64 image has no PT_LOAD program headers".into()));
    }

    let mut loads = Vec::new();
    let mut min_vaddr = u64::MAX;
    for i in 0..phnum {
        let off = phoff.saturating_add(i.saturating_mul(phentsize));
        if off.saturating_add(56) > bytes.len() {
            break;
        }
        if u32_le(bytes, off)? != PT_LOAD {
            continue;
        }
        let p_offset = u64_le(bytes, off + 8)? as usize;
        let p_vaddr = u64_le(bytes, off + 16)?;
        let p_filesz = u64_le(bytes, off + 32)? as usize;
        let p_memsz = u64_le(bytes, off + 40)?;
        if p_memsz > 0 {
            min_vaddr = min_vaddr.min(p_vaddr);
            loads.push((p_vaddr, p_memsz, p_offset, p_filesz));
        }
    }
    if loads.is_empty() {
        return Err(PluginHostError::InvalidBinary("ELF64 image contains zero PT_LOAD segments".into()));
    }

    let target_base = base_override.unwrap_or(DEFAULT_IMAGE_BASE);
    let load_bias = target_base.wrapping_sub(min_vaddr);
    let image_base = min_vaddr.wrapping_add(load_bias);
    for (vaddr, memsz, foff, fsz) in loads {
        let dst = vaddr.wrapping_add(load_bias);
        let zero_len = (memsz as usize).min(64 << 20);
        mem.zero_fill(dst, zero_len)?;
        let copy_len = fsz.min(zero_len);
        if copy_len > 0
            && let Some(slice) = bytes.get(foff..foff.saturating_add(copy_len))
        {
            mem.write_bytes(dst, slice)?;
        }
    }
    Ok((load_bias, image_base))
}

fn parse_sections(bytes: &[u8]) -> Result<Vec<ElfSection>> {
    let shoff = u64_le(bytes, 40)? as usize;
    let shentsize = u16_le(bytes, 58)? as usize;
    let shnum = (u16_le(bytes, 60)? as usize).min(512);
    let shstrndx = u16_le(bytes, 62)? as usize;
    if shoff == 0 || shnum == 0 || shentsize < 64 {
        return Ok(Vec::new());
    }
    let shstrtab: &[u8] = if shstrndx < shnum {
        let str_hdr = shoff.saturating_add(shstrndx.saturating_mul(shentsize));
        if str_hdr.saturating_add(64) <= bytes.len() {
            let off = u64_le(bytes, str_hdr + 24)? as usize;
            let sz = u64_le(bytes, str_hdr + 32)? as usize;
            bytes.get(off..off.saturating_add(sz)).unwrap_or(&[])
        } else {
            &[]
        }
    } else {
        &[]
    };

    let mut out = Vec::with_capacity(shnum);
    for i in 0..shnum {
        let off = shoff.saturating_add(i.saturating_mul(shentsize));
        if off.saturating_add(64) > bytes.len() {
            break;
        }
        let name_off = u32_le(bytes, off)? as usize;
        out.push(ElfSection {
            name: cstr_at(shstrtab, name_off),
            sh_type: u32_le(bytes, off + 4)?,
            sh_addr: u64_le(bytes, off + 16)?,
            sh_offset: u64_le(bytes, off + 24)? as usize,
            sh_size: u64_le(bytes, off + 32)? as usize,
            sh_link: u32_le(bytes, off + 40)? as usize,
            sh_entsize: u64_le(bytes, off + 56)? as usize,
        });
    }
    Ok(out)
}

fn collect_notes_and_resources<'a>(bytes: &'a [u8], sections: &[ElfSection], os: &mut GuestOs, rsrc_blobs: &mut Vec<&'a [u8]>) {
    for sec in sections {
        let Some(blob) = bytes.get(sec.sh_offset..sec.sh_offset.saturating_add(sec.sh_size)) else {
            continue;
        };
        let lower = sec.name.to_ascii_lowercase();
        if sec.name == ".note.android.ident" || (sec.sh_type == SHT_NOTE && blob.windows(7).any(|w| w == b"Android")) {
            *os = GuestOs::Android;
        }
        if lower.contains("pipl") || lower == ".rsrc" || lower.contains("adobe") {
            rsrc_blobs.push(blob);
        }
    }
}

fn parse_symtab(bytes: &[u8], sections: &[ElfSection], sec: &ElfSection) -> Vec<ElfSym> {
    let entsize = if sec.sh_entsize >= 24 { sec.sh_entsize } else { 24 };
    let Some(sym_bytes) = bytes.get(sec.sh_offset..sec.sh_offset.saturating_add(sec.sh_size)) else {
        return Vec::new();
    };
    let strtab = sections.get(sec.sh_link).and_then(|s| bytes.get(s.sh_offset..s.sh_offset.saturating_add(s.sh_size))).unwrap_or(&[]);
    let count = (sym_bytes.len() / entsize).min(65536);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let off = i * entsize;
        let Ok(st_name) = u32_le(sym_bytes, off) else { break };
        let st_info = sym_bytes[off + 4];
        let Ok(st_shndx) = u16_le(sym_bytes, off + 6) else { break };
        let Ok(st_value) = u64_le(sym_bytes, off + 8) else { break };
        let raw_name = cstr_at(strtab, st_name as usize);
        let clean_name = raw_name.split('@').next().unwrap_or(&raw_name).to_string();
        out.push(ElfSym { name: clean_name, st_info, st_shndx, st_value });
    }
    out
}

fn process_symbols_and_relocs(
    bytes: &[u8],
    sections: &[ElfSection],
    load_bias: u64,
    mem: &mut PagedMemory,
    os: &mut GuestOs,
    exports: &mut BTreeMap<String, u64>,
    imports: &mut Vec<ImportSymbol>,
) -> Result<()> {
    let mut sym_tables: BTreeMap<usize, Vec<ElfSym>> = BTreeMap::new();
    for (idx, sec) in sections.iter().enumerate() {
        if sec.sh_type != SHT_DYNSYM && sec.sh_type != SHT_SYMTAB {
            continue;
        }
        let syms = parse_symtab(bytes, sections, sec);
        for sym in &syms {
            if sym.name == "__android_log_print" || sym.name == "__android_log_write" {
                *os = GuestOs::Android;
            }
            let st_type = sym.st_info & 0xF;
            if sym.st_shndx != 0 && !sym.name.is_empty() && st_type != STT_SECTION && st_type != STT_FILE && sym.st_value != 0 {
                exports.entry(sym.name.clone()).or_insert_with(|| load_bias.wrapping_add(sym.st_value));
            }
        }
        sym_tables.insert(idx, syms);
    }

    for sec in sections {
        if sec.sh_type != SHT_RELA {
            continue;
        }
        let _ = sec.sh_addr;
        apply_rela_section(bytes, sec, sym_tables.get(&sec.sh_link), load_bias, mem, *os, imports)?;
    }
    Ok(())
}

fn apply_rela_section(
    bytes: &[u8],
    sec: &ElfSection,
    syms: Option<&Vec<ElfSym>>,
    load_bias: u64,
    mem: &mut PagedMemory,
    os: GuestOs,
    imports: &mut Vec<ImportSymbol>,
) -> Result<()> {
    let entsize = if sec.sh_entsize >= 24 { sec.sh_entsize } else { 24 };
    let Some(rel_bytes) = bytes.get(sec.sh_offset..sec.sh_offset.saturating_add(sec.sh_size)) else {
        return Ok(());
    };
    let lib_name = if os == GuestOs::Android { "libc.so" } else { "libc.so.6" };
    let count = (rel_bytes.len() / entsize).min(131_072);
    for i in 0..count {
        let off = i * entsize;
        let r_offset = u64_le(rel_bytes, off)?;
        let r_info = u64_le(rel_bytes, off + 8)?;
        let r_addend = i64_le(rel_bytes, off + 16)?;
        let r_sym = (r_info >> 32) as usize;
        let r_type = (r_info & 0xFFFF_FFFF) as u32;
        let target = load_bias.wrapping_add(r_offset);

        match r_type {
            R_X86_64_RELATIVE | R_AARCH64_RELATIVE => {
                mem.write_u64(target, load_bias.wrapping_add_signed(r_addend))?;
            }
            R_X86_64_64 | R_AARCH64_ABS64 | R_X86_64_GLOB_DAT | R_X86_64_JUMP_SLOT | R_AARCH64_GLOB_DAT | R_AARCH64_JUMP_SLOT => {
                let Some(sym) = syms.and_then(|t| t.get(r_sym)) else { continue };
                if sym.st_shndx != 0 && sym.st_value != 0 {
                    let resolved = load_bias.wrapping_add(sym.st_value).wrapping_add_signed(r_addend);
                    mem.write_u64(target, resolved)?;
                } else if !sym.name.is_empty() {
                    imports.push(ImportSymbol { library: lib_name.to_string(), name: sym.name.clone(), slot_addr: target });
                }
            }
            _ => {}
        }
    }
    Ok(())
}
