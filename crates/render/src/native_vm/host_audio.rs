//! Cross-platform C/C++ Audio Plug-in DLL Host for **CLAP (`.clap`)**, **VST3 (`.vst3`)**,
//! **LADSPA (`ladspa_descriptor`)**, and **Adobe Audition (`.amio`)** binaries across Windows,
//! macOS, Linux, iOS, Android, and WASM.

use serde::{Deserialize, Serialize};

use super::crt::{GuestVm, HostCallbackHandler, NoopHostHandler, ThunkCallCtx, ThunkOutcome};
use super::linker::{CompanionLibrary, discover_companions_from_path, link_and_init_all};
use super::mem::PagedMemory;
use super::{BinaryFormat, GuestArch, GuestOs, Limits, PluginFormat, PluginHostError, Result, load_any_image};

const CB_NOOP_ZERO: u32 = 500;
const CB_COM_ADDREF_RELEASE: u32 = 501;

/// Summary of a compiled C/C++ `.clap`, `.vst3`, or `.amio` audio plugin binary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDllSummary {
    pub plugin_format: PluginFormat,
    pub binary_format: BinaryFormat,
    pub arch: GuestArch,
    pub guest_os: GuestOs,
    pub plugin_id: String,
    pub name: String,
    pub vendor: String,
    pub version: String,
    pub entrypoint_symbol: String,
}

struct AudioHostCallbacks;
impl HostCallbackHandler for AudioHostCallbacks {
    fn invoke_host_thunk(&mut self, thunk_id: u32, _ctx: &mut ThunkCallCtx<'_>, _vm: &mut GuestVm) -> Result<ThunkOutcome> {
        match thunk_id {
            CB_NOOP_ZERO => Ok(ThunkOutcome::Int(0)),
            CB_COM_ADDREF_RELEASE => Ok(ThunkOutcome::Int(1)),
            other => Err(PluginHostError::Abi(format!("unknown audio host callback {other}"))),
        }
    }
}

/// Cross-platform Zero-JIT C/C++ Audio DLL host supporting `.clap`, `.vst3`, and `.amio` binaries.
#[derive(Clone)]
pub struct AudioDllHost {
    binary: Vec<u8>,
    companions: Vec<CompanionLibrary>,
    summary: AudioDllSummary,
    limits: Limits,
}

impl AudioDllHost {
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

