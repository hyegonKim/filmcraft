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
            return Ok(Self { binary: bytes, summary, companions, limits });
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
                binary: bytes,
                companions,
                limits,
            });
        }

        if is_movavi_module(&info, &bytes) {
            let summary = inspect_movavi_module(&info, &bytes, file_hint, companion_names);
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

    /// Executes a registered 64-bit **VapourSynth R4 (`VSAPI` v4)** filter function (`filter_name` or
    /// the first registered filter if `None`) on `input` at `frame_num` inside the Zero-JIT pure-Rust VM!
    pub fn render_filter(&self, filter_name: Option<&str>, input: &RgbaFrame, frame_num: i32, params: &BTreeMap<String, f64>) -> Result<RgbaFrame> {
        let w = input.width.max(1);
        let h = input.height.max(1);
        let mut mem = PagedMemory::new(self.limits.max_memory_bytes);
        let (info, _) = load_any_image(&self.binary, &mut mem)?;
        let vs_entry = info
            .exports
            .get("VapourSynthPluginInit2")
            .or_else(|| info.exports.get("_VapourSynthPluginInit2"))
            .copied()
            .ok_or_else(|| PluginHostError::MissingEntrypoint("VapourSynthPluginInit2 required for VapourSynth frame execution".into()))?;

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
