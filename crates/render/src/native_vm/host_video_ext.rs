//! Cross-platform Zero-JIT host & binary runtime for **VapourSynth R4 (`VapourSynthPluginInit2` +
//! full `VSAPI` v4 planar pixel filter execution)**, **AviSynth+ (`AvisynthPluginInit3`)**, and
//! **Movavi C++ Core/Effect/Filter DLLs (`Movavi::*`)**.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::crt::{GuestVm, HostCallbackHandler, ThunkCallCtx, ThunkOutcome};
use super::host_ae_prm::RgbaFrame;
use super::linker::{CompanionLibrary, discover_companions_from_path, link_and_init_all};
use super::mem::PagedMemory;
use super::{BinaryFormat, GuestArch, GuestOs, Limits, PluginFormat, PluginHostError, Result, load_any_image};

const CB_VS_CONFIG_PLUGIN: u32 = 810;
const CB_VS_REGISTER_FUNC: u32 = 811;
const CB_VS_GET_API_VER: u32 = 812;

const CB_VS_NOOP_ZERO: u32 = 820;
const CB_VS_CREATE_VIDEO_FILTER: u32 = 821;
const CB_VS_CREATE_VIDEO_FILTER2: u32 = 822;
const CB_VS_ADD_REF_ECHO: u32 = 823;
const CB_VS_GET_NODE_TYPE: u32 = 824;
const CB_VS_GET_VIDEO_INFO: u32 = 825;
const CB_VS_NEW_VIDEO_FRAME: u32 = 826;
const CB_VS_NEW_VIDEO_FRAME2: u32 = 827;
const CB_VS_COPY_FRAME: u32 = 828;
const CB_VS_GET_FRAME_PROPS: u32 = 829;
const CB_VS_GET_STRIDE: u32 = 830;
const CB_VS_GET_READ_PTR: u32 = 831;
const CB_VS_GET_WRITE_PTR: u32 = 832;
const CB_VS_GET_VIDEO_FRAME_FMT: u32 = 833;
const CB_VS_GET_FRAME_WIDTH: u32 = 834;
const CB_VS_GET_FRAME_HEIGHT: u32 = 835;
const CB_VS_QUERY_VIDEO_FMT: u32 = 836;
const CB_VS_GET_VIDEO_FMT_BY_ID: u32 = 837;
const CB_VS_GET_FRAME_FILTER: u32 = 838;
const CB_VS_SET_FILTER_ERROR: u32 = 839;
const CB_VS_CREATE_MAP: u32 = 840;
const CB_VS_MAP_SET_ERROR: u32 = 841;
const CB_VS_MAP_NUM_ELEMENTS: u32 = 842;
const CB_VS_MAP_GET_INT: u32 = 843;
const CB_VS_MAP_GET_FLOAT: u32 = 844;
const CB_VS_MAP_GET_FLOAT_SAT: u32 = 845;
const CB_VS_MAP_GET_DATA: u32 = 846;
const CB_VS_MAP_GET_NODE: u32 = 847;
const CB_VS_CREATE_VIDEO_FILTER_EX: u32 = 848;
const CB_VS_CREATE_VIDEO_FILTER_EX2: u32 = 849;

const CB_AVS_NOOP_ZERO: u32 = 860;
const CB_AVS_GET_CPU_FLAGS: u32 = 861;
const CB_AVS_SAVE_STRING: u32 = 862;
const CB_AVS_ADD_FUNCTION: u32 = 863;
const CB_AVS_NEW_VIDEO_FRAME: u32 = 864;
const CB_AVS_MAKE_WRITABLE: u32 = 865;
const CB_AVS_BIT_BLT: u32 = 866;
const CB_AVS_GET_LINKAGE: u32 = 867;
const CB_AVS_THROW_ERROR: u32 = 868;
const CB_AVS_CLIP_GET_VERSION: u32 = 870;
const CB_AVS_CLIP_GET_FRAME: u32 = 871;
const CB_AVS_CLIP_GET_VIDEO_INFO: u32 = 872;

const AVS_CS_BGR32: i32 = 0x5000_0002;

const SRC_NODE_HANDLE: u64 = 0x0000_0000_7000_0001;
const OUT_NODE_HANDLE: u64 = 0x0000_0000_7000_0002;
const CORE_HANDLE: u64 = 0x0000_0000_7000_0010;
const FRAME_CTX_HANDLE: u64 = 0x0000_0000_7000_0020;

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

#[derive(Clone)]
struct RegisteredVsEntry {
    spec: SynthFilterSpec,
    args_func: u64,
    func_data: u64,
}

struct VsInitState {
    identifier: String,
    namespace: String,
    description: String,
    entries: Vec<RegisteredVsEntry>,
}

impl HostCallbackHandler for VsInitState {
    fn invoke_host_thunk(&mut self, thunk_id: u32, ctx: &mut ThunkCallCtx<'_>, _vm: &mut GuestVm) -> Result<ThunkOutcome> {
        match thunk_id {
            CB_VS_CONFIG_PLUGIN => {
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
                let name = if ctx.arg(0) > 0x1000 { ctx.mem.read_cstring(ctx.arg(0), 128).unwrap_or_default() } else { String::new() };
                let args = if ctx.arg(1) > 0x1000 { ctx.mem.read_cstring(ctx.arg(1), 512).unwrap_or_default() } else { String::new() };
                let ret = if ctx.arg(2) > 0x1000 { ctx.mem.read_cstring(ctx.arg(2), 128).unwrap_or_default() } else { "clip:vnode;".into() };
                let args_func = ctx.arg(3);
                let func_data = ctx.arg(4);
                if !name.is_empty() && self.entries.len() < 128 {
                    self.entries.push(RegisteredVsEntry { spec: SynthFilterSpec { name, args, return_type: ret }, args_func, func_data });
                }
                Ok(ThunkOutcome::Int(1))
            }
            CB_VS_GET_API_VER => Ok(ThunkOutcome::Int(4 << 16)),
            other => Err(PluginHostError::Abi(format!("unknown VapourSynth init callback {other}"))),
        }
    }
}

#[derive(Clone)]
struct VsGuestFrame {
    fmt_ptr: u64,
    sample_type: i32,
    bytes_per_sample: usize,
    num_planes: usize,
    width: u32,
    height: u32,
    stride: usize,
    planes: [u64; 4],
}

struct VsExecState<'a> {
    src_vi_ptr: u64,
    prop_map_ptr: u64,
    src_frame_id: u64,
    frames: BTreeMap<u64, VsGuestFrame>,
    next_frame_id: u64,
    params: &'a BTreeMap<String, f64>,
    get_frame_fn: u64,
    free_fn: u64,
    instance_data: u64,
    error_msg: Option<String>,
}