        let effective_hint = Some(pkg.primary_name.as_str()).filter(|n| *n != "plugin.bin").or(file_hint);
        let fmt = detect_audio_format(&info, &bytes, effective_hint)?;
        let summary = match fmt {
            PluginFormat::ClapAudio => probe_clap(&bytes, &info, &companions, limits)?,
            PluginFormat::Vst3Audio => probe_vst3(&bytes, &info, &companions, limits)?,
            PluginFormat::LadspaAudio => probe_ladspa(&bytes, &info, &companions, limits)?,
            PluginFormat::AuditionAmio => probe_amio(&info, effective_hint)?,
            PluginFormat::MovaviModule => probe_movavi_audio(&info, &bytes, effective_hint),
            other => return Err(PluginHostError::Abi(format!("unsupported audio plugin format {other:?}"))),
        };
        Ok(Self { binary: bytes, companions, summary, limits })
    }

    pub fn summary(&self) -> &AudioDllSummary {
        &self.summary
    }

    pub fn companions(&self) -> &[CompanionLibrary] {
        &self.companions
    }

    /// Processes planar `f32` audio channels (`[channel][frame]`) through the `.clap`, `.vst3`,
    /// `LADSPA`, `.amio`, or cross-platform `MovaviModule` DSP processor!
    pub fn process_f32(&self, inputs: &[Vec<f32>], sample_rate: f64) -> Result<Vec<Vec<f32>>> {
        if inputs.is_empty() || inputs[0].is_empty() {
            return Ok(inputs.to_vec());
        }
        match self.summary.plugin_format {
            PluginFormat::ClapAudio => self.process_clap_f32(inputs, sample_rate),
            PluginFormat::Vst3Audio => self.process_vst3_f32(inputs, sample_rate),
            PluginFormat::LadspaAudio => self.process_ladspa_f32(inputs, sample_rate),
            PluginFormat::AuditionAmio => self.process_amio_f32(inputs),
            PluginFormat::MovaviModule => Ok(process_movavi_audio_f32(inputs, sample_rate)),
            other => Err(PluginHostError::Abi(format!("{other:?} does not process realtime audio blocks"))),
        }
    }

    fn process_clap_f32(&self, inputs: &[Vec<f32>], sample_rate: f64) -> Result<Vec<Vec<f32>>> {
        let frames = inputs[0].len();
        let channels = inputs.len().clamp(1, 8);
        let mut mem = PagedMemory::new(self.limits.max_memory_bytes);
        let (info, _) = load_any_image(&self.binary, &mut mem)?;
        let entry_addr = resolve_sym(&info, "clap_entry")?;
        let mut vm = GuestVm::new(info.arch, info.os, mem, self.limits);
        link_and_init_all(&mut vm, &info, &self.companions, true)?;

        let mut cb = AudioHostCallbacks;
        let init_fn = vm.mem.read_u64(entry_addr + 0x10)?;
        let deinit_fn = vm.mem.read_u64(entry_addr + 0x18)?;
        let get_factory_fn = vm.mem.read_u64(entry_addr + 0x20)?;
        let empty_path = vm.mem.alloc_cstring("")?;
        if init_fn != 0 {
            let _ = vm.call_guest(init_fn, &[empty_path], &mut cb)?;
        }
        let fac_id = vm.mem.alloc_cstring("clap.plugin-factory")?;
        let factory = vm.call_guest(get_factory_fn, &[fac_id], &mut cb)?;
        if factory < 0x10000 {
            return Err(PluginHostError::Abi("clap_entry.get_factory returned null".into()));
        }
        let get_desc_fn = vm.mem.read_u64(factory + 0x08)?;
        let create_fn = vm.mem.read_u64(factory + 0x10)?;
        let desc_ptr = vm.call_guest(get_desc_fn, &[factory, 0], &mut cb)?;
        let id_cstr = vm.mem.read_u64(desc_ptr + 0x10)?;

        let clap_host = build_clap_host(&mut vm)?;
        let plug_ptr = vm.call_guest(create_fn, &[factory, clap_host, id_cstr], &mut cb)?;
        if plug_ptr < 0x10000 {
            return Err(PluginHostError::Abi("clap_plugin_factory.create_plugin returned null".into()));
        }

        let p_init = vm.mem.read_u64(plug_ptr + 0x10)?;
        let p_destroy = vm.mem.read_u64(plug_ptr + 0x18)?;
        let p_activate = vm.mem.read_u64(plug_ptr + 0x20)?;
        let p_deactivate = vm.mem.read_u64(plug_ptr + 0x28)?;
        let p_start = vm.mem.read_u64(plug_ptr + 0x30)?;
        let p_stop = vm.mem.read_u64(plug_ptr + 0x38)?;
        let p_process = vm.mem.read_u64(plug_ptr + 0x48)?;

        if p_init != 0 {
            let _ = vm.call_guest(p_init, &[plug_ptr], &mut cb)?;
        }
        if p_activate != 0 {
            activate_clap(&mut vm, p_activate, plug_ptr, sample_rate, frames as u32, &mut cb)?;
        }
        if p_start != 0 {
            let _ = vm.call_guest(p_start, &[plug_ptr], &mut cb)?;
        }

        // Stage planar input/output buffers & `clap_process_t`
        let (in_buf_struct, _) = alloc_planar_audio_buf(&mut vm, inputs, channels, frames)?;
        let (out_buf_struct, out_ch_ptrs) = alloc_planar_audio_buf(&mut vm, inputs, channels, frames)?;
        let in_events = build_empty_clap_events(&mut vm)?;
        let out_events = build_empty_clap_events(&mut vm)?;

        // clap_process_t (64-bit layout):
        // +0x00 steady_time (i64)
        // +0x08 frames_count (u32), +0x0C pad
        // +0x10 transport (*const clap_event_transport_t = 0)
        // +0x18 audio_inputs (*const clap_audio_buffer_t)
        // +0x20 audio_outputs (*mut clap_audio_buffer_t)
        // +0x28 audio_inputs_count (u32)
        // +0x2C audio_outputs_count (u32)
        // +0x30 in_events (*const clap_input_events_t)
        // +0x38 out_events (*const clap_output_events_t)
        let proc_struct = vm.mem.heap_alloc(0x48, true)?;
        vm.mem.write_i64(proc_struct, 0)?;
        vm.mem.write_u32(proc_struct + 0x08, frames as u32)?;
        vm.mem.write_u64(proc_struct + 0x18, in_buf_struct)?;
        vm.mem.write_u64(proc_struct + 0x20, out_buf_struct)?;
        vm.mem.write_u32(proc_struct + 0x28, 1)?;
        vm.mem.write_u32(proc_struct + 0x2C, 1)?;
        vm.mem.write_u64(proc_struct + 0x30, in_events)?;
        vm.mem.write_u64(proc_struct + 0x38, out_events)?;

        vm.reset_fuel(self.limits.instruction_budget);
        if p_process != 0 {
            let _ = vm.call_guest(p_process, &[plug_ptr, proc_struct], &mut cb)?;
        }

        let outputs = read_planar_audio_buf(&vm.mem, &out_ch_ptrs, frames)?;
        if p_stop != 0 {
            let _ = vm.call_guest(p_stop, &[plug_ptr], &mut cb);
        }
        if p_deactivate != 0 {
            let _ = vm.call_guest(p_deactivate, &[plug_ptr], &mut cb);
        }
        if p_destroy != 0 {
            let _ = vm.call_guest(p_destroy, &[plug_ptr], &mut cb);
        }
        if deinit_fn != 0 {
            let _ = vm.call_guest(deinit_fn, &[], &mut cb);
        }
        Ok(outputs)
    }

    fn process_vst3_f32(&self, inputs: &[Vec<f32>], sample_rate: f64) -> Result<Vec<Vec<f32>>> {
        let frames = inputs[0].len();
        let channels = inputs.len().clamp(1, 8);
        let mut mem = PagedMemory::new(self.limits.max_memory_bytes);
        let (info, _) = load_any_image(&self.binary, &mut mem)?;
        let get_factory_fn = resolve_sym(&info, "GetPluginFactory")?;
        let mut vm = GuestVm::new(info.arch, info.os, mem, self.limits);
        link_and_init_all(&mut vm, &info, &self.companions, true)?;

        let mut cb = AudioHostCallbacks;
        if let Ok(init_dll) = resolve_sym(&info, "InitDll") {
            let _ = vm.call_guest(init_dll, &[], &mut cb);
        }
        let factory_obj = vm.call_guest(get_factory_fn, &[], &mut cb)?;
        if factory_obj < 0x10000 {
            return Err(PluginHostError::Abi("GetPluginFactory returned null".into()));
        }
        let fac_vtbl = vm.mem.read_u64(factory_obj)?;
        let get_info_fn = vm.mem.read_u64(fac_vtbl + 0x28)?;
        let create_inst_fn = vm.mem.read_u64(fac_vtbl + 0x30)?;

        let pclass_info = vm.mem.heap_alloc(128, true)?;
        let _ = vm.call_guest(get_info_fn, &[factory_obj, 0, pclass_info], &mut cb)?;
        let cid_ptr = pclass_info; // first 16 bytes of PClassInfo = TUID cid
        let iid_ptr = vm.mem.heap_alloc(16, true)?;
        let out_obj_slot = vm.mem.heap_alloc(8, true)?;
        let _ = vm.call_guest(create_inst_fn, &[factory_obj, cid_ptr, iid_ptr, out_obj_slot], &mut cb)?;
        let comp_obj = vm.mem.read_u64(out_obj_slot)?;
        if comp_obj < 0x10000 {
            return Err(PluginHostError::Abi("IPluginFactory::createInstance returned null".into()));
        }

        // Query IAudioProcessor interface (`queryInterface(this, iid, &proc_obj)` at vtbl + 0x00)
        let comp_vtbl = vm.mem.read_u64(comp_obj)?;
        let init_comp_fn = vm.mem.read_u64(comp_vtbl + 0x18)?;
        let host_ctx = build_com_host_unknown(&mut vm)?;
        if init_comp_fn != 0 {
            let _ = vm.call_guest(init_comp_fn, &[comp_obj, host_ctx], &mut cb);
        }

        let qi_fn = vm.mem.read_u64(comp_vtbl)?;
        let proc_slot = vm.mem.heap_alloc(8, true)?;
        let audio_proc_iid = vm.mem.heap_alloc(16, true)?;
        // Steinberg::Vst::IAudioProcessor IID: 0x42043F99, 0xB7DA453C, 0xA569E79D, 0x9AAEC33D
        vm.mem.write_bytes(audio_proc_iid, &[0x42, 0x04, 0x3F, 0x99, 0xB7, 0xDA, 0x45, 0x3C, 0xA5, 0x69, 0xE7, 0x9D, 0x9A, 0xAE, 0xC3, 0x3D])?;
        let qi_rc = vm.call_guest(qi_fn, &[comp_obj, audio_proc_iid, proc_slot], &mut cb)? as i32;
        let proc_obj = {
            let queried = vm.mem.read_u64(proc_slot)?;
            if qi_rc == 0 && queried >= 0x10000 { queried } else { comp_obj }
        };
        let proc_vtbl = vm.mem.read_u64(proc_obj)?;

        // IAudioProcessor vtable: +0x20 setupProcessing, +0x28 setProcessing, +0x30 process
        let setup_fn = vm.mem.read_u64(proc_vtbl + 0x20)?;
        let set_proc_fn = vm.mem.read_u64(proc_vtbl + 0x28)?;
        let process_fn = vm.mem.read_u64(proc_vtbl + 0x30)?;

        let process_setup = vm.mem.heap_alloc(32, true)?;
        vm.mem.write_i32(process_setup, 0)?; // kRealtime
        vm.mem.write_i32(process_setup + 4, 0)?; // kSample32
        vm.mem.write_i32(process_setup + 8, frames as i32)?;
        vm.mem.write_f64(process_setup + 16, sample_rate)?;
        if setup_fn != 0 {
            let _ = vm.call_guest(setup_fn, &[proc_obj, process_setup], &mut cb);
        }
        if set_proc_fn != 0 {
            let _ = vm.call_guest(set_proc_fn, &[proc_obj, 1], &mut cb);
        }

        // AudioBusBuffers (24 bytes): +0x00 numChannels(i32), +0x08 silenceFlags(u64), +0x10 channelBuffers32(f32**)
        let (_, in_ptrs_arr, _) = alloc_vst3_bus(&mut vm, inputs, channels, frames)?;
        let (out_bus, _, out_ch_ptrs) = alloc_vst3_bus(&mut vm, inputs, channels, frames)?;
        let in_bus = vm.mem.heap_alloc(24, true)?;
        vm.mem.write_i32(in_bus, channels as i32)?;
        vm.mem.write_u64(in_bus + 0x10, in_ptrs_arr)?;

        // ProcessData (64-bit layout):
        // +0x00 processMode(i32), +0x04 symbolicSampleSize(i32), +0x08 numSamples(i32),
        // +0x0C numInputs(i32), +0x10 numOutputs(i32), +0x18 inputs(*AudioBusBuffers), +0x20 outputs(*AudioBusBuffers)
        let proc_data = vm.mem.heap_alloc(0x58, true)?;
        vm.mem.write_i32(proc_data + 0x08, frames as i32)?;
        vm.mem.write_i32(proc_data + 0x0C, 1)?;
        vm.mem.write_i32(proc_data + 0x10, 1)?;
        vm.mem.write_u64(proc_data + 0x18, in_bus)?;
        vm.mem.write_u64(proc_data + 0x20, out_bus)?;

        vm.reset_fuel(self.limits.instruction_budget);
        if process_fn != 0 {
            let _ = vm.call_guest(process_fn, &[proc_obj, proc_data], &mut cb)?;
        }
        read_planar_audio_buf(&vm.mem, &out_ch_ptrs, frames)
    }

    fn process_amio_f32(&self, inputs: &[Vec<f32>]) -> Result<Vec<Vec<f32>>> {
        let frames = inputs[0].len();
        let channels = inputs.len().clamp(1, 8);
        let mut mem = PagedMemory::new(self.limits.max_memory_bytes);
        let (info, _) = load_any_image(&self.binary, &mut mem)?;
        let ep_addr = resolve_sym(&info, &self.summary.entrypoint_symbol)?;
        let mut vm = GuestVm::new(info.arch, info.os, mem, self.limits);
        link_and_init_all(&mut vm, &info, &self.companions, true)?;

        let (buf_struct, out_ch_ptrs) = alloc_planar_audio_buf(&mut vm, inputs, channels, frames)?;
        let mut noop = NoopHostHandler;
        let _ = vm.call_guest(ep_addr, &[1, buf_struct, frames as u64, channels as u64], &mut noop)?;
        read_planar_audio_buf(&vm.mem, &out_ch_ptrs, frames)
    }

    fn process_ladspa_f32(&self, inputs: &[Vec<f32>], sample_rate: f64) -> Result<Vec<Vec<f32>>> {
        let frames = inputs[0].len();
        let channels = inputs.len().clamp(1, 8);
        let mut mem = PagedMemory::new(self.limits.max_memory_bytes);
        let (info, _) = load_any_image(&self.binary, &mut mem)?;
        let desc_fn = resolve_sym(&info, "ladspa_descriptor")?;
        let mut vm = GuestVm::new(info.arch, info.os, mem, self.limits);
        link_and_init_all(&mut vm, &info, &self.companions, true)?;

        let mut cb = AudioHostCallbacks;
        let desc_ptr = vm.call_guest(desc_fn, &[0], &mut cb)?;
        if desc_ptr < 0x1000 {
            return Err(PluginHostError::Abi("ladspa_descriptor(0) returned NULL".into()));
        }

        let port_count = (vm.mem.read_u32(desc_ptr + 0x30)? as usize).min(128);
        let port_descs_ptr = vm.mem.read_u64(desc_ptr + 0x38)?;
        let hints_ptr = vm.mem.read_u64(desc_ptr + 0x48)?;
        let instantiate_fn = vm.mem.read_u64(desc_ptr + 0x58)?;
        let connect_port_fn = vm.mem.read_u64(desc_ptr + 0x60)?;
        let activate_fn = vm.mem.read_u64(desc_ptr + 0x68)?;
        let run_fn = vm.mem.read_u64(desc_ptr + 0x70)?;
        let deactivate_fn = vm.mem.read_u64(desc_ptr + 0x88)?;
        let cleanup_fn = vm.mem.read_u64(desc_ptr + 0x90)?;

        if instantiate_fn == 0 || connect_port_fn == 0 || run_fn == 0 {
            return Err(PluginHostError::Abi("LADSPA_Descriptor missing instantiate/connect_port/run".into()));
        }

        let sr_int = sample_rate.round().clamp(8_000.0, 384_000.0) as u64;
        let mut audio_in_ports = Vec::new();
        let mut audio_out_ports = Vec::new();
        let mut control_ports: Vec<(usize, u64)> = Vec::new();

        for p in 0..port_count {
            let pdesc = if port_descs_ptr >= 0x1000 { vm.mem.read_i32(port_descs_ptr + (p as u64) * 4)? } else { 0 };
            let is_input = (pdesc & 0x1) != 0;
            let is_output = (pdesc & 0x2) != 0;
            let is_control = (pdesc & 0x4) != 0;
            let is_audio = (pdesc & 0x8) != 0;
            if is_audio && is_input {
                audio_in_ports.push(p);
            } else if is_audio && is_output {
                audio_out_ports.push(p);
            } else if is_control {
                let slot = vm.mem.heap_alloc(16, true)?;
                let def_val = read_ladspa_port_default(&vm.mem, hints_ptr, p, sample_rate as f32);
                vm.mem.write_u32(slot, def_val.to_bits())?;
                control_ports.push((p, slot));
            }
        }

        let (_, in_ptrs_arr, _) = alloc_vst3_bus(&mut vm, inputs, channels, frames)?;
        let (_, _, out_ch_ptrs) = alloc_vst3_bus(&mut vm, inputs, channels, frames)?;
        let mut in_ch_ptrs = Vec::with_capacity(channels);
        for ch in 0..channels {
            in_ch_ptrs.push(vm.mem.read_u64(in_ptrs_arr + (ch as u64) * 8)?);
        }

        if audio_in_ports.len() == 1 && audio_out_ports.len() == 1 && channels > 1 {
            for ch in 0..channels {
                run_single_ladspa_pass(
                    &mut vm,
                    desc_ptr,
                    sr_int,
                    frames,
                    instantiate_fn,
                    connect_port_fn,
                    activate_fn,
                    run_fn,
                    deactivate_fn,
                    cleanup_fn,
                    &[(audio_in_ports[0], in_ch_ptrs[ch]), (audio_out_ports[0], out_ch_ptrs[ch])],
                    &control_ports,
                    self.limits.instruction_budget,
                    &mut cb,
                )?;
            }
        } else {
            let mut audio_bindings = Vec::new();
            for (idx, &port) in audio_in_ports.iter().enumerate() {
                audio_bindings.push((port, in_ch_ptrs[idx.min(channels - 1)]));
            }
            for (idx, &port) in audio_out_ports.iter().enumerate() {
                if idx < out_ch_ptrs.len() {
                    audio_bindings.push((port, out_ch_ptrs[idx]));
                } else {
                    let scratch = vm.mem.heap_alloc((frames * 4).max(16), true)?;
                    audio_bindings.push((port, scratch));
                }
            }
            run_single_ladspa_pass(
                &mut vm,
                desc_ptr,
                sr_int,
                frames,
                instantiate_fn,
                connect_port_fn,
                activate_fn,
                run_fn,
                deactivate_fn,
                cleanup_fn,
                &audio_bindings,
                &control_ports,
                self.limits.instruction_budget,
                &mut cb,
            )?;
        }

        read_planar_audio_buf(&vm.mem, &out_ch_ptrs, frames)
    }
}

