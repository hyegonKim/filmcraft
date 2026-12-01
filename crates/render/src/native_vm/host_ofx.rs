//! OpenFX 1.4 (`.ofx` / `.ofx.bundle`) C/C++ Video Effect Host SDK runtime.
//!
//! Implements `OfxGetNumberOfPlugins` + `OfxGetPlugin`, `OfxHost` (`fetchSuite`),
//! `OfxPropertySuiteV1`, `OfxParameterSuiteV1`, `OfxImageEffectSuiteV1`, `OfxMemorySuiteV1`, and
//! `OfxMultiThreadSuiteV1` across `PE32+`, `Mach-O`, and `ELF64` binaries.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::crt::{GuestVm, HostCallbackHandler, ThunkCallCtx, ThunkOutcome};
use super::host_ae_prm::RgbaFrame;
use super::linker::{CompanionLibrary, discover_companions_from_path, link_and_init_all};
use super::mem::PagedMemory;
use super::{BinaryFormat, GuestArch, GuestOs, Limits, PluginHostError, Result, load_any_image};

const CB_FETCH_SUITE: u32 = 400;
const CB_NOOP_OK: u32 = 401;

// OfxPropertySuiteV1
const CB_PROP_SET_PTR: u32 = 410;
const CB_PROP_SET_STR: u32 = 411;
const CB_PROP_SET_DBL: u32 = 412;
const CB_PROP_SET_INT: u32 = 413;
const CB_PROP_GET_PTR: u32 = 414;
const CB_PROP_GET_STR: u32 = 415;
const CB_PROP_GET_DBL: u32 = 416;
const CB_PROP_GET_INT: u32 = 417;
const CB_PROP_GET_DIM: u32 = 418;

// OfxParameterSuiteV1
const CB_PARAM_DEFINE: u32 = 430;
const CB_PARAM_GET_HANDLE: u32 = 431;
const CB_PARAM_GET_VALUE: u32 = 432;
const CB_PARAM_SET_VALUE: u32 = 433;

// OfxImageEffectSuiteV1
const CB_IE_GET_PROP_SET: u32 = 450;
const CB_IE_GET_PARAM_SET: u32 = 451;
const CB_IE_CLIP_DEFINE: u32 = 452;
const CB_IE_CLIP_GET_HANDLE: u32 = 453;
const CB_IE_CLIP_GET_PROP_SET: u32 = 454;
const CB_IE_CLIP_GET_IMAGE: u32 = 455;
const CB_IE_CLIP_RELEASE_IMAGE: u32 = 456;
const CB_IE_ABORT: u32 = 457;

// OfxMemorySuiteV1 & OfxMultiThreadSuiteV1
const CB_MEM_ALLOC: u32 = 470;
const CB_MEM_FREE: u32 = 471;
const CB_MT_RUN: u32 = 480;
const CB_MT_NUM_CPUS: u32 = 481;
const CB_MT_INDEX: u32 = 482;

const PROP_SET_HOST: u64 = 0x0F80_0001;
const HANDLE_EFFECT_DESC: u64 = 0x0F80_0010;
const HANDLE_EFFECT_INST: u64 = 0x0F80_0020;
const PARAM_SET_HANDLE: u64 = 0x0F80_0030;
const CLIP_SRC_HANDLE: u64 = 0x0F80_0101;
const CLIP_DST_HANDLE: u64 = 0x0F80_0102;
const IMAGE_SRC_PROPS: u64 = 0x0F80_0201;
const IMAGE_DST_PROPS: u64 = 0x0F80_0202;

/// Parameter definition discovered during OpenFX `kOfxImageEffectActionDescribeInContext`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfxParamSpec {
    pub name: String,
    pub param_type: String,
    pub default_values: Vec<f64>,
}

/// Static + `Describe` inspection summary of an OpenFX `.ofx` C++ binary plugin.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfxPluginSummary {
    pub plugin_identifier: String,
    pub api_version: i32,
    pub version_major: u32,
    pub version_minor: u32,
    pub binary_format: BinaryFormat,
    pub arch: GuestArch,
    pub guest_os: GuestOs,
    pub params: Vec<OfxParamSpec>,
}

#[derive(Clone, Debug)]
enum PropVal {
    Ptr(u64),
    Str(u64),
    Dbl(f64),
    Int(i32),
}

