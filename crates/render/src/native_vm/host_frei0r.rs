//! Cross-platform Zero-JIT **Frei0r 1.x (`f0r_init` / `f0r_update` / `f0r_update2`)** C/C++ video
//! filter, generator, and transition DLL/SO/DYLIB host across Windows, macOS, Linux, iOS, Android, and WASM.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::crt::{GuestVm, NoopHostHandler};
use super::host_ae_prm::RgbaFrame;
use super::linker::{CompanionLibrary, discover_companions_from_path, link_and_init_all};
use super::mem::{PagedMemory, STACK_TOP};
use super::{BinaryFormat, GuestArch, GuestOs, Limits, PluginFormat, PluginHostError, Result, load_any_image};

pub const F0R_PLUGIN_TYPE_FILTER: i32 = 0;
pub const F0R_PLUGIN_TYPE_SOURCE: i32 = 1;
pub const F0R_PLUGIN_TYPE_MIXER2: i32 = 2;
pub const F0R_PLUGIN_TYPE_MIXER3: i32 = 3;

pub const F0R_COLOR_MODEL_BGRA8888: i32 = 0;
pub const F0R_COLOR_MODEL_RGBA8888: i32 = 1;
pub const F0R_COLOR_MODEL_PACKED32: i32 = 2;

pub const F0R_PARAM_BOOL: i32 = 0;
pub const F0R_PARAM_DOUBLE: i32 = 1;
pub const F0R_PARAM_COLOR: i32 = 2;
pub const F0R_PARAM_POSITION: i32 = 3;
pub const F0R_PARAM_STRING: i32 = 4;

/// Discovered Frei0r parameter descriptor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Frei0rParamSpec {
    pub index: usize,
    pub name: String,
    pub param_type: i32,
    pub explanation: String,
}

/// Discovered Frei0r binary plugin metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Frei0rPluginSummary {
    pub binary_format: BinaryFormat,
    pub arch: GuestArch,
    pub guest_os: GuestOs,
    pub name: String,
    pub author: String,
    pub explanation: String,
    pub plugin_type: i32,
    pub color_model: i32,
    pub major_version: i32,
    pub minor_version: i32,
    pub params: Vec<Frei0rParamSpec>,
}

/// Cross-platform Zero-JIT Frei0r C/C++ video filter & transition host.
#[derive(Clone)]
pub struct Frei0rHost {
    binary: Vec<u8>,
    companions: Vec<CompanionLibrary>,
    summary: Frei0rPluginSummary,
    limits: Limits,
}

impl Frei0rHost {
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

        let get_info_fn = resolve_sym(&info, "f0r_get_plugin_info")?;
        let mut vm = GuestVm::new(info.arch, info.os, mem, limits);
        link_and_init_all(&mut vm, &info, &companions, true)?;

        let mut cb = NoopHostHandler;
        if let Ok(init_fn) = resolve_sym(&info, "f0r_init") {
            let _ = vm.call_guest(init_fn, &[], &mut cb)?;
        }

        let info_struct = vm.mem.heap_alloc(64, true)?;
        let _ = vm.call_guest(get_info_fn, &[info_struct], &mut cb)?;

        let name = read_cstr_ptr(&vm.mem, info_struct)?;
        let author = read_cstr_ptr(&vm.mem, info_struct + 0x08)?;
        let plugin_type = vm.mem.read_i32(info_struct + 0x10)?;
        let color_model = vm.mem.read_i32(info_struct + 0x14)?;
        let major_version = vm.mem.read_i32(info_struct + 0x1C)?;
        let minor_version = vm.mem.read_i32(info_struct + 0x20)?;
        let num_params = vm.mem.read_i32(info_struct + 0x24)?.clamp(0, 64) as usize;
        let explanation = read_cstr_ptr(&vm.mem, info_struct + 0x28)?;