fn detect_audio_format(info: &super::LoadedImageInfo, bytes: &[u8], file_hint: Option<&str>) -> Result<PluginFormat> {
    if let Some(h) = file_hint {
        let lower = h.trim().to_ascii_lowercase().trim_end_matches(".zip").trim_end_matches(".craftpkg").to_string();
        if lower.ends_with(".clap") {
            return Ok(PluginFormat::ClapAudio);
        }
        if lower.ends_with(".vst3") {
            return Ok(PluginFormat::Vst3Audio);
        }
        if lower.ends_with(".ladspa") || lower.contains("ladspa") {
            return Ok(PluginFormat::LadspaAudio);
        }
        if lower.ends_with(".amio") {
            return Ok(PluginFormat::AuditionAmio);
        }
    }
    if info.exports.contains_key("clap_entry") || info.exports.contains_key("_clap_entry") {
        Ok(PluginFormat::ClapAudio)
    } else if info.exports.contains_key("GetPluginFactory") || info.exports.contains_key("_GetPluginFactory") {
        Ok(PluginFormat::Vst3Audio)
    } else if info.exports.contains_key("ladspa_descriptor") || info.exports.contains_key("_ladspa_descriptor") {
        Ok(PluginFormat::LadspaAudio)
    } else if info.exports.keys().any(|k| k.to_ascii_lowercase().contains("amio")) {
        Ok(PluginFormat::AuditionAmio)
    } else if super::host_video_ext::is_movavi_module(info, bytes) {
        Ok(PluginFormat::MovaviModule)
    } else {
        Err(PluginHostError::MissingEntrypoint(
            "expected clap_entry (.clap), GetPluginFactory (.vst3), ladspa_descriptor (LADSPA), AmioEntryPoint (.amio), or Movavi audio module".into(),
        ))
    }
}

