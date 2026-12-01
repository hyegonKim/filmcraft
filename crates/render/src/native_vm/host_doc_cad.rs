//! Cross-platform C/C++ DLL Plugin Host for:
//! - **Adobe InDesign / InCopy (`.apln`, `.rpln`)**: `GetPlugIn` inspection & story/text filter execution.
//! - **Adobe Acrobat (`.api`)**: `PlugInMain` HFT (`Host Function Table`) handshake & PDF tool/text callbacks.
//! - **AutoCAD ObjectARX (`.arx`, `.crx`)**: `acrxEntryPoint` (`kInitAppMsg`) & `acedRegCmds` CAD command execution.
//! - **Microsoft Excel Add-in (`.xll`)**: `xlAutoOpen` & compiled C/C++ worksheet UDF evaluation.

use serde::{Deserialize, Serialize};

use super::crt::{GuestVm, HostCallbackHandler, ThunkCallCtx, ThunkOutcome};
use super::linker::{CompanionLibrary, discover_companions_from_path, link_and_init_all};
use super::mem::PagedMemory;
use super::{BinaryFormat, GuestArch, GuestOs, Limits, PluginFormat, PluginHostError, Result, load_any_image};

const CB_NOOP_OK: u32 = 600;
const CB_ACRO_REG_CMD: u32 = 601;
const CB_ARX_ADD_CMD: u32 = 610;
const CB_XLL_REGISTER: u32 = 620;

/// Summary of an InDesign `.apln`, Acrobat `.api`, AutoCAD `.arx`, or Excel `.xll` C++ DLL plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DocCadDllSummary {
    pub plugin_format: PluginFormat,
    pub binary_format: BinaryFormat,
    pub arch: GuestArch,
    pub guest_os: GuestOs,
    pub entrypoint_symbol: String,
    pub registered_commands: Vec<String>,
    pub exported_functions: Vec<String>,
}

struct DocCadState {
    commands: Vec<(String, u64)>,
}

impl DocCadState {
    fn new() -> Self {
        Self { commands: Vec::new() }
    }
}