        let mut params = Vec::with_capacity(num_params);
        if num_params > 0
            && let Ok(get_param_fn) = resolve_sym(&info, "f0r_get_param_info")
        {
            let p_struct = vm.mem.heap_alloc(32, true)?;
            for idx in 0..num_params {
                vm.mem.write_bytes(p_struct, &[0u8; 32])?;
                let _ = vm.call_guest(get_param_fn, &[p_struct, idx as u64], &mut cb)?;
                let pname = read_cstr_ptr(&vm.mem, p_struct)?;
                let ptype = vm.mem.read_i32(p_struct + 0x08)?;
                let pexp = read_cstr_ptr(&vm.mem, p_struct + 0x10)?;
                params.push(Frei0rParamSpec {
                    index: idx,
                    name: if pname.is_empty() { format!("param_{idx}") } else { pname },
                    param_type: ptype,
                    explanation: pexp,
                });
            }
        }

        if let Ok(deinit_fn) = resolve_sym(&info, "f0r_deinit") {
            let _ = vm.call_guest(deinit_fn, &[], &mut cb);
        }

        Ok(Self {
            binary: bytes,
            companions,
            summary: Frei0rPluginSummary {
                binary_format: info.format,
                arch: info.arch,
                guest_os: info.os,
                name: if name.is_empty() { "Frei0r Effect".into() } else { name },
                author,
                explanation,
                plugin_type,
                color_model,
                major_version,
                minor_version,
                params,
            },
            limits,
        })
    }

    pub fn summary(&self) -> &Frei0rPluginSummary {
        &self.summary
    }

    pub fn companions(&self) -> &[CompanionLibrary] {
        &self.companions
    }

    pub fn plugin_format(&self) -> PluginFormat {
        PluginFormat::Frei0r
    }

    /// Returns a shallow clone configured with per-call VM execution `limits`.
    pub fn with_limits(&self, limits: Limits) -> Self {
        let mut copy = self.clone();
        copy.limits = limits;
        copy
    }

    /// Renders a single-input Frei0r filter or generator at `time_secs`.
    pub fn render_filter(&self, input: &RgbaFrame, time_secs: f64, param_values: &BTreeMap<String, f64>) -> Result<RgbaFrame> {
        self.render_internal(input, None, None, time_secs, param_values)
    }

    /// Renders a two-input Frei0r transition (`MIXER2`) blending `input_a` and `input_b` at `time_secs`.
    pub fn render_transition(&self, input_a: &RgbaFrame, input_b: &RgbaFrame, time_secs: f64, param_values: &BTreeMap<String, f64>) -> Result<RgbaFrame> {
        self.render_internal(input_a, Some(input_b), None, time_secs, param_values)
    }

    fn render_internal(
        &self,
        in1: &RgbaFrame,
        in2: Option<&RgbaFrame>,
        in3: Option<&RgbaFrame>,
        time_secs: f64,
        param_values: &BTreeMap<String, f64>,
    ) -> Result<RgbaFrame> {
        let w = in1.width.max(1);
        let h = in1.height.max(1);
        let mut mem = PagedMemory::new(self.limits.max_memory_bytes);
        let (info, _) = load_any_image(&self.binary, &mut mem)?;
        let construct_fn = resolve_sym(&info, "f0r_construct")?;
        let mut vm = GuestVm::new(info.arch, info.os, mem, self.limits);
        link_and_init_all(&mut vm, &info, &self.companions, true)?;

        let mut cb = NoopHostHandler;
        if let Ok(init_fn) = resolve_sym(&info, "f0r_init") {
            let _ = vm.call_guest(init_fn, &[], &mut cb)?;
        }

        let inst = vm.call_guest(construct_fn, &[u64::from(w), u64::from(h)], &mut cb)?;
        if inst == 0 {
            return Err(PluginHostError::Abi("f0r_construct returned NULL instance".into()));
        }

        apply_frei0r_params(&mut vm, &info, inst, &self.summary.params, param_values, &mut cb)?;

        let bgra = self.summary.color_model == F0R_COLOR_MODEL_BGRA8888;
        let in1_ptr = alloc_packed_frame(&mut vm, in1, w, h, bgra)?;
        let in2_ptr = match in2 {
            Some(f2) => alloc_packed_frame(&mut vm, f2, w, h, bgra)?,
            None => 0,
        };
        let in3_ptr = match in3 {
            Some(f3) => alloc_packed_frame(&mut vm, f3, w, h, bgra)?,
            None => 0,
        };
        let out_bytes = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        let out_ptr = vm.mem.heap_alloc(out_bytes.max(16), true)?;

        vm.reset_fuel(self.limits.instruction_budget);
        if in2.is_some()
            && let Ok(update2_fn) = resolve_sym(&info, "f0r_update2")
        {
            call_f0r_update2(&mut vm, update2_fn, inst, time_secs, in1_ptr, in2_ptr, in3_ptr, out_ptr, &mut cb)?;
        } else {
            let update_fn = resolve_sym(&info, "f0r_update")?;
            call_f0r_update(&mut vm, update_fn, inst, time_secs, in1_ptr, out_ptr, &mut cb)?;
        }

        let out_frame = read_packed_frame(&vm.mem, out_ptr, w, h, bgra)?;

        if let Ok(destruct_fn) = resolve_sym(&info, "f0r_destruct") {
            let _ = vm.call_guest(destruct_fn, &[inst], &mut cb);
        }
        if let Ok(deinit_fn) = resolve_sym(&info, "f0r_deinit") {
            let _ = vm.call_guest(deinit_fn, &[], &mut cb);
        }
        Ok(out_frame)
    }
}