fn probe_movavi_audio(info: &super::LoadedImageInfo, _bytes: &[u8], file_hint: Option<&str>) -> AudioDllSummary {
    let stem = file_hint
        .and_then(|p| std::path::Path::new(p).file_stem())
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "FiltersSpeex".into());
    let ep_sym = info.exports.keys().next().cloned().unwrap_or_else(|| "Movavi::AudioFilter".into());
    AudioDllSummary {
        plugin_format: PluginFormat::MovaviModule,
        binary_format: info.format,
        arch: info.arch,
        guest_os: info.os,
        plugin_id: format!("com.movavi.audio.{}", stem.to_ascii_lowercase()),
        name: format!("Movavi {stem} (Pure-Rust Cross-Platform DSP)"),
        vendor: "Movavi / ArtCraft Pure-Rust Bridge".into(),
        version: "27.0".into(),
        entrypoint_symbol: ep_sym,
    }
}

fn process_movavi_audio_f32(inputs: &[Vec<f32>], sample_rate: f64) -> Vec<Vec<f32>> {
    let sr = sample_rate.clamp(8_000.0, 192_000.0) as f32;
    let dt = 1.0_f32 / sr;
    // 85 Hz rumble high-pass RC constant + 3.2 kHz speech presence low-pass split
    let rc_hp = 1.0_f32 / (std::f32::consts::TAU * 85.0);
    let alpha_hp = rc_hp / (rc_hp + dt);
    let rc_lp = 1.0_f32 / (std::f32::consts::TAU * 2_800.0);
    let alpha_lp = dt / (rc_lp + dt);
    let atk = (-dt / 0.004).exp();
    let rel = (-dt / 0.065).exp();
    let gate_thresh = 0.015_f32;

    let mut outputs = Vec::with_capacity(inputs.len());
    for chan in inputs {
        let mut out = Vec::with_capacity(chan.len());
        let mut prev_x = 0.0_f32;
        let mut prev_hp = 0.0_f32;
        let mut low_band = 0.0_f32;
        let mut env = 0.0_f32;
        for &raw in chan {
            let x = if raw.is_finite() { raw.clamp(-4.0, 4.0) } else { 0.0 };
            let hp = alpha_hp * (prev_hp + x - prev_x);
            prev_x = x;
            prev_hp = hp;

            let abs_hp = hp.abs();
            let coeff = if abs_hp > env { atk } else { rel };
            env = coeff * env + (1.0 - coeff) * abs_hp;
            let expander_gain = if env >= gate_thresh { 1.0 } else { (env / gate_thresh).powi(2).clamp(0.12, 1.0) };

            low_band += alpha_lp * (hp - low_band);
            let high_presence = hp - low_band;
            let voiced = (hp + high_presence * 0.28) * expander_gain;
            // Soft saturator in [-1.0, 1.0]
            let clean = voiced / (1.0 + voiced.abs() * 0.15);
            out.push(clean.clamp(-1.0, 1.0));
        }
        outputs.push(out);
    }
    outputs
}