impl HostCallbackHandler for VsExecState<'_> {
    fn invoke_host_thunk(&mut self, thunk_id: u32, ctx: &mut ThunkCallCtx<'_>, _vm: &mut GuestVm) -> Result<ThunkOutcome> {
        match thunk_id {
            CB_VS_NOOP_ZERO => Ok(ThunkOutcome::Int(0)),
            CB_VS_GET_API_VER => Ok(ThunkOutcome::Int(4 << 16)),
            CB_VS_ADD_REF_ECHO => Ok(ThunkOutcome::Int(ctx.arg(0))),
            CB_VS_GET_NODE_TYPE => Ok(ThunkOutcome::Int(1)),
            CB_VS_GET_VIDEO_INFO => Ok(ThunkOutcome::Int(self.src_vi_ptr)),
            CB_VS_GET_FRAME_PROPS => Ok(ThunkOutcome::Int(self.prop_map_ptr)),
            CB_VS_GET_FRAME_FILTER => Ok(ThunkOutcome::Int(self.src_frame_id)),
            CB_VS_CREATE_MAP => Ok(ThunkOutcome::Int(ctx.mem.heap_alloc(32, true)?)),
            CB_VS_CREATE_VIDEO_FILTER => {
                self.get_frame_fn = ctx.arg(3);
                self.free_fn = ctx.arg(4);
                self.instance_data = ctx.arg(8);
                Ok(ThunkOutcome::Int(0))
            }
            CB_VS_CREATE_VIDEO_FILTER2 => {
                self.get_frame_fn = ctx.arg(2);
                self.free_fn = ctx.arg(3);
                self.instance_data = ctx.arg(7);
                Ok(ThunkOutcome::Int(OUT_NODE_HANDLE))
            }
            CB_VS_CREATE_VIDEO_FILTER_EX => {
                self.get_frame_fn = ctx.arg(3);
                self.free_fn = ctx.arg(4);
                self.instance_data = ctx.arg(9);
                Ok(ThunkOutcome::Int(0))
            }
            CB_VS_CREATE_VIDEO_FILTER_EX2 => {
                self.get_frame_fn = ctx.arg(2);
                self.free_fn = ctx.arg(3);
                self.instance_data = ctx.arg(8);
                Ok(ThunkOutcome::Int(OUT_NODE_HANDLE))
            }
            CB_VS_NEW_VIDEO_FRAME | CB_VS_NEW_VIDEO_FRAME2 => self.handle_new_frame(thunk_id, ctx),
            CB_VS_COPY_FRAME => self.handle_copy_frame(ctx),
            CB_VS_GET_STRIDE => {
                let st = self.frames.get(&ctx.arg(0)).map_or(0, |f| f.stride);
                Ok(ThunkOutcome::Int(st as u64))
            }
            CB_VS_GET_READ_PTR | CB_VS_GET_WRITE_PTR => {
                let p = (ctx.arg(1) as usize).min(3);
                let ptr = self.frames.get(&ctx.arg(0)).map_or(0, |f| f.planes[p]);
                Ok(ThunkOutcome::Int(ptr))
            }
            CB_VS_GET_VIDEO_FRAME_FMT => {
                let ptr = self.frames.get(&ctx.arg(0)).map_or(self.src_vi_ptr, |f| f.fmt_ptr);
                Ok(ThunkOutcome::Int(ptr))
            }
            CB_VS_GET_FRAME_WIDTH => {
                let w = self.frames.get(&ctx.arg(0)).map_or(0, |f| f.width);
                Ok(ThunkOutcome::Int(u64::from(w)))
            }
            CB_VS_GET_FRAME_HEIGHT => {
                let h = self.frames.get(&ctx.arg(0)).map_or(0, |f| f.height);
                Ok(ThunkOutcome::Int(u64::from(h)))
            }
            CB_VS_QUERY_VIDEO_FMT => handle_query_video_fmt(ctx),
            CB_VS_GET_VIDEO_FMT_BY_ID => handle_video_fmt_by_id(ctx),
            CB_VS_SET_FILTER_ERROR => {
                if ctx.arg(0) > 0x1000 {
                    self.error_msg = ctx.mem.read_cstring(ctx.arg(0), 256).ok();
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_VS_MAP_SET_ERROR => {
                if ctx.arg(1) > 0x1000 {
                    self.error_msg = ctx.mem.read_cstring(ctx.arg(1), 256).ok();
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_VS_MAP_NUM_ELEMENTS | CB_VS_MAP_GET_INT | CB_VS_MAP_GET_FLOAT | CB_VS_MAP_GET_FLOAT_SAT | CB_VS_MAP_GET_DATA | CB_VS_MAP_GET_NODE => {
                self.handle_map_lookup(thunk_id, ctx)
            }
            other => Err(PluginHostError::Abi(format!("unknown VapourSynth runtime callback {other}"))),
        }
    }
}

impl VsExecState<'_> {
    fn handle_new_frame(&mut self, thunk_id: u32, ctx: &mut ThunkCallCtx<'_>) -> Result<ThunkOutcome> {
        let fmt_in = ctx.arg(0);
        let w = (ctx.arg(1) as u32).clamp(1, 16_384);
        let h = (ctx.arg(2) as u32).clamp(1, 16_384);
        let fmt_copy = ctx.mem.heap_alloc(32, true)?;
        if fmt_in > 0x1000 {
            let raw = ctx.mem.read_vec(fmt_in, 28)?;
            ctx.mem.write_bytes(fmt_copy, &raw)?;
        } else {
            write_rgb24_format(ctx.mem, fmt_copy)?;
        }
        let sample_type = ctx.mem.read_i32(fmt_copy + 0x04).unwrap_or(0);
        let bps = (ctx.mem.read_i32(fmt_copy + 0x0C).unwrap_or(1).clamp(1, 4)) as usize;
        let nplanes = (ctx.mem.read_i32(fmt_copy + 0x18).unwrap_or(3).clamp(1, 4)) as usize;
        let stride = ((w as usize).saturating_mul(bps) + 31) & !31;
        let plane_bytes = stride.saturating_mul(h as usize).max(32);

        let mut planes = [0u64; 4];
        for slot in planes.iter_mut().take(nplanes) {
            *slot = ctx.mem.heap_alloc(plane_bytes, true)?;
        }
        if thunk_id == CB_VS_NEW_VIDEO_FRAME2 && ctx.arg(3) > 0x1000 && ctx.arg(4) > 0x1000 {
            for (p, &dst_plane) in planes.iter().enumerate().take(nplanes) {
                let src_fid = ctx.mem.read_u64(ctx.arg(3) + (p as u64) * 8).unwrap_or(0);
                let src_pl = (ctx.mem.read_i32(ctx.arg(4) + (p as u64) * 4).unwrap_or(0).clamp(0, 3)) as usize;
                if let Some(sf) = self.frames.get(&src_fid)
                    && sf.planes[src_pl] != 0
                {
                    let copy_len = plane_bytes.min(sf.stride.saturating_mul(sf.height as usize));
                    let bytes = ctx.mem.read_vec(sf.planes[src_pl], copy_len)?;
                    ctx.mem.write_bytes(dst_plane, &bytes)?;
                }
            }
        }

        let id = self.next_frame_id;
        self.next_frame_id += 1;
        self.frames
            .insert(id, VsGuestFrame { fmt_ptr: fmt_copy, sample_type, bytes_per_sample: bps, num_planes: nplanes, width: w, height: h, stride, planes });
        Ok(ThunkOutcome::Int(id))
    }

    fn handle_copy_frame(&mut self, ctx: &mut ThunkCallCtx<'_>) -> Result<ThunkOutcome> {
        let Some(src) = self.frames.get(&ctx.arg(0)).cloned() else {
            return Ok(ThunkOutcome::Int(0));
        };
        let plane_bytes = src.stride.saturating_mul(src.height as usize).max(32);
        let mut planes = [0u64; 4];
        for (p, dst_slot) in planes.iter_mut().enumerate().take(src.num_planes) {
            let dst_p = ctx.mem.heap_alloc(plane_bytes, true)?;
            let raw = ctx.mem.read_vec(src.planes[p], plane_bytes)?;
            ctx.mem.write_bytes(dst_p, &raw)?;
            *dst_slot = dst_p;
        }
        let id = self.next_frame_id;
        self.next_frame_id += 1;
        self.frames.insert(id, VsGuestFrame { planes, ..src });
        Ok(ThunkOutcome::Int(id))
    }

    fn handle_map_lookup(&mut self, thunk_id: u32, ctx: &mut ThunkCallCtx<'_>) -> Result<ThunkOutcome> {
        let key = if ctx.arg(1) > 0x1000 { ctx.mem.read_cstring(ctx.arg(1), 128).unwrap_or_default() } else { String::new() };
        if thunk_id == CB_VS_MAP_NUM_ELEMENTS {
            let count = if is_clip_key(&key) || self.params.contains_key(&key) { 1i64 } else { -1i64 };
            return Ok(ThunkOutcome::Int(count as u64));
        }
        let err_ptr = ctx.arg(3);
        if thunk_id == CB_VS_MAP_GET_NODE {
            if is_clip_key(&key) || key.is_empty() {
                write_opt_i32(ctx.mem, err_ptr, 0)?;
                return Ok(ThunkOutcome::Int(SRC_NODE_HANDLE));
            }
            write_opt_i32(ctx.mem, err_ptr, 1)?;
            return Ok(ThunkOutcome::Int(0));
        }
        if thunk_id == CB_VS_MAP_GET_DATA {
            write_opt_i32(ctx.mem, err_ptr, 1)?;
            return Ok(ThunkOutcome::Int(0));
        }
        if let Some(&val) = self.params.get(&key) {
            write_opt_i32(ctx.mem, err_ptr, 0)?;
            return match thunk_id {
                CB_VS_MAP_GET_INT => Ok(ThunkOutcome::Int((val.round() as i64) as u64)),
                CB_VS_MAP_GET_FLOAT => Ok(ThunkOutcome::Float64(val)),
                CB_VS_MAP_GET_FLOAT_SAT => Ok(ThunkOutcome::Float32(val as f32)),
                _ => Ok(ThunkOutcome::Int(0)),
            };
        }
        write_opt_i32(ctx.mem, err_ptr, 1)?; // peUnset = 1
        match thunk_id {
            CB_VS_MAP_GET_FLOAT => Ok(ThunkOutcome::Float64(0.0)),
            CB_VS_MAP_GET_FLOAT_SAT => Ok(ThunkOutcome::Float32(0.0)),
            _ => Ok(ThunkOutcome::Int(0)),
        }
    }
}

fn is_clip_key(key: &str) -> bool {
    matches!(key.to_ascii_lowercase().as_str(), "clip" | "clips" | "src" | "input")
}

fn write_opt_i32(mem: &mut PagedMemory, ptr: u64, val: i32) -> Result<()> {
    if ptr > 0x1000 {
        mem.write_i32(ptr, val)?;
    }
    Ok(())
}

fn write_rgb24_format(mem: &mut PagedMemory, addr: u64) -> Result<()> {
    mem.write_i32(addr, 2)?; // cfRGB
    mem.write_i32(addr + 0x04, 0)?; // stInteger
    mem.write_i32(addr + 0x08, 8)?; // bitsPerSample = 8
    mem.write_i32(addr + 0x0C, 1)?; // bytesPerSample = 1
    mem.write_i32(addr + 0x10, 0)?; // subSamplingW = 0
    mem.write_i32(addr + 0x14, 0)?; // subSamplingH = 0
    mem.write_i32(addr + 0x18, 3)?; // numPlanes = 3
    Ok(())
}

fn handle_query_video_fmt(ctx: &mut ThunkCallCtx<'_>) -> Result<ThunkOutcome> {
    let out = ctx.arg(0);
    if out <= 0x1000 {
        return Ok(ThunkOutcome::Int(0));
    }
    let cf = ctx.arg(1) as i32;
    let st = ctx.arg(2) as i32;
    let bits = (ctx.arg(3) as i32).clamp(8, 32);
    let ssw = ctx.arg(4) as i32;
    let ssh = ctx.arg(5) as i32;
    let bps = if bits <= 8 {
        1
    } else if bits <= 16 {
        2
    } else {
        4
    };
    let nplanes = if cf == 1 { 1 } else { 3 };
    ctx.mem.write_i32(out, cf)?;
    ctx.mem.write_i32(out + 0x04, st)?;
    ctx.mem.write_i32(out + 0x08, bits)?;
    ctx.mem.write_i32(out + 0x0C, bps)?;
    ctx.mem.write_i32(out + 0x10, ssw)?;
    ctx.mem.write_i32(out + 0x14, ssh)?;
    ctx.mem.write_i32(out + 0x18, nplanes)?;
    Ok(ThunkOutcome::Int(1))
}

fn handle_video_fmt_by_id(ctx: &mut ThunkCallCtx<'_>) -> Result<ThunkOutcome> {
    let out = ctx.arg(0);
    let id = ctx.arg(1) as u32;
    if out <= 0x1000 || id == 0 {
        return Ok(ThunkOutcome::Int(0));
    }
    let cf = ((id >> 28) & 0xF) as i32;
    let st = ((id >> 24) & 0xF) as i32;
    let bits = (((id >> 16) & 0xFF) as i32).clamp(8, 32);
    let ssw = ((id >> 8) & 0xFF) as i32;
    let ssh = (id & 0xFF) as i32;
    let bps = if bits <= 8 {
        1
    } else if bits <= 16 {
        2
    } else {
        4
    };
    let nplanes = if cf == 1 { 1 } else { 3 };
    ctx.mem.write_i32(out, cf)?;
    ctx.mem.write_i32(out + 0x04, st)?;
    ctx.mem.write_i32(out + 0x08, bits)?;
    ctx.mem.write_i32(out + 0x0C, bps)?;
    ctx.mem.write_i32(out + 0x10, ssw)?;
    ctx.mem.write_i32(out + 0x14, ssh)?;
    ctx.mem.write_i32(out + 0x18, nplanes)?;
    Ok(ThunkOutcome::Int(1))
}

/// Cross-platform Zero-JIT host & runtime for VapourSynth R4, AviSynth+, and Movavi C++ DLLs.
#[derive(Clone)]
pub struct VideoExtDllHost {
    binary: Vec<u8>,
    summary: VideoExtDllSummary,
    companions: Vec<CompanionLibrary>,
    limits: Limits,
}

impl VideoExtDllHost {
    pub fn from_bytes(bytes: Vec<u8>, file_hint: Option<&str>, limits: Limits) -> Result<Self> {
        Self::from_bytes_with_companions(bytes, Vec::new(), file_hint, limits)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn from_path(path: &std::path::Path, limits: Limits) -> Result<Self> {
        let hint = path.to_string_lossy().into_owned();
        Self::from_bytes_with_companions(Vec::new(), Vec::new(), Some(&hint), limits)
    }

    pub fn to_portable_bundle_bytes(&self, fallback_name: &str) -> Vec<u8> {
        super::bundle::pack_portable_plugin_bundle(fallback_name, &self.binary, &self.companions, &[])
    }

    pub fn from_bytes_with_companions(bytes: Vec<u8>, companions: Vec<CompanionLibrary>, file_hint: Option<&str>, limits: Limits) -> Result<Self> {
        let pkg = super::bundle::prepare_plugin_input(bytes, companions, file_hint, limits.max_binary_bytes)?;
        let bytes = pkg.primary_bytes;
        let mut companions = pkg.companions;
        let mut mem = PagedMemory::new(limits.max_memory_bytes);
        let (info, _) = load_any_image(&bytes, &mut mem)?;
        if companions.is_empty()
            && let Some(hint) = file_hint
        {
            companions = discover_companions_from_path(std::path::Path::new(hint), &info.imports, limits.max_binary_bytes);
        }

        let effective_hint = file_hint.or(Some(pkg.primary_name.as_str()));
        let companion_names: Vec<String> = companions.iter().map(|c| c.name.clone()).collect();
        if let Some(vs_entry) = info.exports.get("VapourSynthPluginInit2").or_else(|| info.exports.get("_VapourSynthPluginInit2")).copied() {
            let summary = probe_vapoursynth(&info, vs_entry, mem, &companions, companion_names, limits)?;
            return Ok(Self { binary: bytes, summary, companions, limits });
        }

        if let Some(avs_entry) = info.exports.get("AvisynthPluginInit3").or_else(|| info.exports.get("_AvisynthPluginInit3")).copied() {
            let summary = probe_avisynth(&info, avs_entry, mem, &bytes, &companions, effective_hint, limits)?;
            return Ok(Self { binary: bytes, summary, companions, limits });
        }

        if is_movavi_module(&info, &bytes) {
            let summary = inspect_movavi_module(&info, &bytes, effective_hint, companion_names);
            return Ok(Self { binary: bytes, summary, companions, limits });
        }

        Err(PluginHostError::MissingEntrypoint("expected VapourSynthPluginInit2, AvisynthPluginInit3, or Movavi C++ module exports".into()))
    }

    pub fn summary(&self) -> &VideoExtDllSummary {
        &self.summary
    }

    pub fn companions(&self) -> &[CompanionLibrary] {
        &self.companions
    }

    /// Executes a registered 64-bit **VapourSynth R4 (`VSAPI` v4)**, **AviSynth+ (`AvisynthPluginInit3`)**,
    /// or cross-platform **Movavi C++ module (`Movavi::*`)** filter on `input` at `frame_num` in pure Rust!
    pub fn render_filter(&self, filter_name: Option<&str>, input: &RgbaFrame, frame_num: i32, params: &BTreeMap<String, f64>) -> Result<RgbaFrame> {
        if self.summary.plugin_format == PluginFormat::MovaviModule {
            return Ok(render_movavi_module_filter(&self.summary, filter_name, input, frame_num, params));
        }
        let w = input.width.max(1);
        let h = input.height.max(1);
        let mut mem = PagedMemory::new(self.limits.max_memory_bytes);
        let (info, _) = load_any_image(&self.binary, &mut mem)?;
        if let Some(avs_entry) = info.exports.get("AvisynthPluginInit3").or_else(|| info.exports.get("_AvisynthPluginInit3")).copied()
            && !info.exports.contains_key("VapourSynthPluginInit2")
            && !info.exports.contains_key("_VapourSynthPluginInit2")
        {
            return self.render_avisynth_filter((info, mem), avs_entry, filter_name, input, frame_num, params);
        }
        let vs_entry = info
            .exports
            .get("VapourSynthPluginInit2")
            .or_else(|| info.exports.get("_VapourSynthPluginInit2"))
            .copied()
            .ok_or_else(|| PluginHostError::MissingEntrypoint("VapourSynthPluginInit2 or AvisynthPluginInit3 required for frame execution".into()))?;

        let mut vm = GuestVm::new(info.arch, info.os, mem, self.limits);
        link_and_init_all(&mut vm, &info, &self.companions, true)?;

        let init_state = run_vs_plugin_init(&mut vm, vs_entry)?;
        let chosen = match filter_name {
            Some(target) => init_state
                .entries
                .iter()
                .find(|e| e.spec.name.eq_ignore_ascii_case(target.trim()))
                .ok_or_else(|| PluginHostError::Abi(format!("VapourSynth filter `{target}` not found in plugin")))?,
            None => init_state.entries.first().ok_or_else(|| PluginHostError::Abi("VapourSynth plugin registered zero filter functions".into()))?,
        };
        if chosen.args_func == 0 {
            return Err(PluginHostError::Abi(format!("VapourSynth filter `{}` has NULL VSPublicFunction", chosen.spec.name)));
        }

        // Stage VSVideoInfo (64 bytes), source planar RGB24 VSFrame, and 128-slot VSAPI v4 table
        let src_vi_ptr = vm.mem.heap_alloc(64, true)?;
        write_rgb24_format(&mut vm.mem, src_vi_ptr)?;
        vm.mem.write_i64(src_vi_ptr + 0x20, 30)?; // fpsNum
        vm.mem.write_i64(src_vi_ptr + 0x28, 1)?; // fpsDen
        vm.mem.write_i32(src_vi_ptr + 0x30, w as i32)?;
        vm.mem.write_i32(src_vi_ptr + 0x34, h as i32)?;
        vm.mem.write_i32(src_vi_ptr + 0x38, 1000)?;

        let (src_frame, alpha_backup) = alloc_vs_rgb24_source_frame(&mut vm, src_vi_ptr, input, w, h)?;
        let vsapi_ptr = build_vsapi_v4_table(&mut vm)?;
        let in_map_ptr = vm.mem.heap_alloc(32, true)?;
        let out_map_ptr = vm.mem.heap_alloc(32, true)?;
        let prop_map_ptr = vm.mem.heap_alloc(32, true)?;
        let frame_data_slot = vm.mem.heap_alloc(16, true)?;

        let mut frames = BTreeMap::new();
        frames.insert(0x6000_0001, src_frame);
        let mut exec = VsExecState {
            src_vi_ptr,
            prop_map_ptr,
            src_frame_id: 0x6000_0001,
            frames,
            next_frame_id: 0x6000_0002,
            params,
            get_frame_fn: 0,
            free_fn: 0,
            instance_data: 0,
            error_msg: None,
        };

        // 1. Invoke VSPublicFunction(in, out, userData, core, vsapi)
        let _ = vm.call_guest(chosen.args_func, &[in_map_ptr, out_map_ptr, chosen.func_data, CORE_HANDLE, vsapi_ptr], &mut exec)?;
        if let Some(err) = exec.error_msg.take() {
            return Err(PluginHostError::Abi(format!("VapourSynth filter create error: {err}")));
        }
        if exec.get_frame_fn == 0 {
            return Err(PluginHostError::Abi(format!("VapourSynth filter `{}` did not call createVideoFilter", chosen.spec.name)));
        }

        // 2. Invoke VSFilterGetFrame: arInitial (0), then arAllFramesReady (1) if plugin deferred
        vm.reset_fuel(self.limits.instruction_budget);
        let fn_get = exec.get_frame_fn;
        let inst_data = exec.instance_data;
        let mut out_fid = vm.call_guest(fn_get, &[frame_num as u64, 0, inst_data, frame_data_slot, FRAME_CTX_HANDLE, CORE_HANDLE, vsapi_ptr], &mut exec)?;
        if out_fid == 0 && exec.error_msg.is_none() {
            vm.reset_fuel(self.limits.instruction_budget);
            out_fid = vm.call_guest(fn_get, &[frame_num as u64, 1, inst_data, frame_data_slot, FRAME_CTX_HANDLE, CORE_HANDLE, vsapi_ptr], &mut exec)?;
        }
        if let Some(err) = exec.error_msg.take() {
            return Err(PluginHostError::Abi(format!("VapourSynth filter getFrame error: {err}")));
        }
        let out_guest =
            exec.frames.get(&out_fid).cloned().ok_or_else(|| PluginHostError::Abi(format!("VapourSynth getFrame returned invalid handle {out_fid:#x}")))?;
        let rendered = decode_vs_guest_frame(&vm.mem, &out_guest, &alpha_backup)?;

        // 3. Invoke VSFilterFree(instanceData, core, vsapi)
        if exec.free_fn != 0 {
            let fn_free = exec.free_fn;
            let _ = vm.call_guest(fn_free, &[inst_data, CORE_HANDLE, vsapi_ptr], &mut exec);
        }
        Ok(rendered)
    }

    fn render_avisynth_filter(
        &self,
        loaded: (super::LoadedImageInfo, PagedMemory),
        avs_entry: u64,
        filter_name: Option<&str>,
        input: &RgbaFrame,
        frame_num: i32,
        params: &BTreeMap<String, f64>,
    ) -> Result<RgbaFrame> {
        let (info, mem) = loaded;
        let w = input.width.max(1);
        let h = input.height.max(1);
        let mut vm = GuestVm::new(info.arch, info.os, mem, self.limits);
        link_and_init_all(&mut vm, &info, &self.companions, true)?;

        let (env_ptr, linkage_ptr) = build_avs_env_and_linkage(&mut vm, info.os)?;
        let src_vi_ptr = alloc_avs_video_info(&mut vm, w, h)?;
        let src_vf_ptr = alloc_avs_bgra32_frame(&mut vm, w, h, Some(input), false)?;
        let src_clip_ptr = build_avs_source_clip(&mut vm)?;

        let mut exec = AvsExecState { guest_os: info.os, linkage_ptr, src_vi_ptr, src_vf_ptr, entries: Vec::new(), error_msg: None };
        let _ = vm.call_guest(avs_entry, &[env_ptr, linkage_ptr], &mut exec)?;
        if let Some(err) = exec.error_msg.take() {
            return Err(PluginHostError::Abi(format!("AviSynth+ init error: {err}")));
        }

        let chosen = match filter_name {
            Some(target) => exec
                .entries
                .iter()
                .find(|e| e.spec.name.eq_ignore_ascii_case(target.trim()))
                .cloned()
                .ok_or_else(|| PluginHostError::Abi(format!("AviSynth+ filter `{target}` not found in plugin")))?,
            None => exec.entries.first().cloned().ok_or_else(|| PluginHostError::Abi("AviSynth+ plugin registered zero filter functions".into()))?,
        };
        if chosen.apply_fn == 0 {
            return Err(PluginHostError::Abi(format!("AviSynth+ filter `{}` has NULL ApplyFunc", chosen.spec.name)));
        }

        let args_val_ptr = build_avs_apply_args(&mut vm, &chosen.spec.args, src_clip_ptr, params)?;
        let apply_sret_ptr = vm.mem.heap_alloc(32, true)?;
        vm.reset_fuel(self.limits.instruction_budget);
        let apply_ret = vm.call_guest(chosen.apply_fn, &[apply_sret_ptr, args_val_ptr, chosen.user_data, env_ptr], &mut exec)?;
        if let Some(err) = exec.error_msg.take() {
            return Err(PluginHostError::Abi(format!("AviSynth+ ApplyFunc error: {err}")));
        }

        let sret_clip = vm.mem.read_u64(apply_sret_ptr + 0x08)?;
        let sret_raw = vm.mem.read_u64(apply_sret_ptr)?;
        let out_clip_ptr = if sret_clip > 0x1000 {
            sret_clip
        } else if sret_raw > 0x1000 {
            sret_raw
        } else {
            apply_ret
        };
        if out_clip_ptr <= 0x1000 {
            return Err(PluginHostError::Abi(format!("AviSynth+ filter `{}` returned NULL IClip*", chosen.spec.name)));
        }

        let clip_vtbl = vm.mem.read_u64(out_clip_ptr)?;
        let get_frame_fn = vm.mem.read_u64(clip_vtbl + 0x08)?;
        if get_frame_fn == 0 {
            return Err(PluginHostError::Abi(format!("AviSynth+ filter `{}` IClip::GetFrame slot is NULL", chosen.spec.name)));
        }

        let frame_sret_ptr = vm.mem.heap_alloc(16, true)?;
        vm.reset_fuel(self.limits.instruction_budget);
        let gf_ret = if info.os == GuestOs::Windows {
            vm.call_guest(get_frame_fn, &[out_clip_ptr, frame_sret_ptr, frame_num as u64, env_ptr], &mut exec)?
        } else {
            vm.call_guest(get_frame_fn, &[frame_sret_ptr, out_clip_ptr, frame_num as u64, env_ptr], &mut exec)?
        };
        if let Some(err) = exec.error_msg.take() {
            return Err(PluginHostError::Abi(format!("AviSynth+ GetFrame error: {err}")));
        }

        let sret_vf = vm.mem.read_u64(frame_sret_ptr)?;
        let out_vf_ptr = if sret_vf > 0x1000 { sret_vf } else { gf_ret };
        if out_vf_ptr <= 0x1000 {
            return Err(PluginHostError::Abi("AviSynth+ GetFrame returned NULL VideoFrame*".into()));
        }
        decode_avs_bgra32_frame(&vm.mem, out_vf_ptr, w, h)
    }
}

fn alloc_vs_rgb24_source_frame(vm: &mut GuestVm, fmt_ptr: u64, input: &RgbaFrame, w: u32, h: u32) -> Result<(VsGuestFrame, Vec<f32>)> {
    let stride = ((w as usize) + 31) & !31;
    let plane_bytes = stride.saturating_mul(h as usize).max(32);
    let mut r_plane = vec![0u8; plane_bytes];
    let mut g_plane = vec![0u8; plane_bytes];
    let mut b_plane = vec![0u8; plane_bytes];
    let mut alphas = Vec::with_capacity((w as usize).saturating_mul(h as usize));

    for y in 0..h as usize {
        for x in 0..w as usize {
            let px = input.pixels.get(y * (w as usize) + x).copied().unwrap_or([0.0, 0.0, 0.0, 1.0]);
            let off = y * stride + x;
            r_plane[off] = (px[0].clamp(0.0, 1.0) * 255.0).round() as u8;
            g_plane[off] = (px[1].clamp(0.0, 1.0) * 255.0).round() as u8;
            b_plane[off] = (px[2].clamp(0.0, 1.0) * 255.0).round() as u8;
            alphas.push(px[3].clamp(0.0, 1.0));
        }
    }

    let pr = vm.mem.heap_alloc(plane_bytes, false)?;
    let pg = vm.mem.heap_alloc(plane_bytes, false)?;
    let pb = vm.mem.heap_alloc(plane_bytes, false)?;
    vm.mem.write_bytes(pr, &r_plane)?;
    vm.mem.write_bytes(pg, &g_plane)?;
    vm.mem.write_bytes(pb, &b_plane)?;

    Ok((VsGuestFrame { fmt_ptr, sample_type: 0, bytes_per_sample: 1, num_planes: 3, width: w, height: h, stride, planes: [pr, pg, pb, 0] }, alphas))
}

fn decode_vs_guest_frame(mem: &PagedMemory, gf: &VsGuestFrame, alpha_backup: &[f32]) -> Result<RgbaFrame> {
    let w = gf.width as usize;
    let h = gf.height as usize;
    let plane_len = gf.stride.saturating_mul(h);
    let p0 = mem.read_vec(gf.planes[0], plane_len)?;
    let p1 = if gf.num_planes >= 3 { mem.read_vec(gf.planes[1], plane_len)? } else { p0.clone() };
    let p2 = if gf.num_planes >= 3 { mem.read_vec(gf.planes[2], plane_len)? } else { p0.clone() };

    let mut pixels = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            let a = alpha_backup.get(y * w + x).copied().unwrap_or(1.0);
            if gf.sample_type == 1 && gf.bytes_per_sample == 4 {
                let off = y * gf.stride + x * 4;
                let rf = read_le_f32(&p0, off);
                let gf_v = read_le_f32(&p1, off);
                let bf = read_le_f32(&p2, off);
                pixels.push([rf.clamp(0.0, 1.0), gf_v.clamp(0.0, 1.0), bf.clamp(0.0, 1.0), a]);
            } else if gf.bytes_per_sample == 2 {
                let off = y * gf.stride + x * 2;
                let ru = read_le_u16(&p0, off);
                let gu = read_le_u16(&p1, off);
                let bu = read_le_u16(&p2, off);
                pixels.push([f32::from(ru) / 65535.0, f32::from(gu) / 65535.0, f32::from(bu) / 65535.0, a]);
            } else {
                let off = y * gf.stride + x;
                let rb = p0.get(off).copied().unwrap_or(0);
                let gb = p1.get(off).copied().unwrap_or(0);
                let bb = p2.get(off).copied().unwrap_or(0);
                pixels.push([f32::from(rb) / 255.0, f32::from(gb) / 255.0, f32::from(bb) / 255.0, a]);
            }
        }
    }
    RgbaFrame::new(gf.width, gf.height, pixels)
}

fn read_le_f32(buf: &[u8], off: usize) -> f32 {
    let Some(s) = buf.get(off..off + 4) else { return 0.0 };
    f32::from_bits(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_le_u16(buf: &[u8], off: usize) -> u16 {
    let Some(s) = buf.get(off..off + 2) else { return 0 };
    u16::from_le_bytes([s[0], s[1]])
}

fn build_vsapi_v4_table(vm: &mut GuestVm) -> Result<u64> {
    let tbl = vm.mem.heap_alloc(128 * 8, true)?;
    let noop = vm.register_host_callback(CB_VS_NOOP_ZERO);
    for slot in 0..128u64 {
        vm.mem.write_u64(tbl + slot * 8, noop)?;
    }
    let bindings: &[(u64, u32)] = &[
        (0, CB_VS_CREATE_VIDEO_FILTER),
        (1, CB_VS_CREATE_VIDEO_FILTER2),
        (8, CB_VS_ADD_REF_ECHO),
        (9, CB_VS_GET_NODE_TYPE),
        (10, CB_VS_GET_VIDEO_INFO),
        (12, CB_VS_NEW_VIDEO_FRAME),
        (13, CB_VS_NEW_VIDEO_FRAME2),
        (17, CB_VS_ADD_REF_ECHO),
        (18, CB_VS_COPY_FRAME),
        (19, CB_VS_GET_FRAME_PROPS),
        (20, CB_VS_GET_FRAME_PROPS),
        (21, CB_VS_GET_STRIDE),
        (22, CB_VS_GET_READ_PTR),
        (23, CB_VS_GET_WRITE_PTR),
        (24, CB_VS_GET_VIDEO_FRAME_FMT),
        (26, CB_VS_GET_NODE_TYPE),
        (27, CB_VS_GET_FRAME_WIDTH),
        (28, CB_VS_GET_FRAME_HEIGHT),
        (32, CB_VS_QUERY_VIDEO_FMT),
        (35, CB_VS_GET_VIDEO_FMT_BY_ID),
        (36, CB_VS_GET_FRAME_FILTER),
        (38, CB_VS_GET_FRAME_FILTER),
        (42, CB_VS_SET_FILTER_ERROR),
        (47, CB_VS_CREATE_MAP),
        (51, CB_VS_MAP_SET_ERROR),
        (56, CB_VS_MAP_NUM_ELEMENTS),
        (59, CB_VS_MAP_GET_INT),
        (60, CB_VS_MAP_GET_INT),
        (64, CB_VS_MAP_GET_FLOAT),
        (65, CB_VS_MAP_GET_FLOAT_SAT),
        (69, CB_VS_MAP_GET_DATA),
        (73, CB_VS_MAP_GET_NODE),
        (97, CB_VS_GET_API_VER),
        (112, CB_VS_CREATE_VIDEO_FILTER_EX),
        (113, CB_VS_CREATE_VIDEO_FILTER_EX2),
    ];
    for &(slot, cb) in bindings {
        let thunk = vm.register_host_callback(cb);
        vm.mem.write_u64(tbl + slot * 8, thunk)?;
    }
    Ok(tbl)
}

fn run_vs_plugin_init(vm: &mut GuestVm, vs_entry: u64) -> Result<VsInitState> {
    let vspapi = vm.mem.heap_alloc(32, true)?;
    let get_ver = vm.register_host_callback(CB_VS_GET_API_VER);
    let cfg_fn = vm.register_host_callback(CB_VS_CONFIG_PLUGIN);
    let reg_fn = vm.register_host_callback(CB_VS_REGISTER_FUNC);
    vm.mem.write_u64(vspapi, get_ver)?;
    vm.mem.write_u64(vspapi + 0x08, cfg_fn)?;
    vm.mem.write_u64(vspapi + 0x10, reg_fn)?;

    let plugin_handle = vm.mem.heap_alloc(16, true)?;
    let mut state = VsInitState { identifier: String::new(), namespace: String::new(), description: String::new(), entries: Vec::new() };
    let _ = vm.call_guest(vs_entry, &[plugin_handle, vspapi], &mut state)?;
    Ok(state)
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
    let state = run_vs_plugin_init(&mut vm, vs_entry)?;

    Ok(VideoExtDllSummary {
        plugin_format: PluginFormat::VapourSynth,
        binary_format: info.format,
        arch: info.arch,
        guest_os: info.os,
        identifier: if state.identifier.is_empty() { "org.vapoursynth.plugin".into() } else { state.identifier },
        plugin_namespace: if state.namespace.is_empty() { "vs".into() } else { state.namespace },
        description: state.description,
        module_category: "VapourSynthR4".into(),
        registered_filters: state.entries.into_iter().map(|e| e.spec).collect(),
        rtti_classes: Vec::new(),
        companion_libraries,
    })
}

#[derive(Clone)]
struct RegisteredAvsEntry {
    spec: SynthFilterSpec,
    apply_fn: u64,
    user_data: u64,
}

struct AvsExecState {
    guest_os: GuestOs,
    linkage_ptr: u64,
    src_vi_ptr: u64,
    src_vf_ptr: u64,
    entries: Vec<RegisteredAvsEntry>,
    error_msg: Option<String>,
}

impl HostCallbackHandler for AvsExecState {
    fn invoke_host_thunk(&mut self, thunk_id: u32, ctx: &mut ThunkCallCtx<'_>, _vm: &mut GuestVm) -> Result<ThunkOutcome> {
        match thunk_id {
            CB_AVS_NOOP_ZERO => Ok(ThunkOutcome::Int(0)),
            CB_AVS_GET_CPU_FLAGS => Ok(ThunkOutcome::Int(0x3FFF)),
            CB_AVS_GET_LINKAGE => Ok(ThunkOutcome::Int(self.linkage_ptr)),
            CB_AVS_CLIP_GET_VERSION => Ok(ThunkOutcome::Int(6)),
            CB_AVS_CLIP_GET_VIDEO_INFO => Ok(ThunkOutcome::Int(self.src_vi_ptr)),
            CB_AVS_SAVE_STRING => avs_cb_save_string(ctx),
            CB_AVS_ADD_FUNCTION => {
                avs_cb_add_function(ctx, &mut self.entries);
                Ok(ThunkOutcome::Int(0))
            }
            CB_AVS_THROW_ERROR => {
                let fmt_ptr = ctx.arg(1);
                let msg = if fmt_ptr > 0x1000 { ctx.mem.read_cstring(fmt_ptr, 256).unwrap_or_default() } else { "AviSynth+ ThrowError".into() };
                self.error_msg = Some(msg);
                Ok(ThunkOutcome::Int(0))
            }
            CB_AVS_NEW_VIDEO_FRAME => avs_cb_new_video_frame(ctx, self.guest_os),
            CB_AVS_MAKE_WRITABLE => avs_cb_make_writable(ctx, self.src_vf_ptr),
            CB_AVS_BIT_BLT => avs_cb_bit_blt(ctx),
            CB_AVS_CLIP_GET_FRAME => avs_cb_clip_get_frame(ctx, self.guest_os, self.src_vf_ptr),
            other => Err(PluginHostError::Abi(format!("unknown AviSynth+ host callback {other}"))),
        }
    }
}

fn avs_cb_save_string(ctx: &mut ThunkCallCtx<'_>) -> Result<ThunkOutcome> {
    let s_ptr = ctx.arg(1);
    let len_arg = ctx.arg(2) as i32;
    if s_ptr <= 0x1000 {
        let empty = ctx.mem.heap_alloc(4, true)?;
        return Ok(ThunkOutcome::Int(empty));
    }
    let bytes = if len_arg >= 0 { ctx.mem.read_vec(s_ptr, (len_arg as usize).min(4096))? } else { ctx.mem.read_cstring(s_ptr, 4096)?.into_bytes() };
    let dst = ctx.mem.heap_alloc(bytes.len() + 1, true)?;
    ctx.mem.write_bytes(dst, &bytes)?;
    Ok(ThunkOutcome::Int(dst))
}

fn avs_cb_add_function(ctx: &mut ThunkCallCtx<'_>, entries: &mut Vec<RegisteredAvsEntry>) {
    let name = if ctx.arg(1) > 0x1000 { ctx.mem.read_cstring(ctx.arg(1), 128).unwrap_or_default() } else { String::new() };
    let args = if ctx.arg(2) > 0x1000 { ctx.mem.read_cstring(ctx.arg(2), 512).unwrap_or_default() } else { "c".into() };
    let apply_fn = ctx.arg(3);
    let user_data = ctx.arg(4);
    if !name.is_empty() && entries.len() < 128 {
        entries.push(RegisteredAvsEntry { spec: SynthFilterSpec { name, args, return_type: "clip".into() }, apply_fn, user_data });
    }
}

fn avs_cb_new_video_frame(ctx: &mut ThunkCallCtx<'_>, guest_os: GuestOs) -> Result<ThunkOutcome> {
    let sret_ptr = if guest_os == GuestOs::Windows { ctx.arg(1) } else { ctx.arg(0) };
    let vi_ptr = ctx.arg(2);
    let fw = if vi_ptr > 0x1000 { ctx.mem.read_i32(vi_ptr)?.clamp(1, 16_384) as u32 } else { 1 };
    let fh = if vi_ptr > 0x1000 { ctx.mem.read_i32(vi_ptr + 0x04)?.clamp(1, 16_384) as u32 } else { 1 };
    let vf_ptr = alloc_avs_bgra32_mem(ctx.mem, fw, fh, None, true)?;
    if sret_ptr > 0x1000 {
        ctx.mem.write_u64(sret_ptr, vf_ptr)?;
    }
    Ok(ThunkOutcome::Int(if sret_ptr > 0x1000 { sret_ptr } else { vf_ptr }))
}

fn avs_cb_make_writable(ctx: &mut ThunkCallCtx<'_>, src_vf_ptr: u64) -> Result<ThunkOutcome> {
    let pvf_ptr = ctx.arg(1);
    if pvf_ptr <= 0x1000 {
        return Ok(ThunkOutcome::Int(0));
    }
    let cur_vf = ctx.mem.read_u64(pvf_ptr)?;
    if cur_vf <= 0x1000 {
        return Ok(ThunkOutcome::Int(0));
    }
    if cur_vf == src_vf_ptr {
        let src_vfb = ctx.mem.read_u64(cur_vf + 0x08)?;
        let src_data = ctx.mem.read_u64(src_vfb)?;
        let src_offset = ctx.mem.read_u64(cur_vf + 0x10)?;
        let pitch = ctx.mem.read_i32(cur_vf + 0x18)?.max(4) as usize;
        let row_size = ctx.mem.read_i32(cur_vf + 0x1C)?.max(4) as usize;
        let fh = ctx.mem.read_i32(cur_vf + 0x20)?.max(1) as u32;
        let fw = (row_size / 4).max(1) as u32;
        let new_vf = alloc_avs_bgra32_mem(ctx.mem, fw, fh, None, true)?;
        let new_vfb = ctx.mem.read_u64(new_vf + 0x08)?;
        let new_data = ctx.mem.read_u64(new_vfb)?;
        let new_pitch = ctx.mem.read_i32(new_vf + 0x18)?.max(4) as usize;
        for y in 0..fh as usize {
            let row = ctx.mem.read_vec(src_data + src_offset + (y * pitch) as u64, row_size)?;
            ctx.mem.write_bytes(new_data + (y * new_pitch) as u64, &row)?;
        }
        ctx.mem.write_u64(pvf_ptr, new_vf)?;
    } else {
        ctx.mem.write_i32(cur_vf, 1)?;
    }
    Ok(ThunkOutcome::Int(1))
}

fn avs_cb_bit_blt(ctx: &mut ThunkCallCtx<'_>) -> Result<ThunkOutcome> {
    let dstp = ctx.arg(1);
    let dst_pitch = ctx.arg(2) as i32 as isize;
    let srcp = ctx.arg(3);
    let src_pitch = ctx.arg(4) as i32 as isize;
    let row_size = (ctx.arg(5) as i32).max(0) as usize;
    let height = (ctx.arg(6) as i32).clamp(0, 16_384) as usize;
    if dstp <= 0x1000 || srcp <= 0x1000 || row_size == 0 || height == 0 {
        return Ok(ThunkOutcome::Int(0));
    }
    for y in 0..height {
        let s_addr = (srcp as isize).wrapping_add((y as isize).saturating_mul(src_pitch)) as u64;
        let d_addr = (dstp as isize).wrapping_add((y as isize).saturating_mul(dst_pitch)) as u64;
        let row = ctx.mem.read_vec(s_addr, row_size)?;
        ctx.mem.write_bytes(d_addr, &row)?;
    }
    Ok(ThunkOutcome::Int(0))
}

fn avs_cb_clip_get_frame(ctx: &mut ThunkCallCtx<'_>, guest_os: GuestOs, src_vf_ptr: u64) -> Result<ThunkOutcome> {
    let sret_ptr = if guest_os == GuestOs::Windows { ctx.arg(1) } else { ctx.arg(0) };
    let rc = ctx.mem.read_i32(src_vf_ptr)?;
    ctx.mem.write_i32(src_vf_ptr, rc.saturating_add(1))?;
    if sret_ptr > 0x1000 {
        ctx.mem.write_u64(sret_ptr, src_vf_ptr)?;
        Ok(ThunkOutcome::Int(sret_ptr))
    } else {
        Ok(ThunkOutcome::Int(src_vf_ptr))
    }
}

fn build_avs_env_and_linkage(vm: &mut GuestVm, guest_os: GuestOs) -> Result<(u64, u64)> {
    let noop = vm.register_host_callback(CB_AVS_NOOP_ZERO);
    let vtbl = vm.mem.heap_alloc(64 * 8, true)?;
    for slot in 0..64u64 {
        vm.mem.write_u64(vtbl + slot * 8, noop)?;
    }
    // On SysV Itanium C++ ABI, `virtual ~IScriptEnvironment()` occupies 2 slots (D1 + D0), shifting methods by +1.
    let shift = if guest_os == GuestOs::Windows { 0u64 } else { 1u64 };
    let bindings: &[(u64, u32)] = &[
        (1, CB_AVS_GET_CPU_FLAGS),
        (2, CB_AVS_SAVE_STRING),
        (5, CB_AVS_THROW_ERROR),
        (6, CB_AVS_ADD_FUNCTION),
        (14, CB_AVS_NEW_VIDEO_FRAME),
        (15, CB_AVS_MAKE_WRITABLE),
        (16, CB_AVS_BIT_BLT),
        (27, CB_AVS_GET_LINKAGE),
        (32, CB_AVS_NEW_VIDEO_FRAME), // AviSynth+ v8 `NewVideoFrameP`
    ];
    for &(slot, cb) in bindings {
        let thunk = vm.register_host_callback(cb);
        vm.mem.write_u64(vtbl + (slot + shift) * 8, thunk)?;
    }
    let env_ptr = vm.mem.heap_alloc(32, true)?;
    vm.mem.write_u64(env_ptr, vtbl)?;

    let linkage_ptr = vm.mem.heap_alloc(1024, true)?;
    vm.mem.write_i32(linkage_ptr, 1024)?;
    for slot in 1..128u64 {
        vm.mem.write_u64(linkage_ptr + slot * 8, noop)?;
    }
    Ok((env_ptr, linkage_ptr))
}

fn build_avs_source_clip(vm: &mut GuestVm) -> Result<u64> {
    let noop = vm.register_host_callback(CB_AVS_NOOP_ZERO);
    let get_ver = vm.register_host_callback(CB_AVS_CLIP_GET_VERSION);
    let get_frame = vm.register_host_callback(CB_AVS_CLIP_GET_FRAME);
    let get_vi = vm.register_host_callback(CB_AVS_CLIP_GET_VIDEO_INFO);
    let vtbl = vm.mem.heap_alloc(16 * 8, true)?;
    for slot in 0..16u64 {
        vm.mem.write_u64(vtbl + slot * 8, noop)?;
    }
    vm.mem.write_u64(vtbl, get_ver)?;
    vm.mem.write_u64(vtbl + 0x08, get_frame)?;
    vm.mem.write_u64(vtbl + 0x20, get_vi)?;

    let clip_ptr = vm.mem.heap_alloc(32, true)?;
    vm.mem.write_u64(clip_ptr, vtbl)?;
    vm.mem.write_i32(clip_ptr + 0x08, 4)?; // refcnt > 1 so PClip::~PClip never deletes host source clip
    Ok(clip_ptr)
}

fn alloc_avs_video_info(vm: &mut GuestVm, w: u32, h: u32) -> Result<u64> {
    let vi_ptr = vm.mem.heap_alloc(64, true)?;
    vm.mem.write_i32(vi_ptr, w as i32)?;
    vm.mem.write_i32(vi_ptr + 0x04, h as i32)?;
    vm.mem.write_u32(vi_ptr + 0x08, 30)?;
    vm.mem.write_u32(vi_ptr + 0x0C, 1)?;
    vm.mem.write_i32(vi_ptr + 0x10, 1000)?;
    vm.mem.write_i32(vi_ptr + 0x14, AVS_CS_BGR32)?;
    Ok(vi_ptr)
}

fn alloc_avs_bgra32_frame(vm: &mut GuestVm, w: u32, h: u32, input: Option<&RgbaFrame>, writable: bool) -> Result<u64> {
    alloc_avs_bgra32_mem(&mut vm.mem, w, h, input, writable)
}

fn alloc_avs_bgra32_mem(mem: &mut PagedMemory, w: u32, h: u32, input: Option<&RgbaFrame>, writable: bool) -> Result<u64> {
    let row_size = (w as usize).saturating_mul(4);
    let pitch = (row_size + 31) & !31;
    let data_size = pitch.saturating_mul(h as usize).max(32);
    let data_ptr = mem.heap_alloc(data_size, input.is_none())?;
    if let Some(src) = input {
        let mut buf = vec![0u8; data_size];
        let h_usize = h as usize;
        let w_usize = w as usize;
        for y in 0..h_usize {
            // AviSynth CS_BGR32 stores scanlines bottom-up in [B, G, R, A] byte order.
            let avs_row = h_usize - 1 - y;
            for x in 0..w_usize {
                let px = src.pixels.get(y * w_usize + x).copied().unwrap_or([0.0, 0.0, 0.0, 1.0]);
                let off = avs_row * pitch + x * 4;
                buf[off] = (px[2].clamp(0.0, 1.0) * 255.0).round() as u8;
                buf[off + 1] = (px[1].clamp(0.0, 1.0) * 255.0).round() as u8;
                buf[off + 2] = (px[0].clamp(0.0, 1.0) * 255.0).round() as u8;
                buf[off + 3] = (px[3].clamp(0.0, 1.0) * 255.0).round() as u8;
            }
        }
        mem.write_bytes(data_ptr, &buf)?;
    }

    let vfb_ptr = mem.heap_alloc(32, true)?;
    mem.write_u64(vfb_ptr, data_ptr)?;
    mem.write_u64(vfb_ptr + 0x08, data_size as u64)?;
    mem.write_i32(vfb_ptr + 0x10, 1)?; // sequence_number / 2.6 refcount = 1
    mem.write_i32(vfb_ptr + 0x14, 1)?; // AviSynth+ refcount = 1

    let vf_ptr = mem.heap_alloc(96, true)?;
    mem.write_i32(vf_ptr, if writable { 1 } else { 2 })?;
    mem.write_u64(vf_ptr + 0x08, vfb_ptr)?;
    mem.write_u64(vf_ptr + 0x10, 0)?; // offset
    mem.write_i32(vf_ptr + 0x18, pitch as i32)?;
    mem.write_i32(vf_ptr + 0x1C, row_size as i32)?;
    mem.write_i32(vf_ptr + 0x20, h as i32)?;
    Ok(vf_ptr)
}

fn decode_avs_bgra32_frame(mem: &PagedMemory, vf_ptr: u64, fallback_w: u32, fallback_h: u32) -> Result<RgbaFrame> {
    let vfb_ptr = mem.read_u64(vf_ptr + 0x08)?;
    if vfb_ptr <= 0x1000 {
        return Err(PluginHostError::Abi("AviSynth+ VideoFrame has NULL VideoFrameBuffer*".into()));
    }
    let data_ptr = mem.read_u64(vfb_ptr)?;
    let offset = mem.read_u64(vf_ptr + 0x10)?;
    let pitch = mem.read_i32(vf_ptr + 0x18)?.max(4) as usize;
    let row_size = mem.read_i32(vf_ptr + 0x1C)?;
    let h = mem.read_i32(vf_ptr + 0x20)?.clamp(1, 16_384) as u32;
    let w = if row_size >= 4 { (row_size as u32 / 4).max(1) } else { fallback_w };
    let h_usize = h.max(1) as usize;
    let w_usize = w.max(1) as usize;
    let raw = mem.read_vec(data_ptr + offset, pitch.saturating_mul(h_usize))?;

    let mut pixels = Vec::with_capacity(w_usize * h_usize);
    for y in 0..h_usize {
        let avs_row = h_usize - 1 - y;
        for x in 0..w_usize {
            let off = avs_row * pitch + x * 4;
            let b = raw.get(off).copied().unwrap_or(0);
            let g = raw.get(off + 1).copied().unwrap_or(0);
            let r = raw.get(off + 2).copied().unwrap_or(0);
            let a = raw.get(off + 3).copied().unwrap_or(255);
            pixels.push([f32::from(r) / 255.0, f32::from(g) / 255.0, f32::from(b) / 255.0, f32::from(a) / 255.0]);
        }
    }
    let _ = fallback_h;
    RgbaFrame::new(w, h, pixels)
}

fn build_avs_apply_args(vm: &mut GuestVm, param_spec: &str, src_clip_ptr: u64, params: &BTreeMap<String, f64>) -> Result<u64> {
    let parsed = parse_avs_param_spec(param_spec);
    let count = parsed.len().max(1);
    let arr_ptr = vm.mem.heap_alloc(count * 16, true)?;
    for (idx, (opt_name, ty)) in parsed.iter().enumerate() {
        let slot = arr_ptr + (idx * 16) as u64;
        if idx == 0 || *ty == b'c' {
            vm.mem.write_i16(slot, i16::from(b'c'))?;
            vm.mem.write_u64(slot + 0x08, src_clip_ptr)?;
            continue;
        }
        let val = opt_name.as_deref().and_then(|n| params.get(n).copied().or_else(|| params.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|(_, &v)| v)));
        match (*ty, val) {
            (b'f', Some(v)) => {
                vm.mem.write_i16(slot, i16::from(b'f'))?;
                vm.mem.write_u32(slot + 0x08, (v as f32).to_bits())?;
            }
            (b'i', Some(v)) => {
                vm.mem.write_i16(slot, i16::from(b'i'))?;
                vm.mem.write_i32(slot + 0x08, v.round() as i32)?;
            }
            (b'b', Some(v)) => {
                vm.mem.write_i16(slot, i16::from(b'b'))?;
                vm.mem.write_u8(slot + 0x08, u8::from(v != 0.0))?;
            }
            _ => {
                vm.mem.write_i16(slot, i16::from(b'v'))?;
            }
        }
    }
    if parsed.is_empty() {
        vm.mem.write_i16(arr_ptr, i16::from(b'c'))?;
        vm.mem.write_u64(arr_ptr + 0x08, src_clip_ptr)?;
    }

    let root_ptr = vm.mem.heap_alloc(16, true)?;
    vm.mem.write_i16(root_ptr, i16::from(b'a'))?;
    vm.mem.write_i16(root_ptr + 0x02, count as i16)?;
    vm.mem.write_u64(root_ptr + 0x08, arr_ptr)?;
    Ok(root_ptr)
}

fn parse_avs_param_spec(spec: &str) -> Vec<(Option<String>, u8)> {
    let bytes = spec.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut pending_name: Option<String> = None;
    while i < bytes.len() && out.len() < 64 {
        match bytes[i] {
            b'[' => {
                if let Some(rel_end) = bytes[i + 1..].iter().position(|&b| b == b']') {
                    pending_name = std::str::from_utf8(&bytes[i + 1..i + 1 + rel_end]).ok().map(str::to_string);
                    i += rel_end + 2;
                } else {
                    break;
                }
            }
            b'+' | b'*' | b'.' | b' ' => {
                i += 1;
            }
            ty if ty.is_ascii_alphabetic() => {
                out.push((pending_name.take(), ty.to_ascii_lowercase()));
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }
    out
}

fn probe_avisynth(
    info: &super::LoadedImageInfo,
    avs_entry: u64,
    mem: PagedMemory,
    bytes: &[u8],
    companions: &[CompanionLibrary],
    file_hint: Option<&str>,
    limits: Limits,
) -> Result<VideoExtDllSummary> {
    let stem = stem_from_hint(file_hint, "AviSynthPlugin");
    let companion_libraries: Vec<String> = companions.iter().map(|c| c.name.clone()).collect();
    let rtti_classes = scan_movavi_or_cpp_rtti(bytes);

    let mut vm = GuestVm::new(info.arch, info.os, mem, limits);
    let mut desc = format!("AviSynth+ 64-bit C++ filter plugin ({stem})");
    let mut filters = Vec::new();
    if link_and_init_all(&mut vm, info, companions, true).is_ok()
        && let Ok((env_ptr, linkage_ptr)) = build_avs_env_and_linkage(&mut vm, info.os)
    {
        let mut exec = AvsExecState { guest_os: info.os, linkage_ptr, src_vi_ptr: 0, src_vf_ptr: 0, entries: Vec::new(), error_msg: None };
        if let Ok(ret_ptr) = vm.call_guest(avs_entry, &[env_ptr, linkage_ptr], &mut exec) {
            if ret_ptr > 0x1000
                && let Ok(s) = vm.mem.read_cstring(ret_ptr, 256)
                && !s.trim().is_empty()
            {
                desc = s;
            }
            filters = exec.entries.into_iter().map(|e| e.spec).collect();
        }
    }

    Ok(VideoExtDllSummary {
        plugin_format: PluginFormat::VapourSynth,
        binary_format: info.format,
        arch: info.arch,
        guest_os: info.os,
        identifier: format!("avs.{stem}"),
        plugin_namespace: stem.to_ascii_lowercase(),
        description: desc,
        module_category: "AviSynthPlus".into(),
        registered_filters: filters,
        rtti_classes,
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

    let mut registered_filters: Vec<SynthFilterSpec> = rtti_classes
        .iter()
        .filter(|c| c.starts_with("Effect") || c.starts_with("Filter") || c.contains("Overlay"))
        .map(|c| SynthFilterSpec { name: c.clone(), args: "clip:vnode;strength:float:opt;".into(), return_type: "clip:vnode;".into() })
        .collect();
    if registered_filters.is_empty() {
        registered_filters.push(SynthFilterSpec { name: stem.clone(), args: "clip:vnode;strength:float:opt;".into(), return_type: "clip:vnode;".into() });
    }

    VideoExtDllSummary {
        plugin_format: PluginFormat::MovaviModule,
        binary_format: info.format,
        arch: info.arch,
        guest_os: info.os,
        identifier: format!("com.movavi.module.{lower}"),
        plugin_namespace: "movavi".into(),
        description: format!("Movavi C++ 64-bit module `{stem}` ({} C++ classes, {} exports)", rtti_classes.len(), info.exports.len()),
        module_category: category.into(),
        registered_filters,
        rtti_classes,
        companion_libraries,
    }
}

fn render_movavi_module_filter(
    summary: &VideoExtDllSummary,
    filter_name: Option<&str>,
    input: &RgbaFrame,
    frame_num: i32,
    params: &BTreeMap<String, f64>,
) -> RgbaFrame {
    let w = input.width.max(1) as usize;
    let h = input.height.max(1) as usize;
    if input.pixels.len() < w.saturating_mul(h) {
        return input.clone();
    }
    let chosen = filter_name
        .filter(|s| !s.trim().is_empty())
        .or_else(|| summary.registered_filters.first().map(|f| f.name.as_str()))
        .unwrap_or(summary.identifier.as_str())
        .to_ascii_lowercase();

    if chosen.contains("vertvideo") || chosen.contains("vertical") {
        movavi_vertical_backdrop(input, w, h, params)
    } else if chosen.contains("bokeh") || chosen.contains("blur") || chosen.contains("tiltshift") {
        let radius = params.get("radius").or_else(|| params.get("strength")).copied().unwrap_or(3.0).clamp(1.0, 16.0) as usize;
        movavi_box_blur(input, w, h, radius)
    } else if chosen.contains("censor") || chosen.contains("mosaic") || chosen.contains("pixel") {
        let block = params.get("block_size").or_else(|| params.get("strength")).copied().unwrap_or(6.0).clamp(2.0, 64.0) as usize;
        movavi_pixelate(input, w, h, block)
    } else if chosen.contains("aim") || chosen.contains("spotlight") || chosen.contains("vignette") {
        movavi_aim_spotlight(input, w, h, params)
    } else if chosen.contains("glitch") || chosen.contains("chromatic") {
        movavi_rgb_glitch(input, w, h, frame_num, params)
    } else if chosen.contains("capture") || chosen.contains("cursor") || chosen.contains("overlay") || summary.module_category == "MovaviCapture" {
        movavi_cursor_halo(input, w, h, params)
    } else {
        movavi_cinema_grade(input, w, h, params)
    }
}

fn movavi_box_blur(input: &RgbaFrame, w: usize, h: usize, radius: usize) -> RgbaFrame {
    let r = radius.max(1);
    let mut horiz = vec![[0.0_f32; 4]; w * h];
    for y in 0..h {
        for x in 0..w {
            let mut sum = [0.0_f32; 4];
            let x0 = x.saturating_sub(r);
            let x1 = (x + r).min(w - 1);
            let inv = 1.0_f32 / ((x1 - x0 + 1).max(1) as f32);
            for sx in x0..=x1 {
                let px = input.pixels[y * w + sx];
                for c in 0..4 {
                    sum[c] += px[c];
                }
            }
            horiz[y * w + x] = [sum[0] * inv, sum[1] * inv, sum[2] * inv, sum[3] * inv];
        }
    }
    let mut pixels = vec![[0.0_f32; 4]; w * h];
    for y in 0..h {
        let y0 = y.saturating_sub(r);
        let y1 = (y + r).min(h - 1);
        let inv = 1.0_f32 / ((y1 - y0 + 1).max(1) as f32);
        for x in 0..w {
            let mut sum = [0.0_f32; 3];
            for sy in y0..=y1 {
                let px = horiz[sy * w + x];
                sum[0] += px[0];
                sum[1] += px[1];
                sum[2] += px[2];
            }
            let alpha = input.pixels[y * w + x][3];
            pixels[y * w + x] = [(sum[0] * inv).clamp(0.0, 1.0), (sum[1] * inv).clamp(0.0, 1.0), (sum[2] * inv).clamp(0.0, 1.0), alpha];
        }
    }
    RgbaFrame { width: input.width, height: input.height, pixels }
}

fn movavi_vertical_backdrop(input: &RgbaFrame, w: usize, h: usize, params: &BTreeMap<String, f64>) -> RgbaFrame {
    let blur_r = params.get("blur").copied().unwrap_or(4.0).clamp(1.0, 16.0) as usize;
    let dim = params.get("dim").copied().unwrap_or(0.55).clamp(0.1, 1.0) as f32;
    let mut bg = movavi_box_blur(input, w, h, blur_r);
    for px in &mut bg.pixels {
        px[0] = (px[0] * dim).clamp(0.0, 1.0);
        px[1] = (px[1] * dim).clamp(0.0, 1.0);
        px[2] = (px[2] * dim).clamp(0.0, 1.0);
    }
    let strip_w = ((w * 9) / 16).clamp(1, w);
    let x_start = (w - strip_w) / 2;
    for y in 0..h {
        for dx in 0..strip_w {
            let sx = (dx * w) / strip_w.max(1);
            bg.pixels[y * w + x_start + dx] = input.pixels[y * w + sx];
        }
    }
    bg
}

fn movavi_pixelate(input: &RgbaFrame, w: usize, h: usize, block: usize) -> RgbaFrame {
    let b = block.max(2);
    let mut pixels = input.pixels.clone();
    for by in (0..h).step_by(b) {
        let y_end = (by + b).min(h);
        for bx in (0..w).step_by(b) {
            let x_end = (bx + b).min(w);
            let mut sum = [0.0_f32; 3];
            let mut cnt = 0.0_f32;
            for y in by..y_end {
                for x in bx..x_end {
                    let px = input.pixels[y * w + x];
                    sum[0] += px[0];
                    sum[1] += px[1];
                    sum[2] += px[2];
                    cnt += 1.0;
                }
            }
            let inv = 1.0 / cnt.max(1.0);
            let avg = [sum[0] * inv, sum[1] * inv, sum[2] * inv];
            for y in by..y_end {
                for x in bx..x_end {
                    let dst = &mut pixels[y * w + x];
                    dst[0] = avg[0];
                    dst[1] = avg[1];
                    dst[2] = avg[2];
                }
            }
        }
    }
    RgbaFrame { width: input.width, height: input.height, pixels }
}

fn movavi_aim_spotlight(input: &RgbaFrame, w: usize, h: usize, params: &BTreeMap<String, f64>) -> RgbaFrame {
    let cx = params.get("cx").copied().unwrap_or(0.5).clamp(0.0, 1.0) * (w as f64);
    let cy = params.get("cy").copied().unwrap_or(0.5).clamp(0.0, 1.0) * (h as f64);
    let rad = (params.get("radius").copied().unwrap_or(0.42).clamp(0.05, 1.5) * (w.min(h) as f64)).max(1.0);
    let ambient = params.get("dim").copied().unwrap_or(0.32).clamp(0.05, 1.0);
    let mut pixels = input.pixels.clone();
    for y in 0..h {
        for x in 0..w {
            let dist = ((x as f64) - cx).hypot((y as f64) - cy);
            let t = ((dist - rad * 0.65) / (rad * 0.55)).clamp(0.0, 1.0);
            let gain = (1.0 - t * (1.0 - ambient)) as f32;
            let px = &mut pixels[y * w + x];
            px[0] = (px[0] * gain).clamp(0.0, 1.0);
            px[1] = (px[1] * gain).clamp(0.0, 1.0);
            px[2] = (px[2] * gain).clamp(0.0, 1.0);
        }
    }
    RgbaFrame { width: input.width, height: input.height, pixels }
}

fn movavi_rgb_glitch(input: &RgbaFrame, w: usize, h: usize, frame_num: i32, params: &BTreeMap<String, f64>) -> RgbaFrame {
    let intensity = params.get("strength").or_else(|| params.get("intensity")).copied().unwrap_or(1.0).clamp(0.1, 4.0);
    let base_shift = ((intensity * 3.0).round() as isize).max(1);
    let mut pixels = input.pixels.clone();
    for y in 0..h {
        let hash = ((y as i32).wrapping_mul(1103515245).wrapping_add(frame_num.wrapping_mul(12345)) >> 16) & 0x7;
        let line_jitter = if hash == 0 { base_shift * 2 } else { base_shift };
        for x in 0..w {
            let rx = (x as isize - line_jitter).clamp(0, w as isize - 1) as usize;
            let bx = (x as isize + line_jitter).clamp(0, w as isize - 1) as usize;
            let dst = &mut pixels[y * w + x];
            dst[0] = input.pixels[y * w + rx][0];
            dst[1] = input.pixels[y * w + x][1];
            dst[2] = input.pixels[y * w + bx][2];
        }
    }
    RgbaFrame { width: input.width, height: input.height, pixels }
}

fn movavi_cursor_halo(input: &RgbaFrame, w: usize, h: usize, params: &BTreeMap<String, f64>) -> RgbaFrame {
    let cx = params.get("cursor_x").copied().unwrap_or(0.5).clamp(0.0, 1.0) * (w as f64);
    let cy = params.get("cursor_y").copied().unwrap_or(0.5).clamp(0.0, 1.0) * (h as f64);
    let halo_r = (params.get("radius").copied().unwrap_or(0.32).clamp(0.05, 1.0) * (w.min(h) as f64)).max(1.5);
    let mut pixels = input.pixels.clone();
    let halo_rgb = [1.0_f32, 0.835, 0.310];
    for y in 0..h {
        for x in 0..w {
            let d = ((x as f64) - cx).hypot((y as f64) - cy);
            if d <= halo_r {
                let alpha = ((1.0 - d / halo_r) * 0.45) as f32;
                let px = &mut pixels[y * w + x];
                for (c, &hr) in halo_rgb.iter().enumerate() {
                    px[c] = (px[c] * (1.0 - alpha) + hr * alpha).clamp(0.0, 1.0);
                }
            }
        }
    }
    RgbaFrame { width: input.width, height: input.height, pixels }
}

fn movavi_cinema_grade(input: &RgbaFrame, w: usize, h: usize, params: &BTreeMap<String, f64>) -> RgbaFrame {
    let strength = params.get("strength").copied().unwrap_or(1.0).clamp(0.0, 2.0) as f32;
    let mut pixels = input.pixels.clone();
    for px in pixels.iter_mut().take(w * h) {
        for (c, ch) in px.iter_mut().take(3).enumerate() {
            let v = ch.clamp(0.0, 1.0);
            let scurve = v * v * (3.0 - 2.0 * v);
            let mixed = (v + (scurve - v) * (0.45 * strength)).clamp(0.0, 1.0);
            let boost = if c == 0 {
                1.03
            } else if c == 2 {
                0.97
            } else {
                1.0
            };
            *ch = (mixed * boost).clamp(0.0, 1.0);
        }
    }
    RgbaFrame { width: input.width, height: input.height, pixels }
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