impl HostCallbackHandler for DocCadState {
    fn invoke_host_thunk(&mut self, thunk_id: u32, ctx: &mut ThunkCallCtx<'_>, _vm: &mut GuestVm) -> Result<ThunkOutcome> {
        match thunk_id {
            CB_NOOP_OK => Ok(ThunkOutcome::Int(1)),
            CB_ACRO_REG_CMD => {
                // AVMenuItemNew(title_cstr, name_cstr, ...) or ASExtensionMgrRegister(name_cstr, fn_ptr)
                let title = if ctx.arg(0) != 0 { ctx.mem.read_cstring(ctx.arg(0), 256)? } else { String::new() };
                let fn_ptr = ctx.arg(1);
                if !title.is_empty() {
                    self.commands.push((title, fn_ptr));
                }
                Ok(ThunkOutcome::Int(1))
            }
            CB_ARX_ADD_CMD => {
                // AcEdCommandStack::addCommand(this, group, globalName, localName, flags, fnPtr)
                // Support both C-style (group, globalName, fnPtr) and C++ vtable (this, group, globalName, localName, flags, fnPtr)
                let (name_ptr, fn_ptr) = if ctx.arg(5) > 0x10000 {
                    (ctx.arg(2), ctx.arg(5))
                } else if ctx.arg(2) > 0x10000 && ctx.arg(3) == 0 {
                    (ctx.arg(1), ctx.arg(2))
                } else {
                    (ctx.arg(1), ctx.arg(4))
                };
                let cmd_name = if name_ptr != 0 { read_ascii_or_wide(ctx.mem, name_ptr)? } else { String::new() };
                if !cmd_name.is_empty() {
                    self.commands.push((cmd_name, fn_ptr));
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_XLL_REGISTER => {
                // xlfRegister(dll_name, proc_name_cstr, type_text_cstr, func_alias_cstr)
                let proc_name = if ctx.arg(0) != 0 { ctx.mem.read_cstring(ctx.arg(0), 256)? } else { String::new() };
                if !proc_name.is_empty() {
                    self.commands.push((proc_name, 0));
                }
                Ok(ThunkOutcome::Int(0))
            }
            other => Err(PluginHostError::Abi(format!("unknown Doc/CAD/XLL callback {other}"))),
        }
    }
}

fn read_ascii_or_wide(mem: &PagedMemory, addr: u64) -> Result<String> {
    let b0 = mem.read_u8(addr)?;
    let b1 = mem.read_u8(addr + 1)?;
    if b0 != 0 && b1 == 0 {
        let mut units = Vec::new();
        for i in 0..128u64 {
            let u = mem.read_u16(addr + i * 2)?;
            if u == 0 {
                break;
            }
            units.push(u);
        }
        Ok(String::from_utf16_lossy(&units))
    } else {
        mem.read_cstring(addr, 256)
    }
}

/// Cross-platform C/C++ DLL host for `.apln`/`.rpln`, `.api`, `.arx`/`.crx`, and `.xll` plugins.
#[derive(Clone)]
pub struct DocCadDllHost {
    binary: Vec<u8>,
    companions: Vec<CompanionLibrary>,
    summary: DocCadDllSummary,
    limits: Limits,
}

impl DocCadDllHost {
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
        let fmt = detect_doc_cad_format(&info, effective_hint)?;
        let ep_sym = resolve_doc_cad_entry_name(&info, fmt)?;
        let mut registered = Vec::new();

        // Attempt lightweight registration probe in an isolated VM
        if let Some(&ep_addr) = info.exports.get(&ep_sym) {
            let probe_limits = Limits { instruction_budget: limits.instruction_budget.min(3_000_000), ..limits };
            let mut pmem = PagedMemory::new(probe_limits.max_memory_bytes);
            if let Ok((pinfo, _)) = load_any_image(&bytes, &mut pmem) {
                let mut vm = GuestVm::new(pinfo.arch, pinfo.os, pmem, probe_limits);
                if link_and_init_all(&mut vm, &pinfo, &companions, true).is_ok() {
                    let mut st = DocCadState::new();
                    match fmt {
                        PluginFormat::AutoCadArx => {
                            let pkt = build_arx_cmd_stack(&mut vm)?;
                            let _ = vm.call_guest(ep_addr, &[1, pkt], &mut st); // kInitAppMsg = 1
                        }
                        PluginFormat::AcrobatApi => {
                            let hft = build_acrobat_hft(&mut vm)?;
                            let _ = vm.call_guest(ep_addr, &[0x0002_0000, hft], &mut st);
                        }
                        PluginFormat::ExcelXll => {
                            let reg_cb = vm.register_host_callback(CB_XLL_REGISTER);
                            let _ = vm.call_guest(ep_addr, &[reg_cb], &mut st);
                        }
                        PluginFormat::InDesignApln => {
                            let _ = vm.call_guest(ep_addr, &[], &mut st);
                        }
                        _ => {}
                    }
                    registered = st.commands.into_iter().map(|(n, _)| n).collect();
                }
            }
        }

        let exported_functions: Vec<String> = info.exports.keys().filter(|k| !k.starts_with('?') && !k.starts_with('_')).cloned().collect();
        if fmt == PluginFormat::ExcelXll && registered.is_empty() {
            registered = exported_functions.iter().filter(|n| !n.starts_with("xlAuto")).cloned().collect();
        }

        let summary = DocCadDllSummary {
            plugin_format: fmt,
            binary_format: info.format,
            arch: info.arch,
            guest_os: info.os,
            entrypoint_symbol: ep_sym,
            registered_commands: registered,
            exported_functions,
        };
        Ok(Self { binary: bytes, companions, summary, limits })
    }

    pub fn summary(&self) -> &DocCadDllSummary {
        &self.summary
    }

    /// Executes an InDesign `.apln` or Acrobat `.api` text/story transformation function
    /// (`int FilterText(const char* in_utf8, size_t in_len, char* out_utf8, size_t out_cap)`).
    pub fn transform_text(&self, input_text: &str) -> Result<String> {
        let mut mem = PagedMemory::new(self.limits.max_memory_bytes);
        let (info, _) = load_any_image(&self.binary, &mut mem)?;
        let fn_addr = ["CraftFilterText", "FilterText", "TransformStory", "AcroTransformText"]
            .iter()
            .find_map(|s| info.exports.get(*s).or_else(|| info.exports.get(&format!("_{s}"))).copied())
            .ok_or_else(|| PluginHostError::MissingEntrypoint("no text filter export (`CraftFilterText` / `FilterText`) found".into()))?;

        let mut vm = GuestVm::new(info.arch, info.os, mem, self.limits);
        link_and_init_all(&mut vm, &info, &self.companions, true)?;

        let in_bytes = input_text.as_bytes();
        let in_ptr = vm.mem.heap_alloc(in_bytes.len() + 1, true)?;
        vm.mem.write_bytes(in_ptr, in_bytes)?;
        let out_cap = (in_bytes.len() * 4 + 4096).min(4 << 20);
        let out_ptr = vm.mem.heap_alloc(out_cap, true)?;

        let mut st = DocCadState::new();
        let out_len = vm.call_guest(fn_addr, &[in_ptr, in_bytes.len() as u64, out_ptr, out_cap as u64], &mut st)? as usize;
        if out_len == 0 {
            return vm.mem.read_cstring(out_ptr, out_cap);
        }
        let raw = vm.mem.read_vec(out_ptr, out_len.min(out_cap))?;
        Ok(String::from_utf8_lossy(&raw).into_owned())
    }

    /// Executes a registered AutoCAD `.arx` command (`MYCMD`) and returns its integer status code
    /// plus optional JSON/DXF output string written to the command output buffer.
    pub fn exec_arx_command(&self, cmd_name: &str) -> Result<(i32, String)> {
        let mut mem = PagedMemory::new(self.limits.max_memory_bytes);
        let (info, _) = load_any_image(&self.binary, &mut mem)?;
        let ep_addr =
            info.exports.get(&self.summary.entrypoint_symbol).copied().ok_or_else(|| PluginHostError::MissingEntrypoint("acrxEntryPoint not found".into()))?;

        let mut vm = GuestVm::new(info.arch, info.os, mem, self.limits);
        link_and_init_all(&mut vm, &info, &self.companions, true)?;

        let pkt = build_arx_cmd_stack(&mut vm)?;
        let mut st = DocCadState::new();
        let _ = vm.call_guest(ep_addr, &[1, pkt], &mut st)?;

        let target_fn = st
            .commands
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(cmd_name))
            .map(|(_, fp)| *fp)
            .or_else(|| info.exports.get(cmd_name).copied())
            .ok_or_else(|| PluginHostError::MissingEntrypoint(format!("ARX command `{cmd_name}` not registered")))?;

        let out_buf = vm.mem.heap_alloc(4096, true)?;
        let rc = vm.call_guest(target_fn, &[out_buf, 4096], &mut st)? as i32;
        let msg = vm.mem.read_cstring(out_buf, 4096)?;
        Ok((rc, msg))
    }