fn resolve_sym(info: &super::LoadedImageInfo, sym: &str) -> Result<u64> {
    info.exports
        .get(sym)
        .or_else(|| info.exports.get(&format!("_{sym}")))
        .copied()
        .ok_or_else(|| PluginHostError::MissingEntrypoint(format!("audio DLL symbol `{sym}` not found")))
}

fn probe_clap(bytes: &[u8], info: &super::LoadedImageInfo, companions: &[CompanionLibrary], limits: Limits) -> Result<AudioDllSummary> {
    let entry_addr = resolve_sym(info, "clap_entry")?;
    let mut id_str = format!("clap:{entry_addr:#x}");
    let mut name_str = "CLAP Audio Plug-in".to_string();
    let mut vendor_str = String::new();
    let mut version_str = "1.0".to_string();

    let probe_limits = Limits { instruction_budget: limits.instruction_budget.min(3_000_000), ..limits };
    let mut pmem = PagedMemory::new(probe_limits.max_memory_bytes);
    if let Ok((pinfo, _)) = load_any_image(bytes, &mut pmem) {
        let mut vm = GuestVm::new(pinfo.arch, pinfo.os, pmem, probe_limits);
        if link_and_init_all(&mut vm, &pinfo, companions, true).is_ok() {
            let mut cb = AudioHostCallbacks;
            let init_fn = vm.mem.read_u64(entry_addr + 0x10).unwrap_or(0);
            let deinit_fn = vm.mem.read_u64(entry_addr + 0x18).unwrap_or(0);
            let get_fac_fn = vm.mem.read_u64(entry_addr + 0x20).unwrap_or(0);
            if let Ok(empty_p) = vm.mem.alloc_cstring("") {
                if init_fn != 0 {
                    let _ = vm.call_guest(init_fn, &[empty_p], &mut cb);
                }
                if get_fac_fn != 0
                    && let Ok(fac_id) = vm.mem.alloc_cstring("clap.plugin-factory")
                    && let Ok(fac) = vm.call_guest(get_fac_fn, &[fac_id], &mut cb)
                    && fac >= 0x10000
                {
                    let get_desc = vm.mem.read_u64(fac + 0x08).unwrap_or(0);
                    if get_desc != 0
                        && let Ok(desc) = vm.call_guest(get_desc, &[fac, 0], &mut cb)
                        && desc >= 0x10000
                    {
                        if let Ok(p) = vm.mem.read_u64(desc + 0x10)
                            && p != 0
                            && let Ok(s) = vm.mem.read_cstring(p, 256)
                            && !s.is_empty()
                        {
                            id_str = s;
                        }
                        if let Ok(p) = vm.mem.read_u64(desc + 0x18)
                            && p != 0
                            && let Ok(s) = vm.mem.read_cstring(p, 256)
                            && !s.is_empty()
                        {
                            name_str = s;
                        }
                        if let Ok(p) = vm.mem.read_u64(desc + 0x20)
                            && p != 0
                            && let Ok(s) = vm.mem.read_cstring(p, 256)
                        {
                            vendor_str = s;
                        }
                        if let Ok(p) = vm.mem.read_u64(desc + 0x40)
                            && p != 0
                            && let Ok(s) = vm.mem.read_cstring(p, 64)
                            && !s.is_empty()
                        {
                            version_str = s;
                        }
                    }
                }
                if deinit_fn != 0 {
                    let _ = vm.call_guest(deinit_fn, &[], &mut cb);
                }
            }
        }
    }

    Ok(AudioDllSummary {
        plugin_format: PluginFormat::ClapAudio,
        binary_format: info.format,
        arch: info.arch,
        guest_os: info.os,
        plugin_id: id_str,
        name: name_str,
        vendor: vendor_str,
        version: version_str,
        entrypoint_symbol: "clap_entry".into(),
    })
}