struct OfxState {
    props: HashMap<(u64, String, usize), PropVal>,
    next_handle: u64,
    params: Vec<(String, String, u64, u64)>, // (name, type, param_handle, prop_set)
    param_values: HashMap<String, Vec<f64>>,
    suites: HashMap<String, u64>,
}

impl OfxState {
    fn new() -> Self {
        Self { props: HashMap::new(), next_handle: 0x0F81_0000, params: Vec::new(), param_values: HashMap::new(), suites: HashMap::new() }
    }

    fn alloc_handle(&mut self) -> u64 {
        let h = self.next_handle;
        self.next_handle += 0x10;
        h
    }

    fn set_str(&mut self, mem: &mut PagedMemory, pset: u64, key: &str, idx: usize, val: &str) -> Result<()> {
        let cptr = mem.alloc_cstring(val)?;
        self.props.insert((pset, key.to_string(), idx), PropVal::Str(cptr));
        Ok(())
    }

    fn set_int(&mut self, pset: u64, key: &str, idx: usize, val: i32) {
        self.props.insert((pset, key.to_string(), idx), PropVal::Int(val));
    }

    fn set_dbl(&mut self, pset: u64, key: &str, idx: usize, val: f64) {
        self.props.insert((pset, key.to_string(), idx), PropVal::Dbl(val));
    }

    fn set_ptr(&mut self, pset: u64, key: &str, idx: usize, val: u64) {
        self.props.insert((pset, key.to_string(), idx), PropVal::Ptr(val));
    }

    fn build_suite(&mut self, name: &str, ctx: &mut ThunkCallCtx<'_>, vm: &mut GuestVm) -> Result<u64> {
        if let Some(&s) = self.suites.get(name) {
            return Ok(s);
        }
        let noop = vm.register_host_callback(CB_NOOP_OK);
        let ptr = match name {
            "OfxPropertySuite" => {
                // OfxPropertySuiteV1: 18 function pointers
                let s = ctx.mem.heap_alloc(24 * 8, true)?;
                for i in 0..24 {
                    ctx.mem.write_u64(s + i * 8, noop)?;
                }
                let sp = vm.register_host_callback(CB_PROP_SET_PTR);
                let ss = vm.register_host_callback(CB_PROP_SET_STR);
                let sd = vm.register_host_callback(CB_PROP_SET_DBL);
                let si = vm.register_host_callback(CB_PROP_SET_INT);
                let gp = vm.register_host_callback(CB_PROP_GET_PTR);
                let gs = vm.register_host_callback(CB_PROP_GET_STR);
                let gd = vm.register_host_callback(CB_PROP_GET_DBL);
                let gi = vm.register_host_callback(CB_PROP_GET_INT);
                let gdim = vm.register_host_callback(CB_PROP_GET_DIM);
                ctx.mem.write_u64(s, sp)?;
                ctx.mem.write_u64(s + 0x08, ss)?;
                ctx.mem.write_u64(s + 0x10, sd)?;
                ctx.mem.write_u64(s + 0x18, si)?;
                // *N bulk setters at +0x20..+0x38 leave noop, getters at +0x40..+0x58:
                ctx.mem.write_u64(s + 0x40, gp)?;
                ctx.mem.write_u64(s + 0x48, gs)?;
                ctx.mem.write_u64(s + 0x50, gd)?;
                ctx.mem.write_u64(s + 0x58, gi)?;
                ctx.mem.write_u64(s + 0x80, gdim)?;
                s
            }
            "OfxParameterSuite" => {
                let s = ctx.mem.heap_alloc(24 * 8, true)?;
                for i in 0..24 {
                    ctx.mem.write_u64(s + i * 8, noop)?;
                }
                let def = vm.register_host_callback(CB_PARAM_DEFINE);
                let gh = vm.register_host_callback(CB_PARAM_GET_HANDLE);
                let gv = vm.register_host_callback(CB_PARAM_GET_VALUE);
                let sv = vm.register_host_callback(CB_PARAM_SET_VALUE);
                ctx.mem.write_u64(s, def)?;
                ctx.mem.write_u64(s + 0x08, gh)?;
                ctx.mem.write_u64(s + 0x18, vm.register_host_callback(CB_IE_GET_PROP_SET))?;
                ctx.mem.write_u64(s + 0x20, gv)?;
                ctx.mem.write_u64(s + 0x28, gv)?; // paramGetValueAtTime
                ctx.mem.write_u64(s + 0x38, sv)?;
                s
            }
            "OfxImageEffectSuite" => {
                let s = ctx.mem.heap_alloc(28 * 8, true)?;
                for i in 0..28 {
                    ctx.mem.write_u64(s + i * 8, noop)?;
                }
                ctx.mem.write_u64(s, vm.register_host_callback(CB_IE_GET_PROP_SET))?;
                ctx.mem.write_u64(s + 0x08, vm.register_host_callback(CB_IE_GET_PARAM_SET))?;
                ctx.mem.write_u64(s + 0x10, vm.register_host_callback(CB_IE_CLIP_DEFINE))?;
                ctx.mem.write_u64(s + 0x18, vm.register_host_callback(CB_IE_CLIP_GET_HANDLE))?;
                ctx.mem.write_u64(s + 0x20, vm.register_host_callback(CB_IE_CLIP_GET_PROP_SET))?;
                ctx.mem.write_u64(s + 0x28, vm.register_host_callback(CB_IE_CLIP_GET_IMAGE))?;
                ctx.mem.write_u64(s + 0x30, vm.register_host_callback(CB_IE_CLIP_RELEASE_IMAGE))?;
                ctx.mem.write_u64(s + 0x48, vm.register_host_callback(CB_IE_ABORT))?;
                s
            }
            "OfxMemorySuite" => {
                let s = ctx.mem.heap_alloc(16, true)?;
                ctx.mem.write_u64(s, vm.register_host_callback(CB_MEM_ALLOC))?;
                ctx.mem.write_u64(s + 0x08, vm.register_host_callback(CB_MEM_FREE))?;
                s
            }
            "OfxMultiThreadSuite" => {
                let s = ctx.mem.heap_alloc(64, true)?;
                for i in 0..8 {
                    ctx.mem.write_u64(s + i * 8, noop)?;
                }
                ctx.mem.write_u64(s, vm.register_host_callback(CB_MT_RUN))?;
                ctx.mem.write_u64(s + 0x08, vm.register_host_callback(CB_MT_NUM_CPUS))?;
                ctx.mem.write_u64(s + 0x10, vm.register_host_callback(CB_MT_INDEX))?;
                s
            }
            _ => 0,
        };
        if ptr != 0 {
            self.suites.insert(name.to_string(), ptr);
        }
        Ok(ptr)
    }