fn apply_frei0r_params(
    vm: &mut GuestVm,
    info: &super::LoadedImageInfo,
    inst: u64,
    specs: &[Frei0rParamSpec],
    values: &BTreeMap<String, f64>,
    cb: &mut NoopHostHandler,
) -> Result<()> {
    let Ok(set_fn) = resolve_sym(info, "f0r_set_param_value") else {
        return Ok(());
    };
    let slot = vm.mem.heap_alloc(32, true)?;
    for spec in specs {
        let Some(&val) = values.get(&spec.name) else {
            continue;
        };
        vm.mem.write_bytes(slot, &[0u8; 32])?;
        match spec.param_type {
            F0R_PARAM_BOOL | F0R_PARAM_DOUBLE => {
                vm.mem.write_u64(slot, val.to_bits())?;
            }
            F0R_PARAM_COLOR => {
                let c = (val as f32).clamp(0.0, 1.0);
                vm.mem.write_u32(slot, c.to_bits())?;
                vm.mem.write_u32(slot + 4, c.to_bits())?;
                vm.mem.write_u32(slot + 8, c.to_bits())?;
            }
            F0R_PARAM_POSITION => {
                vm.mem.write_u64(slot, val.to_bits())?;
                vm.mem.write_u64(slot + 8, val.to_bits())?;
            }
            _ => continue,
        }
        let _ = vm.call_guest(set_fn, &[inst, slot, spec.index as u64], cb)?;
    }
    Ok(())
}