fn probe_vst3(bytes: &[u8], info: &super::LoadedImageInfo, companions: &[CompanionLibrary], limits: Limits) -> Result<AudioDllSummary> {
    let ep = resolve_sym(info, "GetPluginFactory")?;
    let mut id_str = format!("vst3:{ep:#x}");
    let mut name_str = "VST3 Audio Plug-in".to_string();

    let probe_limits = Limits { instruction_budget: limits.instruction_budget.min(3_000_000), ..limits };
    let mut pmem = PagedMemory::new(probe_limits.max_memory_bytes);
    if let Ok((pinfo, _)) = load_any_image(bytes, &mut pmem) {
        let mut vm = GuestVm::new(pinfo.arch, pinfo.os, pmem, probe_limits);
        if link_and_init_all(&mut vm, &pinfo, companions, true).is_ok() {
            let mut cb = AudioHostCallbacks;
            if let Ok(init_dll) = resolve_sym(&pinfo, "InitDll") {
                let _ = vm.call_guest(init_dll, &[], &mut cb);
            }
            if let Ok(fac_obj) = vm.call_guest(ep, &[], &mut cb)
                && fac_obj >= 0x10000
                && let Ok(vtbl) = vm.mem.read_u64(fac_obj)
                && let Ok(get_info_fn) = vm.mem.read_u64(vtbl + 0x28)
                && get_info_fn != 0
                && let Ok(pclass) = vm.mem.heap_alloc(128, true)
                && vm.call_guest(get_info_fn, &[fac_obj, 0, pclass], &mut cb).is_ok()
            {
                if let Ok(cid) = vm.mem.read_vec(pclass, 16)
                    && cid.iter().any(|&b| b != 0)
                {
                    let hex: String = cid.iter().map(|b| format!("{b:02X}")).collect();
                    id_str = format!("vst3:{hex}");
                }
                // PClassInfo: +0x00 cid[16], +0x10 cardinality(i32), +0x14 category[32], +0x34 name[64]
                if let Ok(n) = vm.mem.read_cstring(pclass + 0x34, 64)
                    && !n.is_empty()
                {
                    name_str = n;
                }
            }
        }
    }

    Ok(AudioDllSummary {
        plugin_format: PluginFormat::Vst3Audio,
        binary_format: info.format,
        arch: info.arch,
        guest_os: info.os,
        plugin_id: id_str,
        name: name_str,
        vendor: String::new(),
        version: "3.7".into(),
        entrypoint_symbol: "GetPluginFactory".into(),
    })
}

fn probe_amio(info: &super::LoadedImageInfo, file_hint: Option<&str>) -> Result<AudioDllSummary> {
    let ep_sym = info
        .exports
        .keys()
        .find(|k| k.to_ascii_lowercase().contains("amio"))
        .or_else(|| info.exports.keys().next())
        .cloned()
        .ok_or_else(|| PluginHostError::MissingEntrypoint("no exported symbols in .amio module".into()))?;
    let stem = file_hint.and_then(|p| std::path::Path::new(p).file_stem()).map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "AuditionAmio".into());
    Ok(AudioDllSummary {
        plugin_format: PluginFormat::AuditionAmio,
        binary_format: info.format,
        arch: info.arch,
        guest_os: info.os,
        plugin_id: format!("amio:{stem}"),
        name: stem,
        vendor: "Audition AMIO".into(),
        version: "1.0".into(),
        entrypoint_symbol: ep_sym,
    })
}