    /// Evaluates an exported C/C++ worksheet function (`double fn(double, ...)`) inside an Excel `.xll` DLL!
    pub fn call_xll_f64(&self, func_name: &str, args: &[f64]) -> Result<f64> {
        let mut mem = PagedMemory::new(self.limits.max_memory_bytes);
        let (info, _) = load_any_image(&self.binary, &mut mem)?;
        let fn_addr = info
            .exports
            .get(func_name)
            .copied()
            .or_else(|| info.exports.get(&format!("_{func_name}")).copied())
            .or_else(|| info.exports.iter().find(|(k, _)| k.eq_ignore_ascii_case(func_name)).map(|(_, &v)| v))
            .ok_or_else(|| PluginHostError::MissingEntrypoint(format!("XLL function `{func_name}` not exported")))?;

        let mut vm = GuestVm::new(info.arch, info.os, mem, self.limits);
        link_and_init_all(&mut vm, &info, &self.companions, true)?;

        let mut st = DocCadState::new();
        if let Some(&open_addr) = info.exports.get("xlAutoOpen") {
            let reg_cb = vm.register_host_callback(CB_XLL_REGISTER);
            let _ = vm.call_guest(open_addr, &[reg_cb], &mut st);
        }
        vm.reset_fuel(self.limits.instruction_budget);
        vm.call_guest_f64(fn_addr, args, &mut st)
    }
}