fn call_f0r_update(vm: &mut GuestVm, fn_addr: u64, inst: u64, time: f64, inframe: u64, outframe: u64, cb: &mut NoopHostHandler) -> Result<()> {
    // Signature: void f0r_update(f0r_instance_t instance, double time, const uint32_t* inframe, uint32_t* outframe)
    // Win64: RCX=inst, XMM1=time (RDX=bits), R8=inframe, R9=outframe
    // SysV x86_64: RDI=inst, XMM0=time, RSI=inframe, RDX=outframe
    // AAPCS64: X0=inst, D0=time, X1=inframe, X2=outframe
    let sp_base = STACK_TOP - 0x200;
    match vm.arch {
        GuestArch::X86_64 => {
            let args = if vm.os == GuestOs::Windows { [inst, time.to_bits(), inframe, outframe] } else { [inst, inframe, outframe, 0] };
            let mut cpu = super::x86_64::X64Cpu::new_call(vm.os, fn_addr, sp_base, &args, &mut vm.mem)?;
            if vm.os == GuestOs::Windows {
                cpu.xmm[1] = u128::from(time.to_bits());
            } else {
                cpu.xmm[0] = u128::from(time.to_bits());
            }
            let _ = cpu.run(vm, cb)?;
        }
        GuestArch::AArch64 => {
            let mut cpu = super::aarch64::Arm64Cpu::new_call(fn_addr, sp_base, &[inst, inframe, outframe], &mut vm.mem)?;
            cpu.v[0] = u128::from(time.to_bits());
            let _ = cpu.run(vm, cb)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn call_f0r_update2(vm: &mut GuestVm, fn_addr: u64, inst: u64, time: f64, in1: u64, in2: u64, in3: u64, outframe: u64, cb: &mut NoopHostHandler) -> Result<()> {
    // Signature: void f0r_update2(inst, double time, in1, in2, in3, outframe)
    let sp_base = STACK_TOP - 0x200;
    match vm.arch {
        GuestArch::X86_64 => {
            let args = if vm.os == GuestOs::Windows { [inst, time.to_bits(), in1, in2, in3, outframe] } else { [inst, in1, in2, in3, outframe, 0] };
            let mut cpu = super::x86_64::X64Cpu::new_call(vm.os, fn_addr, sp_base, &args, &mut vm.mem)?;
            if vm.os == GuestOs::Windows {
                cpu.xmm[1] = u128::from(time.to_bits());
            } else {
                cpu.xmm[0] = u128::from(time.to_bits());
            }
            let _ = cpu.run(vm, cb)?;
        }
        GuestArch::AArch64 => {
            let mut cpu = super::aarch64::Arm64Cpu::new_call(fn_addr, sp_base, &[inst, in1, in2, in3, outframe], &mut vm.mem)?;
            cpu.v[0] = u128::from(time.to_bits());
            let _ = cpu.run(vm, cb)?;
        }
    }
    Ok(())
}

fn alloc_packed_frame(vm: &mut GuestVm, frame: &RgbaFrame, w: u32, h: u32, bgra: bool) -> Result<u64> {
    let px_count = (w as usize).saturating_mul(h as usize);
    let mut raw = vec![0u8; px_count * 4];
    for i in 0..px_count {
        let base = i * 4;
        let px = frame.pixels.get(i).copied().unwrap_or([0.0, 0.0, 0.0, 1.0]);
        let r = (px[0].clamp(0.0, 1.0) * 255.0).round() as u8;
        let g = (px[1].clamp(0.0, 1.0) * 255.0).round() as u8;
        let b = (px[2].clamp(0.0, 1.0) * 255.0).round() as u8;
        let a = (px[3].clamp(0.0, 1.0) * 255.0).round() as u8;
        if bgra {
            raw[base] = b;
            raw[base + 1] = g;
            raw[base + 2] = r;
            raw[base + 3] = a;
        } else {
            raw[base] = r;
            raw[base + 1] = g;
            raw[base + 2] = b;
            raw[base + 3] = a;
        }
    }
    let ptr = vm.mem.heap_alloc(raw.len().max(16), false)?;
    vm.mem.write_bytes(ptr, &raw)?;
    Ok(ptr)
}

fn read_packed_frame(mem: &PagedMemory, ptr: u64, w: u32, h: u32, bgra: bool) -> Result<RgbaFrame> {
    let px_count = (w as usize).saturating_mul(h as usize);
    let raw = mem.read_vec(ptr, px_count * 4)?;
    let mut pixels = Vec::with_capacity(px_count);
    for i in 0..px_count {
        let base = i * 4;
        let (r, g, b, a) =
            if bgra { (raw[base + 2], raw[base + 1], raw[base], raw[base + 3]) } else { (raw[base], raw[base + 1], raw[base + 2], raw[base + 3]) };
        pixels.push([f32::from(r) / 255.0, f32::from(g) / 255.0, f32::from(b) / 255.0, f32::from(a) / 255.0]);
    }
    RgbaFrame::new(w, h, pixels)
}

fn resolve_sym(info: &super::LoadedImageInfo, name: &str) -> Result<u64> {
    info.exports
        .get(name)
        .or_else(|| info.exports.get(&format!("_{name}")))
        .copied()
        .ok_or_else(|| PluginHostError::MissingEntrypoint(format!("Frei0r symbol `{name}` not exported")))
}

fn read_cstr_ptr(mem: &PagedMemory, slot_addr: u64) -> Result<String> {
    let ptr = mem.read_u64(slot_addr)?;
    if ptr < 0x1000 {
        return Ok(String::new());
    }
    mem.read_cstring(ptr, 256)
}