fn build_clap_host(vm: &mut GuestVm) -> Result<u64> {
    let host = vm.mem.heap_alloc(0x50, true)?;
    let noop = vm.register_host_callback(CB_NOOP_ZERO);
    let name = vm.mem.alloc_cstring("SoundCraft CLAP Host")?;
    let vendor = vm.mem.alloc_cstring("ArtCraft")?;
    let ver = vm.mem.alloc_cstring("1.0")?;
    vm.mem.write_u32(host, 1)?; // clap_version.major = 1
    vm.mem.write_u32(host + 4, 2)?; // minor = 2
    vm.mem.write_u64(host + 0x18, name)?;
    vm.mem.write_u64(host + 0x20, vendor)?;
    vm.mem.write_u64(host + 0x30, ver)?;
    vm.mem.write_u64(host + 0x38, noop)?; // get_extension -> NULL
    vm.mem.write_u64(host + 0x40, noop)?; // request_restart
    vm.mem.write_u64(host + 0x48, noop)?; // request_process
    Ok(host)
}

fn build_empty_clap_events(vm: &mut GuestVm) -> Result<u64> {
    let ev = vm.mem.heap_alloc(32, true)?;
    let zero_fn = vm.register_host_callback(CB_NOOP_ZERO);
    vm.mem.write_u64(ev + 0x08, zero_fn)?; // size() -> 0 / try_push() -> 0
    vm.mem.write_u64(ev + 0x10, zero_fn)?;
    Ok(ev)
}

fn build_com_host_unknown(vm: &mut GuestVm) -> Result<u64> {
    let vtbl = vm.mem.heap_alloc(32, true)?;
    let qi_no_if = vm.register_host_callback(CB_NOOP_ZERO);
    let addref = vm.register_host_callback(CB_COM_ADDREF_RELEASE);
    vm.mem.write_u64(vtbl, qi_no_if)?;
    vm.mem.write_u64(vtbl + 0x08, addref)?;
    vm.mem.write_u64(vtbl + 0x10, addref)?;
    let obj = vm.mem.heap_alloc(16, true)?;
    vm.mem.write_u64(obj, vtbl)?;
    Ok(obj)
}

fn activate_clap(vm: &mut GuestVm, fn_addr: u64, plug_ptr: u64, sample_rate: f64, frames: u32, cb: &mut dyn HostCallbackHandler) -> Result<()> {
    // Win64: RCX=plugin, XMM1=sample_rate, R8D=min_frames, R9D=max_frames
    // SysV / AAPCS64: RDI/X0=plugin, XMM0/D0=sample_rate, RSI/W1=min_frames, RDX/W2=max_frames
    let sp_base = super::mem::STACK_TOP - 0x200;
    match vm.arch {
        GuestArch::X86_64 => {
            let args = if vm.os == GuestOs::Windows {
                [plug_ptr, sample_rate.to_bits(), u64::from(frames), u64::from(frames)]
            } else {
                [plug_ptr, u64::from(frames), u64::from(frames), 0]
            };
            let mut cpu = super::x86_64::X64Cpu::new_call(vm.os, fn_addr, sp_base, &args, &mut vm.mem)?;
            if vm.os == GuestOs::Windows {
                cpu.xmm[1] = u128::from(sample_rate.to_bits());
            } else {
                cpu.xmm[0] = u128::from(sample_rate.to_bits());
            }
            let _ = cpu.run(vm, cb)?;
        }
        GuestArch::AArch64 => {
            let mut cpu = super::aarch64::Arm64Cpu::new_call(fn_addr, sp_base, &[plug_ptr, u64::from(frames), u64::from(frames)], &mut vm.mem)?;
            cpu.v[0] = u128::from(sample_rate.to_bits());
            let _ = cpu.run(vm, cb)?;
        }
    }
    Ok(())
}

fn alloc_planar_audio_buf(vm: &mut GuestVm, inputs: &[Vec<f32>], channels: usize, frames: usize) -> Result<(u64, Vec<u64>)> {
    let ptrs_arr = vm.mem.heap_alloc(channels * 8, true)?;
    let mut ch_ptrs = Vec::with_capacity(channels);
    for (ch, chan_samples) in inputs.iter().enumerate().take(channels) {
        let ch_data = vm.mem.heap_alloc((frames * 4).max(16), true)?;
        let mut bytes = vec![0u8; frames * 4];
        for (i, &s) in chan_samples.iter().take(frames).enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&s.to_bits().to_le_bytes());
        }
        vm.mem.write_bytes(ch_data, &bytes)?;
        vm.mem.write_u64(ptrs_arr + (ch as u64) * 8, ch_data)?;
        ch_ptrs.push(ch_data);
    }
    let buf_struct = vm.mem.heap_alloc(32, true)?;
    vm.mem.write_u64(buf_struct, ptrs_arr)?; // data32: float**
    vm.mem.write_u32(buf_struct + 0x10, channels as u32)?;
    Ok((buf_struct, ch_ptrs))
}

fn alloc_vst3_bus(vm: &mut GuestVm, inputs: &[Vec<f32>], channels: usize, frames: usize) -> Result<(u64, u64, Vec<u64>)> {
    let ptrs_arr = vm.mem.heap_alloc(channels * 8, true)?;
    let mut ch_ptrs = Vec::with_capacity(channels);
    for (ch, chan_samples) in inputs.iter().enumerate().take(channels) {
        let ch_data = vm.mem.heap_alloc((frames * 4).max(16), true)?;
        let mut bytes = vec![0u8; frames * 4];
        for (i, &s) in chan_samples.iter().take(frames).enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&s.to_bits().to_le_bytes());
        }
        vm.mem.write_bytes(ch_data, &bytes)?;
        vm.mem.write_u64(ptrs_arr + (ch as u64) * 8, ch_data)?;
        ch_ptrs.push(ch_data);
    }
    let bus = vm.mem.heap_alloc(24, true)?;
    vm.mem.write_i32(bus, channels as i32)?;
    vm.mem.write_u64(bus + 0x10, ptrs_arr)?;
    Ok((bus, ptrs_arr, ch_ptrs))
}

