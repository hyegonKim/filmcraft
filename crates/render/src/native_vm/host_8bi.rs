//! Adobe Photoshop `.8bi` C++ Image Format Plug-in Host SDK runtime (`FormatRecord`).
//!
//! Executes compiled C++ `.8bi` image format reader/writer DLLs and Mach-O/ELF bundles across
//! `formatSelectorReadPrepare (0)` → `ReadStart (1)` → `ReadContinue (2)` → `ReadFinish (3)` and
//! `formatSelectorWritePrepare (5)` → `WriteStart (6)` → `WriteContinue (7)` → `WriteFinish (8)`.

use super::crt::{GuestVm, HostCallbackHandler, ThunkCallCtx, ThunkOutcome};
use super::host_8bf::{ImageBuffer8bf, PixelDepth8bf};
use super::linker::{CompanionLibrary, discover_companions_from_path, link_and_init_all};
use super::mem::PagedMemory;
use super::{Limits, PluginDescriptor, PluginFormat, PluginHostError, Result, load_any_image, pipl, resolve_plugin_entrypoint};

const FMT_READ_PREPARE: u64 = 0;
const FMT_READ_START: u64 = 1;
const FMT_READ_CONTINUE: u64 = 2;
const FMT_READ_FINISH: u64 = 3;

const FMT_WRITE_PREPARE: u64 = 5;
const FMT_WRITE_START: u64 = 6;
const FMT_WRITE_CONTINUE: u64 = 7;
const FMT_WRITE_FINISH: u64 = 8;

const CB_ABORT: u32 = 301;
const CB_PROGRESS: u32 = 302;
const CB_ADVANCE: u32 = 303;

// Clean-room `FormatRecord` layout used by 64-bit `.8bi` format plugins:
// +0x08 abortProc
// +0x10 progressProc
// +0x18 maxData (i32)
// +0x20 dataFork (i64)
// +0x28 imageMode (i16: 3 = RGB)
// +0x2C imageSize.v (i32 = height), +0x30 imageSize.h (i32 = width)
// +0x34 depth (i16: 8/16/32)
// +0x36 planes (i16: 3 or 4)
// +0x38 theRect { top: i32, left: i32, bottom: i32, right: i32 } (16 bytes)
// +0x48 loPlane (i16), +0x4A hiPlane (i16)
// +0x4C colBytes (i16), +0x50 rowBytes (i32), +0x54 planeBytes (i32)
// +0x58 data (u64 pointer to pixel buffer)
// +0x60 advanceState (u64 callback)
// +0x70 fileDataPtr (u64 pointer to staged input/output file bytes)
// +0x78 fileDataLen (u64 byte length / written byte count)
// +0x80 fileDataCap (u64 capacity for write mode)
const FORMAT_REC_SIZE: usize = 0x100;

struct Format8biState {
    advance_calls: u32,
}

impl HostCallbackHandler for Format8biState {
    fn invoke_host_thunk(&mut self, thunk_id: u32, _ctx: &mut ThunkCallCtx<'_>, _vm: &mut GuestVm) -> Result<ThunkOutcome> {
        match thunk_id {
            CB_ABORT | CB_PROGRESS => Ok(ThunkOutcome::Int(0)),
            CB_ADVANCE => {
                self.advance_calls = self.advance_calls.saturating_add(1);
                if self.advance_calls > 16384 {
                    return Err(PluginHostError::Limit("excessive FormatRecord::advanceState calls".into()));
                }
                Ok(ThunkOutcome::Int(0))
            }
            other => Err(PluginHostError::Abi(format!("unknown .8bi callback {other}"))),
        }
    }
}

/// Cross-platform Photoshop `.8bi` C++ image format reader/writer DLL host.
#[derive(Clone)]
pub struct Format8biHost {
    binary: Vec<u8>,
    companions: Vec<CompanionLibrary>,
    descriptor: PluginDescriptor,
    limits: Limits,
}