fn detect_doc_cad_format(info: &super::LoadedImageInfo, file_hint: Option<&str>) -> Result<PluginFormat> {
    if let Some(h) = file_hint {
        let lower = h.to_ascii_lowercase();
        if lower.ends_with(".apln") || lower.ends_with(".rpln") || lower.ends_with(".pln") {
            return Ok(PluginFormat::InDesignApln);
        }
        if lower.ends_with(".api") {
            return Ok(PluginFormat::AcrobatApi);
        }
        if lower.ends_with(".arx") || lower.ends_with(".crx") || lower.ends_with(".dbx") {
            return Ok(PluginFormat::AutoCadArx);
        }
        if lower.ends_with(".xll") {
            return Ok(PluginFormat::ExcelXll);
        }
    }
    if info.exports.contains_key("acrxEntryPoint") {
        Ok(PluginFormat::AutoCadArx)
    } else if info.exports.contains_key("xlAutoOpen") {
        Ok(PluginFormat::ExcelXll)
    } else if info.exports.contains_key("GetPlugIn") {
        Ok(PluginFormat::InDesignApln)
    } else if info.exports.contains_key("PlugInMain") {
        Ok(PluginFormat::AcrobatApi)
    } else {
        Err(PluginHostError::MissingEntrypoint("expected GetPlugIn (.apln), PlugInMain (.api), acrxEntryPoint (.arx), or xlAutoOpen (.xll)".into()))
    }
}

fn resolve_doc_cad_entry_name(info: &super::LoadedImageInfo, fmt: PluginFormat) -> Result<String> {
    let candidates: &[&str] = match fmt {
        PluginFormat::InDesignApln => &["GetPlugIn", "_GetPlugIn", "CraftFilterText", "PlugInMain"],
        PluginFormat::AcrobatApi => &["PlugInMain", "_PlugInMain", "CraftFilterText"],
        PluginFormat::AutoCadArx => &["acrxEntryPoint", "_acrxEntryPoint"],
        PluginFormat::ExcelXll => &["xlAutoOpen", "_xlAutoOpen"],
        _ => &["PlugInMain"],
    };
    for &c in candidates {
        if info.exports.contains_key(c) {
            return Ok(c.to_string());
        }
    }
    if let Some(first) = info.exports.keys().next() {
        return Ok(first.clone());
    }
    Err(PluginHostError::MissingEntrypoint(format!("no entrypoint found for {fmt:?}")))
}

fn build_arx_cmd_stack(vm: &mut GuestVm) -> Result<u64> {
    // Provides both a direct callback pointer and a C++ vtable object at `pkt` so ARX plugins can
    // call either `((AddCmdFn)pkt)(group, cmd, fn)` or `pkt->vtable[0](pkt, group, cmd, local, flags, fn)`!
    let add_fn = vm.register_host_callback(CB_ARX_ADD_CMD);
    let vtbl = vm.mem.heap_alloc(64, true)?;
    for i in 0..8 {
        vm.mem.write_u64(vtbl + i * 8, add_fn)?;
    }
    let obj = vm.mem.heap_alloc(32, true)?;
    vm.mem.write_u64(obj, vtbl)?;
    vm.mem.write_u64(obj + 0x08, add_fn)?;
    Ok(obj)
}

fn build_acrobat_hft(vm: &mut GuestVm) -> Result<u64> {
    let reg_fn = vm.register_host_callback(CB_ACRO_REG_CMD);
    let noop = vm.register_host_callback(CB_NOOP_OK);
    let hft = vm.mem.heap_alloc(128, true)?;
    vm.mem.write_u64(hft, reg_fn)?;
    for i in 1..16 {
        vm.mem.write_u64(hft + i * 8, noop)?;
    }
    Ok(hft)
}