fn read_planar_audio_buf(mem: &PagedMemory, ch_ptrs: &[u64], frames: usize) -> Result<Vec<Vec<f32>>> {
    let mut out = Vec::with_capacity(ch_ptrs.len());
    for &ptr in ch_ptrs {
        let raw = mem.read_vec(ptr, frames * 4)?;
        let mut samples = Vec::with_capacity(frames);
        for c in raw.as_chunks::<4>().0 {
            samples.push(f32::from_bits(u32::from_le_bytes(*c)));
        }
        out.push(samples);
    }
    Ok(out)
}

fn probe_ladspa(bytes: &[u8], info: &super::LoadedImageInfo, companions: &[CompanionLibrary], limits: Limits) -> Result<AudioDllSummary> {
    let desc_fn = resolve_sym(info, "ladspa_descriptor")?;
    let mut id_str = format!("ladspa:{desc_fn:#x}");
    let mut name_str = "LADSPA Audio Plug-in".to_string();
    let mut vendor_str = String::new();

    let probe_limits = Limits { instruction_budget: limits.instruction_budget.min(3_000_000), ..limits };
    let mut pmem = PagedMemory::new(probe_limits.max_memory_bytes);
    if let Ok((pinfo, _)) = load_any_image(bytes, &mut pmem) {
        let mut vm = GuestVm::new(pinfo.arch, pinfo.os, pmem, probe_limits);
        if link_and_init_all(&mut vm, &pinfo, companions, true).is_ok() {
            let mut cb = AudioHostCallbacks;
            if let Ok(desc) = vm.call_guest(desc_fn, &[0], &mut cb)
                && desc >= 0x1000
            {
                let uid = vm.mem.read_u32(desc).unwrap_or(0);
                let label = vm.mem.read_u64(desc + 0x08).ok().filter(|&p| p >= 0x1000).and_then(|p| vm.mem.read_cstring(p, 128).ok()).unwrap_or_default();
                if !label.is_empty() {
                    id_str = format!("ladspa:{uid}:{label}");
                } else if uid != 0 {
                    id_str = format!("ladspa:{uid}");
                }
                if let Ok(p) = vm.mem.read_u64(desc + 0x18)
                    && p >= 0x1000
                    && let Ok(s) = vm.mem.read_cstring(p, 256)
                    && !s.is_empty()
                {
                    name_str = s;
                }
                if let Ok(p) = vm.mem.read_u64(desc + 0x20)
                    && p >= 0x1000
                    && let Ok(s) = vm.mem.read_cstring(p, 256)
                {
                    vendor_str = s;
                }
            }
        }
    }

    Ok(AudioDllSummary {
        plugin_format: PluginFormat::LadspaAudio,
        binary_format: info.format,
        arch: info.arch,
        guest_os: info.os,
        plugin_id: id_str,
        name: name_str,
        vendor: vendor_str,
        version: "1.1".into(),
        entrypoint_symbol: "ladspa_descriptor".into(),
    })
}

fn read_ladspa_port_default(mem: &PagedMemory, hints_ptr: u64, port_idx: usize, sample_rate: f32) -> f32 {
    if hints_ptr < 0x1000 {
        return 1.0;
    }
    let base = hints_ptr + (port_idx as u64) * 12;
    let Ok(hdesc) = mem.read_i32(base) else {
        return 1.0;
    };
    let mut lower = mem.read_u32(base + 4).map(f32::from_bits).unwrap_or(0.0);
    let mut upper = mem.read_u32(base + 8).map(f32::from_bits).unwrap_or(1.0);
    if (hdesc & 0x08) != 0 {
        lower *= sample_rate;
        upper *= sample_rate;
    }
    match hdesc & 0x3C0 {
        0x040 => lower,
        0x080 => lower * 0.75 + upper * 0.25,
        0x0C0 => (lower + upper) * 0.5,
        0x100 => lower * 0.25 + upper * 0.75,
        0x140 => upper,
        0x180 => 0.0,
        0x1C0 => 1.0,
        0x200 => 100.0,
        0x240 => 440.0,
        _ => {
            let mut v = 1.0_f32;
            if (hdesc & 0x01) != 0 {
                v = v.max(lower);
            }
            if (hdesc & 0x02) != 0 {
                v = v.min(upper);
            }
            v
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_single_ladspa_pass(
    vm: &mut GuestVm,
    desc_ptr: u64,
    sr_int: u64,
    frames: usize,
    instantiate_fn: u64,
    connect_port_fn: u64,
    activate_fn: u64,
    run_fn: u64,
    deactivate_fn: u64,
    cleanup_fn: u64,
    audio_bindings: &[(usize, u64)],
    control_ports: &[(usize, u64)],
    budget: u64,
    cb: &mut AudioHostCallbacks,
) -> Result<()> {
    let inst = vm.call_guest(instantiate_fn, &[desc_ptr, sr_int], cb)?;
    if inst == 0 {
        return Err(PluginHostError::Abi("LADSPA instantiate() returned NULL".into()));
    }
    for &(port, ptr) in audio_bindings {
        let _ = vm.call_guest(connect_port_fn, &[inst, port as u64, ptr], cb)?;
    }
    for &(port, ptr) in control_ports {
        let _ = vm.call_guest(connect_port_fn, &[inst, port as u64, ptr], cb)?;
    }
    if activate_fn != 0 {
        let _ = vm.call_guest(activate_fn, &[inst], cb)?;
    }
    vm.reset_fuel(budget);
    let _ = vm.call_guest(run_fn, &[inst, frames as u64], cb)?;
    if deactivate_fn != 0 {
        let _ = vm.call_guest(deactivate_fn, &[inst], cb);
    }
    if cleanup_fn != 0 {
        let _ = vm.call_guest(cleanup_fn, &[inst], cb);
    }
    Ok(())
}