impl Format8biHost {
    pub fn from_bytes(bytes: Vec<u8>, file_hint: Option<&str>, limits: Limits) -> Result<Self> {
        Self::from_bytes_with_companions(bytes, Vec::new(), file_hint, limits)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn from_path(path: &std::path::Path, limits: Limits) -> Result<Self> {
        let hint = path.to_string_lossy().into_owned();
        Self::from_bytes_with_companions(Vec::new(), Vec::new(), Some(&hint), limits)
    }

    pub fn from_bytes_with_companions(bytes: Vec<u8>, companions: Vec<CompanionLibrary>, file_hint: Option<&str>, limits: Limits) -> Result<Self> {
        let pkg = super::bundle::prepare_plugin_input(bytes, companions, file_hint, limits.max_binary_bytes)?;
        let bytes = pkg.primary_bytes;
        let mut companions = pkg.companions;
        let mut mem = PagedMemory::new(limits.max_memory_bytes);
        let (info, mut rsrc_blobs) = load_any_image(&bytes, &mut mem)?;
        for extra in &pkg.extra_rsrc_blobs {
            rsrc_blobs.push(extra.as_slice());
        }
        if companions.is_empty()
            && let Some(hint) = file_hint
        {
            companions = discover_companions_from_path(std::path::Path::new(hint), &info.imports, limits.max_binary_bytes);
        }
        let pipl = pipl::parse_pipl_from_blobs(&rsrc_blobs, &bytes);
        let (ep_name, ep_addr) = resolve_plugin_entrypoint(&info, &pipl, PluginFormat::Photoshop8bi)?;
        let descriptor = PluginDescriptor {
            plugin_format: PluginFormat::Photoshop8bi,
            binary_format: info.format,
            arch: info.arch,
            guest_os: info.os,
            entrypoint_symbol: ep_name,
            entrypoint_addr: ep_addr,
            pipl,
            exported_symbols: info.exports.keys().cloned().collect(),
        };
        Ok(Self { binary: bytes, companions, descriptor, limits })
    }

    pub fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    pub fn companions(&self) -> &[CompanionLibrary] {
        &self.companions
    }

    /// Decodes an image byte stream via the `.8bi` C++ format plugin's Read selectors.
    pub fn read_image(&self, file_bytes: &[u8]) -> Result<ImageBuffer8bf> {
        if file_bytes.len() > self.limits.max_binary_bytes {
            return Err(PluginHostError::Limit("input image file exceeds limit".into()));
        }
        let mut mem = PagedMemory::new(self.limits.max_memory_bytes);
        let (info, _) = load_any_image(&self.binary, &mut mem)?;
        let (_, ep_addr) = resolve_plugin_entrypoint(&info, &self.descriptor.pipl, PluginFormat::Photoshop8bi)?;

        let mut vm = GuestVm::new(info.arch, info.os, mem, self.limits);
        link_and_init_all(&mut vm, &info, &self.companions, true)?;

        let fmt_rec = vm.mem.heap_alloc(FORMAT_REC_SIZE, true)?;
        let data_slot = vm.mem.heap_alloc(8, true)?;
        let result_slot = vm.mem.heap_alloc(4, true)?;
        let file_ptr = vm.mem.heap_alloc(file_bytes.len().max(16), true)?;
        if !file_bytes.is_empty() {
            vm.mem.write_bytes(file_ptr, file_bytes)?;
        }

        let abort_fn = vm.register_host_callback(CB_ABORT);
        let prog_fn = vm.register_host_callback(CB_PROGRESS);
        let adv_fn = vm.register_host_callback(CB_ADVANCE);
        vm.mem.write_u64(fmt_rec + 0x08, abort_fn)?;
        vm.mem.write_u64(fmt_rec + 0x10, prog_fn)?;
        vm.mem.write_i32(fmt_rec + 0x18, 64 << 20)?;
        vm.mem.write_i64(fmt_rec + 0x20, 1)?;
        vm.mem.write_u64(fmt_rec + 0x60, adv_fn)?;
        vm.mem.write_u64(fmt_rec + 0x70, file_ptr)?;
        vm.mem.write_u64(fmt_rec + 0x78, file_bytes.len() as u64)?;

        let mut state = Format8biState { advance_calls: 0 };
        for sel in [FMT_READ_PREPARE, FMT_READ_START] {
            vm.mem.write_i16(result_slot, 0)?;
            vm.reset_fuel(self.limits.instruction_budget);
            let _ = vm.call_guest(ep_addr, &[sel, fmt_rec, data_slot, result_slot], &mut state)?;
            let err = vm.mem.read_i16(result_slot)?;
            if err < 0 {
                return Err(PluginHostError::PluginError(i32::from(err)));
            }
        }

        let height = vm.mem.read_i32(fmt_rec + 0x2C)?.max(0) as u32;
        let width = vm.mem.read_i32(fmt_rec + 0x30)?.max(0) as u32;
        let depth_bits = vm.mem.read_i16(fmt_rec + 0x34)?;
        let planes = vm.mem.read_i16(fmt_rec + 0x36)?.clamp(1, 4) as usize;
        if width == 0 || height == 0 || width > 16384 || height > 16384 {
            return Err(PluginHostError::Abi(format!("invalid .8bi decoded dimensions {width}x{height}")));
        }
        let depth = match depth_bits {
            16 => PixelDepth8bf::U16,
            32 => PixelDepth8bf::F32,
            _ => PixelDepth8bf::U8,
        };
        let bps = depth.bytes_per_sample();
        let row_bytes = (width as usize) * planes * bps;
        let total_bytes = row_bytes.checked_mul(height as usize).ok_or_else(|| PluginHostError::Limit("decoded buffer overflow".into()))?;
        let existing_ptr = vm.mem.read_u64(fmt_rec + 0x58)?;
        let pix_ptr = if existing_ptr > 0x10000 { existing_ptr } else { vm.mem.heap_alloc(total_bytes.max(16), true)? };
        vm.mem.write_u64(fmt_rec + 0x58, pix_ptr)?;
        vm.mem.write_i16(fmt_rec + 0x48, 0)?;
        vm.mem.write_i16(fmt_rec + 0x4A, (planes - 1) as i16)?;
        vm.mem.write_i16(fmt_rec + 0x4C, (planes * bps) as i16)?;
        vm.mem.write_i32(fmt_rec + 0x50, row_bytes as i32)?;
        vm.mem.write_i32(fmt_rec + 0x54, bps as i32)?;
        vm.mem.write_i32(fmt_rec + 0x38, 0)?;
        vm.mem.write_i32(fmt_rec + 0x3C, 0)?;
        vm.mem.write_i32(fmt_rec + 0x40, height as i32)?;
        vm.mem.write_i32(fmt_rec + 0x44, width as i32)?;

        for sel in [FMT_READ_CONTINUE, FMT_READ_FINISH] {
            vm.mem.write_i16(result_slot, 0)?;
            vm.reset_fuel(self.limits.instruction_budget);
            let _ = vm.call_guest(ep_addr, &[sel, fmt_rec, data_slot, result_slot], &mut state)?;
            let err = vm.mem.read_i16(result_slot)?;
            if sel == FMT_READ_CONTINUE && err < 0 {
                return Err(PluginHostError::PluginError(i32::from(err)));
            }
        }

        let final_ptr = vm.mem.read_u64(fmt_rec + 0x58)?;
        let read_ptr = if final_ptr > 0x10000 { final_ptr } else { pix_ptr };
        let raw = vm.mem.read_vec(read_ptr, total_bytes)?;
        let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);
        for px_idx in 0..(width as usize) * (height as usize) {
            let base = px_idx * planes * bps;
            let mut ch = [0.0f32, 0.0, 0.0, 1.0];
            for (c_idx, slot) in ch.iter_mut().enumerate().take(planes) {
                let off = base + c_idx * bps;
                *slot = match depth {
                    PixelDepth8bf::U8 => f32::from(raw[off]) / 255.0,
                    PixelDepth8bf::U16 => f32::from(u16::from_le_bytes([raw[off], raw[off + 1]])) / 32768.0,
                    PixelDepth8bf::F32 => f32::from_bits(u32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]])),
                };
            }
            if planes == 1 {
                ch[1] = ch[0];
                ch[2] = ch[0];
            }
            rgba.extend_from_slice(&ch);
        }
        ImageBuffer8bf::from_rgba_f32(width, height, rgba, depth)
    }

    /// Encodes `image` via the `.8bi` C++ format plugin's Write selectors.
    pub fn write_image(&self, image: &ImageBuffer8bf) -> Result<Vec<u8>> {
        let mut mem = PagedMemory::new(self.limits.max_memory_bytes);
        let (info, _) = load_any_image(&self.binary, &mut mem)?;
        let (_, ep_addr) = resolve_plugin_entrypoint(&info, &self.descriptor.pipl, PluginFormat::Photoshop8bi)?;

        let mut vm = GuestVm::new(info.arch, info.os, mem, self.limits);
        link_and_init_all(&mut vm, &info, &self.companions, true)?;

        let fmt_rec = vm.mem.heap_alloc(FORMAT_REC_SIZE, true)?;
        let data_slot = vm.mem.heap_alloc(8, true)?;
        let result_slot = vm.mem.heap_alloc(4, true)?;

        let bps = image.depth.bytes_per_sample();
        let row_bytes = (image.width as usize) * image.channels * bps;
        let total_pix_bytes = row_bytes * (image.height as usize);
        let pix_ptr = vm.mem.heap_alloc(total_pix_bytes.max(16), true)?;
        let mut raw_in = vec![0u8; total_pix_bytes];
        for (i, &s) in image.samples.iter().enumerate() {
            let off = i * bps;
            match image.depth {
                PixelDepth8bf::U8 => raw_in[off] = (s.clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                PixelDepth8bf::U16 => {
                    let v = (s.clamp(0.0, 1.0) * 32768.0 + 0.5) as u16;
                    raw_in[off..off + 2].copy_from_slice(&v.to_le_bytes());
                }
                PixelDepth8bf::F32 => raw_in[off..off + 4].copy_from_slice(&s.to_bits().to_le_bytes()),
            }
        }
        vm.mem.write_bytes(pix_ptr, &raw_in)?;

        let out_cap = (total_pix_bytes + 4096).min(32 << 20);
        let out_ptr = vm.mem.heap_alloc(out_cap, true)?;

        let abort_fn = vm.register_host_callback(CB_ABORT);
        let prog_fn = vm.register_host_callback(CB_PROGRESS);
        let adv_fn = vm.register_host_callback(CB_ADVANCE);
        vm.mem.write_u64(fmt_rec + 0x08, abort_fn)?;
        vm.mem.write_u64(fmt_rec + 0x10, prog_fn)?;
        vm.mem.write_i32(fmt_rec + 0x18, out_cap as i32)?;
        vm.mem.write_i64(fmt_rec + 0x20, 1)?;
        vm.mem.write_i16(fmt_rec + 0x28, 3)?;
        vm.mem.write_i32(fmt_rec + 0x2C, image.height as i32)?;
        vm.mem.write_i32(fmt_rec + 0x30, image.width as i32)?;
        vm.mem.write_i16(fmt_rec + 0x34, image.depth.bits() as i16)?;
        vm.mem.write_i16(fmt_rec + 0x36, image.channels as i16)?;
        vm.mem.write_i32(fmt_rec + 0x40, image.height as i32)?;
        vm.mem.write_i32(fmt_rec + 0x44, image.width as i32)?;
        vm.mem.write_i16(fmt_rec + 0x4A, image.channels.saturating_sub(1) as i16)?;
        vm.mem.write_i16(fmt_rec + 0x4C, (image.channels * bps) as i16)?;
        vm.mem.write_i32(fmt_rec + 0x50, row_bytes as i32)?;
        vm.mem.write_i32(fmt_rec + 0x54, bps as i32)?;
        vm.mem.write_u64(fmt_rec + 0x58, pix_ptr)?;
        vm.mem.write_u64(fmt_rec + 0x60, adv_fn)?;
        vm.mem.write_u64(fmt_rec + 0x70, out_ptr)?;
        vm.mem.write_u64(fmt_rec + 0x78, 0)?;
        vm.mem.write_u64(fmt_rec + 0x80, out_cap as u64)?;

        let mut state = Format8biState { advance_calls: 0 };
        for sel in [FMT_WRITE_PREPARE, FMT_WRITE_START, FMT_WRITE_CONTINUE, FMT_WRITE_FINISH] {
            vm.mem.write_i16(result_slot, 0)?;
            vm.reset_fuel(self.limits.instruction_budget);
            let _ = vm.call_guest(ep_addr, &[sel, fmt_rec, data_slot, result_slot], &mut state)?;
            let err = vm.mem.read_i16(result_slot)?;
            if sel != FMT_WRITE_FINISH && err < 0 {
                return Err(PluginHostError::PluginError(i32::from(err)));
            }
        }
        let written = (vm.mem.read_u64(fmt_rec + 0x78)? as usize).min(out_cap);
        let final_out = vm.mem.read_u64(fmt_rec + 0x70)?;
        let src_ptr = if final_out > 0x10000 { final_out } else { out_ptr };
        vm.mem.read_vec(src_ptr, written)
    }
}