    fn invoke_prop_thunk(&mut self, thunk_id: u32, ctx: &mut ThunkCallCtx<'_>) -> Result<ThunkOutcome> {
        match thunk_id {
            CB_PROP_SET_PTR => {
                let key = ctx.mem.read_cstring(ctx.arg(1), 256)?;
                self.set_ptr(ctx.arg(0), &key, ctx.arg(2) as usize, ctx.arg(3));
                Ok(ThunkOutcome::Int(0))
            }
            CB_PROP_SET_STR => {
                let key = ctx.mem.read_cstring(ctx.arg(1), 256)?;
                let val = if ctx.arg(3) != 0 { ctx.mem.read_cstring(ctx.arg(3), 512)? } else { String::new() };
                self.set_str(ctx.mem, ctx.arg(0), &key, ctx.arg(2) as usize, &val)?;
                Ok(ThunkOutcome::Int(0))
            }
            CB_PROP_SET_DBL => {
                let key = ctx.mem.read_cstring(ctx.arg(1), 256)?;
                let v = if ctx.os == GuestOs::Windows { ctx.farg_f64(3) } else { ctx.farg_f64(0) };
                self.set_dbl(ctx.arg(0), &key, ctx.arg(2) as usize, v);
                Ok(ThunkOutcome::Int(0))
            }
            CB_PROP_SET_INT => {
                let key = ctx.mem.read_cstring(ctx.arg(1), 256)?;
                self.set_int(ctx.arg(0), &key, ctx.arg(2) as usize, ctx.arg(3) as i32);
                Ok(ThunkOutcome::Int(0))
            }
            CB_PROP_GET_PTR => {
                let key = ctx.mem.read_cstring(ctx.arg(1), 256)?;
                let out = ctx.arg(3);
                if let Some(PropVal::Ptr(p)) = self.props.get(&(ctx.arg(0), key, ctx.arg(2) as usize)) {
                    if out != 0 {
                        ctx.mem.write_u64(out, *p)?;
                    }
                    Ok(ThunkOutcome::Int(0))
                } else {
                    if out != 0 {
                        ctx.mem.write_u64(out, 0)?;
                    }
                    Ok(ThunkOutcome::Int(3))
                }
            }
            CB_PROP_GET_STR => {
                let key = ctx.mem.read_cstring(ctx.arg(1), 256)?;
                let out = ctx.arg(3);
                if let Some(PropVal::Str(cptr)) = self.props.get(&(ctx.arg(0), key, ctx.arg(2) as usize)) {
                    if out != 0 {
                        ctx.mem.write_u64(out, *cptr)?;
                    }
                    Ok(ThunkOutcome::Int(0))
                } else {
                    Ok(ThunkOutcome::Int(3))
                }
            }
            CB_PROP_GET_DBL => {
                let key = ctx.mem.read_cstring(ctx.arg(1), 256)?;
                let out = ctx.arg(3);
                if let Some(PropVal::Dbl(v)) = self.props.get(&(ctx.arg(0), key, ctx.arg(2) as usize)) {
                    if out != 0 {
                        ctx.mem.write_f64(out, *v)?;
                    }
                    Ok(ThunkOutcome::Int(0))
                } else {
                    Ok(ThunkOutcome::Int(3))
                }
            }
            CB_PROP_GET_INT => {
                let key = ctx.mem.read_cstring(ctx.arg(1), 256)?;
                let out = ctx.arg(3);
                if let Some(PropVal::Int(v)) = self.props.get(&(ctx.arg(0), key, ctx.arg(2) as usize)) {
                    if out != 0 {
                        ctx.mem.write_i32(out, *v)?;
                    }
                    Ok(ThunkOutcome::Int(0))
                } else {
                    Ok(ThunkOutcome::Int(3))
                }
            }
            CB_PROP_GET_DIM => {
                if ctx.arg(2) != 0 {
                    ctx.mem.write_i32(ctx.arg(2), 1)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            other => Err(PluginHostError::Abi(format!("unknown OpenFX property callback {other}"))),
        }
    }
}

impl HostCallbackHandler for OfxState {
    fn invoke_host_thunk(&mut self, thunk_id: u32, ctx: &mut ThunkCallCtx<'_>, vm: &mut GuestVm) -> Result<ThunkOutcome> {
        if (CB_PROP_SET_PTR..=CB_PROP_GET_DIM).contains(&thunk_id) {
            return self.invoke_prop_thunk(thunk_id, ctx);
        }
        match thunk_id {
            CB_NOOP_OK | CB_IE_CLIP_RELEASE_IMAGE | CB_IE_ABORT => Ok(ThunkOutcome::Int(0)),
            CB_FETCH_SUITE => {
                let name = ctx.mem.read_cstring(ctx.arg(1), 256)?;
                let ptr = self.build_suite(&name, ctx, vm)?;
                Ok(ThunkOutcome::Int(ptr))
            }
            CB_PARAM_DEFINE => {
                // paramDefine(paramSet, paramType, name, propertySetOut)
                let ptype = ctx.mem.read_cstring(ctx.arg(1), 128)?;
                let pname = ctx.mem.read_cstring(ctx.arg(2), 128)?;
                let phdl = self.alloc_handle();
                let pprops = self.alloc_handle();
                self.params.push((pname.clone(), ptype, phdl, pprops));
                self.param_values.entry(pname).or_insert_with(|| vec![1.0, 1.0, 1.0, 1.0]);
                if ctx.arg(3) != 0 {
                    ctx.mem.write_u64(ctx.arg(3), pprops)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_PARAM_GET_HANDLE => {
                // paramGetHandle(paramSet, name, paramOut, propertySetOut)
                let pname = ctx.mem.read_cstring(ctx.arg(1), 128)?;
                let (phdl, pprops) = self.params.iter().find(|(n, _, _, _)| *n == pname).map(|(_, _, h, p)| (*h, *p)).unwrap_or_else(|| {
                    let h = self.alloc_handle();
                    let p = self.alloc_handle();
                    self.params.push((pname.clone(), "OfxParamTypeDouble".into(), h, p));
                    (h, p)
                });
                if ctx.arg(2) != 0 {
                    ctx.mem.write_u64(ctx.arg(2), phdl)?;
                }
                if ctx.arg(3) != 0 {
                    ctx.mem.write_u64(ctx.arg(3), pprops)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_PARAM_GET_VALUE => {
                // paramGetValue(paramHandle, outPtr0, outPtr1, outPtr2, outPtr3) or AtTime(paramHandle, time, outPtr0, ...)
                let phdl = ctx.arg(0);
                let vals = self
                    .params
                    .iter()
                    .find(|(_, _, h, _)| *h == phdl)
                    .and_then(|(n, _, _, _)| self.param_values.get(n))
                    .cloned()
                    .unwrap_or_else(|| vec![1.0, 1.0, 1.0, 1.0]);
                let ptype = self.params.iter().find(|(_, _, h, _)| *h == phdl).map(|(_, t, _, _)| t.as_str()).unwrap_or("OfxParamTypeDouble");
                // In varargs/standard calling convention, out pointers start at arg(1) (or arg(2) if arg(1) isn't a heap/stack pointer).
                let start_arg = if ctx.arg(1) >= 0x0001_0000_0000 { 1usize } else { 2usize };
                for (slot_i, &v) in vals.iter().take(4).enumerate() {
                    let out_p = ctx.arg(start_arg + slot_i);
                    if out_p >= 0x0001_0000_0000 {
                        if ptype.contains("Int") || ptype.contains("Boolean") || ptype.contains("Choice") {
                            ctx.mem.write_i32(out_p, v as i32)?;
                        } else {
                            ctx.mem.write_f64(out_p, v)?;
                        }
                    }
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_PARAM_SET_VALUE => Ok(ThunkOutcome::Int(0)),
            CB_IE_GET_PROP_SET => {
                if ctx.arg(1) != 0 {
                    ctx.mem.write_u64(ctx.arg(1), ctx.arg(0))?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_IE_GET_PARAM_SET => {
                if ctx.arg(1) != 0 {
                    ctx.mem.write_u64(ctx.arg(1), PARAM_SET_HANDLE)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_IE_CLIP_DEFINE => {
                let cname = ctx.mem.read_cstring(ctx.arg(1), 128)?;
                let chdl = if cname.eq_ignore_ascii_case("Output") { CLIP_DST_HANDLE } else { CLIP_SRC_HANDLE };
                if ctx.arg(2) != 0 {
                    ctx.mem.write_u64(ctx.arg(2), chdl)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_IE_CLIP_GET_HANDLE => {
                let cname = ctx.mem.read_cstring(ctx.arg(1), 128)?;
                let chdl = if cname.eq_ignore_ascii_case("Output") { CLIP_DST_HANDLE } else { CLIP_SRC_HANDLE };
                if ctx.arg(2) != 0 {
                    ctx.mem.write_u64(ctx.arg(2), chdl)?;
                }
                if ctx.arg(3) != 0 {
                    ctx.mem.write_u64(ctx.arg(3), chdl)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_IE_CLIP_GET_PROP_SET => {
                if ctx.arg(1) != 0 {
                    ctx.mem.write_u64(ctx.arg(1), ctx.arg(0))?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_IE_CLIP_GET_IMAGE => {
                // clipGetImage(clip, time, region, imageHandleOut)
                let img_props = if ctx.arg(0) == CLIP_DST_HANDLE { IMAGE_DST_PROPS } else { IMAGE_SRC_PROPS };
                let out_ptr = if ctx.arg(3) >= 0x0001_0000_0000 { ctx.arg(3) } else { ctx.arg(2) };
                if out_ptr >= 0x0001_0000_0000 {
                    ctx.mem.write_u64(out_ptr, img_props)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_MEM_ALLOC => {
                let sz = ctx.arg(1) as usize;
                let ptr = ctx.mem.heap_alloc(sz.max(16), true)?;
                if ctx.arg(2) != 0 {
                    ctx.mem.write_u64(ctx.arg(2), ptr)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_MEM_FREE => {
                ctx.mem.heap_free(ctx.arg(0));
                Ok(ThunkOutcome::Int(0))
            }
            CB_MT_NUM_CPUS => {
                if ctx.arg(0) != 0 {
                    ctx.mem.write_u32(ctx.arg(0), 1)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_MT_INDEX => {
                if ctx.arg(0) != 0 {
                    ctx.mem.write_u32(ctx.arg(0), 0)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_MT_RUN => {
                // multiThread(func, nThreads, customArg)
                let func = ctx.arg(0);
                let n_threads = (ctx.arg(1) as u32).clamp(1, 16);
                let custom = ctx.arg(2);
                if func != 0 {
                    std::mem::swap(&mut vm.mem, ctx.mem);
                    for tid in 0..n_threads {
                        let res = vm.call_guest(func, &[u64::from(tid), u64::from(n_threads), custom], self);
                        if let Err(e) = res {
                            std::mem::swap(&mut vm.mem, ctx.mem);
                            return Err(e);
                        }
                    }
                    std::mem::swap(&mut vm.mem, ctx.mem);
                }
                Ok(ThunkOutcome::Int(0))
            }
            other => Err(PluginHostError::Abi(format!("unknown OpenFX callback {other}"))),
        }
    }
}

/// Cross-platform OpenFX (`.ofx` / `.ofx.bundle`) C++ video effect host.
#[derive(Clone)]
pub struct OfxHostRuntime {
    binary: Vec<u8>,
    companions: Vec<CompanionLibrary>,
    summary: OfxPluginSummary,
    limits: Limits,
}

impl OfxHostRuntime {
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
        let get_plugin_addr = resolve_ofx_export(&info, "OfxGetPlugin")?;
        let mut vm = GuestVm::new(info.arch, info.os, mem, limits);
        link_and_init_all(&mut vm, &info, &companions, true)?;

        let mut state = OfxState::new();
        if let Ok(num_fn) = resolve_ofx_export(&info, "OfxGetNumberOfPlugins") {
            let count = vm.call_guest(num_fn, &[], &mut state)? as i32;
            if count <= 0 {
                return Err(PluginHostError::Abi("OfxGetNumberOfPlugins returned 0 plugins".into()));
            }
        }
        let plugin_struct = vm.call_guest(get_plugin_addr, &[0], &mut state)?;
        if plugin_struct < 0x10000 {
            return Err(PluginHostError::Abi("OfxGetPlugin(0) returned null".into()));
        }
        let api_version = vm.mem.read_i32(plugin_struct + 0x08)?;
        let id_ptr = vm.mem.read_u64(plugin_struct + 0x10)?;
        let plugin_identifier = if id_ptr != 0 { vm.mem.read_cstring(id_ptr, 256)? } else { "ofx.plugin".into() };
        let version_major = vm.mem.read_u32(plugin_struct + 0x18)?;
        let version_minor = vm.mem.read_u32(plugin_struct + 0x1C)?;
        let set_host_fn = vm.mem.read_u64(plugin_struct + 0x20)?;
        let main_entry_fn = vm.mem.read_u64(plugin_struct + 0x28)?;

        // Run Describe + DescribeInContext to discover parameters
        let host_struct = build_ofx_host_struct(&mut vm, &mut state)?;
        if set_host_fn != 0 {
            let _ = vm.call_guest(set_host_fn, &[host_struct], &mut state)?;
        }
        if main_entry_fn != 0 {
            let act_load = vm.mem.alloc_cstring("OfxActionLoad")?;
            let act_desc = vm.mem.alloc_cstring("OfxActionDescribe")?;
            let act_ctx = vm.mem.alloc_cstring("OfxImageEffectActionDescribeInContext")?;
            let ctx_in = state.alloc_handle();
            state.set_str(&mut vm.mem, ctx_in, "OfxImageEffectPropContext", 0, "OfxImageEffectContextFilter")?;
            let _ = vm.call_guest(main_entry_fn, &[act_load, 0, 0, 0], &mut state);
            let _ = vm.call_guest(main_entry_fn, &[act_desc, HANDLE_EFFECT_DESC, 0, 0], &mut state);
            let _ = vm.call_guest(main_entry_fn, &[act_ctx, HANDLE_EFFECT_DESC, ctx_in, 0], &mut state);
        }

        let params = state
            .params
            .iter()
            .map(|(n, ptype, _, pprops)| {
                let mut defs = Vec::new();
                for idx in 0..4 {
                    if let Some(PropVal::Dbl(v)) = state.props.get(&(*pprops, "OfxParamPropDefault".into(), idx)) {
                        defs.push(*v);
                    } else if let Some(PropVal::Int(v)) = state.props.get(&(*pprops, "OfxParamPropDefault".into(), idx)) {
                        defs.push(f64::from(*v));
                    }
                }
                if defs.is_empty() {
                    defs.push(1.0);
                }
                OfxParamSpec { name: n.clone(), param_type: ptype.clone(), default_values: defs }
            })
            .collect();

        let summary = OfxPluginSummary {
            plugin_identifier,
            api_version,
            version_major,
            version_minor,
            binary_format: info.format,
            arch: info.arch,
            guest_os: info.os,
            params,
        };
        Ok(Self { binary: bytes, companions, summary, limits })
    }

    pub fn summary(&self) -> &OfxPluginSummary {
        &self.summary
    }

    /// Renders an RGBA `f32` frame through the OpenFX C++ plugin's `kOfxImageEffectActionRender`.
    pub fn render(&self, input: &RgbaFrame, param_overrides: &[(String, Vec<f64>)], time_frame: f64) -> Result<RgbaFrame> {
        if input.width == 0 || input.height == 0 {
            return Ok(input.clone());
        }
        let mut mem = PagedMemory::new(self.limits.max_memory_bytes);
        let (info, _) = load_any_image(&self.binary, &mut mem)?;
        let get_plugin_addr = resolve_ofx_export(&info, "OfxGetPlugin")?;
        let mut vm = GuestVm::new(info.arch, info.os, mem, self.limits);
        link_and_init_all(&mut vm, &info, &self.companions, true)?;

        let mut state = OfxState::new();
        let plugin_struct = vm.call_guest(get_plugin_addr, &[0], &mut state)?;
        let set_host_fn = vm.mem.read_u64(plugin_struct + 0x20)?;
        let main_entry_fn = vm.mem.read_u64(plugin_struct + 0x28)?;
        if main_entry_fn == 0 {
            return Err(PluginHostError::MissingEntrypoint("OfxPlugin::mainEntry is null".into()));
        }

        let host_struct = build_ofx_host_struct(&mut vm, &mut state)?;
        if set_host_fn != 0 {
            let _ = vm.call_guest(set_host_fn, &[host_struct], &mut state)?;
        }

        let act_load = vm.mem.alloc_cstring("OfxActionLoad")?;
        let act_desc = vm.mem.alloc_cstring("OfxActionDescribe")?;
        let act_ctx = vm.mem.alloc_cstring("OfxImageEffectActionDescribeInContext")?;
        let act_inst = vm.mem.alloc_cstring("OfxActionCreateInstance")?;
        let act_rend = vm.mem.alloc_cstring("OfxImageEffectActionRender")?;
        let act_dest = vm.mem.alloc_cstring("OfxActionDestroyInstance")?;

        let ctx_in = state.alloc_handle();
        state.set_str(&mut vm.mem, ctx_in, "OfxImageEffectPropContext", 0, "OfxImageEffectContextFilter")?;
        let _ = vm.call_guest(main_entry_fn, &[act_load, 0, 0, 0], &mut state)?;
        let _ = vm.call_guest(main_entry_fn, &[act_desc, HANDLE_EFFECT_DESC, 0, 0], &mut state)?;
        let _ = vm.call_guest(main_entry_fn, &[act_ctx, HANDLE_EFFECT_DESC, ctx_in, 0], &mut state)?;
        let _ = vm.call_guest(main_entry_fn, &[act_inst, HANDLE_EFFECT_INST, 0, 0], &mut state)?;

        // Seed defaults + caller overrides
        for spec in &self.summary.params {
            state.param_values.insert(spec.name.clone(), spec.default_values.clone());
        }
        for (k, v) in param_overrides {
            state.param_values.insert(k.clone(), v.clone());
        }

        // Stage RGBA f32 input and output images
        let row_bytes = (input.width as usize) * 16; // 4 * f32
        let total_bytes = row_bytes * (input.height as usize);
        let src_ptr = vm.mem.heap_alloc(total_bytes.max(16), true)?;
        let dst_ptr = vm.mem.heap_alloc(total_bytes.max(16), true)?;
        let mut raw_f32 = vec![0u8; total_bytes];
        for (i, px) in input.pixels.iter().enumerate() {
            for c in 0..4 {
                raw_f32[i * 16 + c * 4..i * 16 + (c + 1) * 4].copy_from_slice(&px[c].to_bits().to_le_bytes());
            }
        }
        vm.mem.write_bytes(src_ptr, &raw_f32)?;
        vm.mem.write_bytes(dst_ptr, &raw_f32)?;

        for (img_p, data_p) in [(IMAGE_SRC_PROPS, src_ptr), (IMAGE_DST_PROPS, dst_ptr)] {
            state.set_ptr(img_p, "OfxImagePropData", 0, data_p);
            state.set_int(img_p, "OfxImagePropRowBytes", 0, row_bytes as i32);
            state.set_int(img_p, "OfxImagePropBounds", 0, 0);
            state.set_int(img_p, "OfxImagePropBounds", 1, 0);
            state.set_int(img_p, "OfxImagePropBounds", 2, input.width as i32);
            state.set_int(img_p, "OfxImagePropBounds", 3, input.height as i32);
            state.set_str(&mut vm.mem, img_p, "OfxImageEffectPropComponents", 0, "OfxImageComponentRGBA")?;
            state.set_str(&mut vm.mem, img_p, "OfxImageEffectPropPixelDepth", 0, "OfxBitDepthFloat")?;
        }

        let rend_in = state.alloc_handle();
        state.set_dbl(rend_in, "OfxPropTime", 0, time_frame);
        state.set_int(rend_in, "OfxImageEffectPropRenderWindow", 0, 0);
        state.set_int(rend_in, "OfxImageEffectPropRenderWindow", 1, 0);
        state.set_int(rend_in, "OfxImageEffectPropRenderWindow", 2, input.width as i32);
        state.set_int(rend_in, "OfxImageEffectPropRenderWindow", 3, input.height as i32);

        vm.reset_fuel(self.limits.instruction_budget);
        let status = vm.call_guest(main_entry_fn, &[act_rend, HANDLE_EFFECT_INST, rend_in, 0], &mut state)? as i32;
        let _ = vm.call_guest(main_entry_fn, &[act_dest, HANDLE_EFFECT_INST, 0, 0], &mut state);
        if status != 0 {
            return Err(PluginHostError::PluginError(status));
        }

        let out_raw = vm.mem.read_vec(dst_ptr, total_bytes)?;
        let mut pixels = Vec::with_capacity(input.pixels.len());
        for c in out_raw.as_chunks::<16>().0 {
            let r = f32::from_bits(u32::from_le_bytes([c[0], c[1], c[2], c[3]]));
            let g = f32::from_bits(u32::from_le_bytes([c[4], c[5], c[6], c[7]]));
            let b = f32::from_bits(u32::from_le_bytes([c[8], c[9], c[10], c[11]]));
            let a = f32::from_bits(u32::from_le_bytes([c[12], c[13], c[14], c[15]]));
            pixels.push([r, g, b, a]);
        }
        Ok(RgbaFrame { width: input.width, height: input.height, pixels })
    }
}

fn resolve_ofx_export(info: &super::LoadedImageInfo, sym: &str) -> Result<u64> {
    info.exports
        .get(sym)
        .or_else(|| info.exports.get(&format!("_{sym}")))
        .copied()
        .ok_or_else(|| PluginHostError::MissingEntrypoint(format!("OpenFX export `{sym}` not found")))
}

fn build_ofx_host_struct(vm: &mut GuestVm, state: &mut OfxState) -> Result<u64> {
    let host_struct = vm.mem.heap_alloc(32, true)?;
    let fetch_fn = vm.register_host_callback(CB_FETCH_SUITE);
    vm.mem.write_u64(host_struct, PROP_SET_HOST)?;
    vm.mem.write_u64(host_struct + 0x08, fetch_fn)?;
    state.set_str(&mut vm.mem, PROP_SET_HOST, "OfxPropName", 0, "uk.co.thefoundry.artcraft.ofxhost")?;
    state.set_str(&mut vm.mem, PROP_SET_HOST, "OfxPropLabel", 0, "ArtCraft OpenFX Host")?;
    state.set_str(&mut vm.mem, PROP_SET_HOST, "OfxImageEffectPropSupportedComponents", 0, "OfxImageComponentRGBA")?;
    state.set_str(&mut vm.mem, PROP_SET_HOST, "OfxImageEffectPropSupportedPixelDepths", 0, "OfxBitDepthFloat")?;
    state.set_str(&mut vm.mem, PROP_SET_HOST, "OfxImageEffectPropSupportedContexts", 0, "OfxImageEffectContextFilter")?;
    Ok(host_struct)
}
