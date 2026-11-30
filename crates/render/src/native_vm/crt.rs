//! Cross-OS C/C++ runtime (`VCRUNTIME140`, `MSVCP140`, `ucrtbase`, `KERNEL32`, `USER32`, `GDI32`,
//! `ADVAPI32`, `OLE32`, `libSystem`, `libdl`, `libm`, Photoshop `PLUGIN.dll`, Illustrator
//! `SPBasic.dll` & `AIFM.dll`, After Effects `PF.dll` & `U.dll`), companion DLL symbol resolver,
//! and extensible host thunk dispatcher.

use std::collections::{BTreeMap, HashMap};

use super::aarch64::Arm64Cpu;
use super::linker::normalize_lib_stem;
use super::mem::PagedMemory;
use super::x86_64::X64Cpu;
use super::{GuestArch, GuestOs, ImportSymbol, Limits, PluginHostError, Result};

const SYNTHETIC_OS_MODULE_HANDLE: u64 = 0x0000_0001_FE00_0000;
const PSEUDO_HWND: u64 = 0x0000_0000_0001_0010;
const PSEUDO_HDC: u64 = 0x0000_0000_0002_0010;
const PSEUDO_HEAP: u64 = 0x0000_0000_0003_0010;

/// Calling context passed to every host thunk (`CRT` or Host SDK suite callback).
pub struct ThunkCallCtx<'a> {
    pub arch: GuestArch,
    pub os: GuestOs,
    pub args: [u64; 12],
    pub fargs: [f64; 4],
    pub mem: &'a mut PagedMemory,
}

impl ThunkCallCtx<'_> {
    pub fn arg(&self, idx: usize) -> u64 {
        self.args.get(idx).copied().unwrap_or(0)
    }

    pub fn farg_f64(&self, idx: usize) -> f64 {
        self.fargs.get(idx).copied().unwrap_or(0.0)
    }

    pub fn farg_f32(&self, idx: usize) -> f32 {
        let bits = self.fargs.get(idx).copied().unwrap_or(0.0).to_bits() as u32;
        f32::from_bits(bits)
    }
}

/// Return value of a host thunk: integer (`RAX`/`X0`), `f64` (`XMM0`/`D0`), `f32` (`XMM0`/`S0`),
/// or a structured control-flow action executed by [`GuestVm`].
#[derive(Clone, Debug)]
pub enum ThunkOutcome {
    Int(u64),
    Float64(f64),
    Float32(f32),
    InitTerm { start: u64, end: u64, return_status: bool },
    PiThreadsDoAll { worker_fn: u64, handle: u64 },
    DialogBox { dlg_proc: u64, init_param: u64 },
    Abort(String),
}

/// Trait implemented by format-specific Host SDK runtimes (`.8bf`, `.8bi`, `.prm`/`.aex`, `.aip`, `.ofx`, `.clap`/`.vst3`, `.apln`/`.api`/`.arx`/`.xll`).
pub trait HostCallbackHandler {
    fn invoke_host_thunk(&mut self, thunk_id: u32, ctx: &mut ThunkCallCtx<'_>, vm: &mut GuestVm) -> Result<ThunkOutcome>;
}

pub struct NoopHostHandler;
impl HostCallbackHandler for NoopHostHandler {
    fn invoke_host_thunk(&mut self, thunk_id: u32, _ctx: &mut ThunkCallCtx<'_>, _vm: &mut GuestVm) -> Result<ThunkOutcome> {
        Err(PluginHostError::Abi(format!("unexpected host thunk {thunk_id}")))
    }
}

#[derive(Clone, Debug)]
struct PiThreadPool {
    num_threads: u16,
    params_ptr: u64,
    param_size: usize,
}

#[derive(Clone, Debug)]
enum ThunkBinding {
    Crt(String),
    HostCallback(u32),
    GuestBridge(u64),
    ConstOne,
}

/// Sandboxed dual-ISA (`x86_64` + `AArch64`) virtual machine with multi-DLL companion resolution,
/// CRT/OS shims, and host callback dispatch.
pub struct GuestVm {
    pub arch: GuestArch,
    pub os: GuestOs,
    pub mem: PagedMemory,
    pub limits: Limits,
    pub fuel_remaining: u64,
    call_depth: usize,
    thunks: Vec<ThunkBinding>,
    crt_by_name: HashMap<String, u32>,
    tls_values: HashMap<u32, u64>,
    next_tls_idx: u32,
    pi_threads: HashMap<u64, PiThreadPool>,
    next_pi_thread_id: u64,
    host_buffers: HashMap<u64, u64>,
    next_host_buf_id: u64,
    companion_modules: HashMap<String, (u64, BTreeMap<String, u64>)>,
    companion_by_base: HashMap<u64, BTreeMap<String, u64>>,
    companion_flat_exports: HashMap<String, u64>,
    feature_mgr_ptr: u64,
    global_locale_ptr: u64,
    last_win32_error: u32,
}

impl GuestVm {
    pub fn new(arch: GuestArch, os: GuestOs, mem: PagedMemory, limits: Limits) -> Self {
        Self {
            arch,
            os,
            mem,
            fuel_remaining: limits.instruction_budget,
            limits,
            call_depth: 0,
            thunks: Vec::new(),
            crt_by_name: HashMap::new(),
            tls_values: HashMap::new(),
            next_tls_idx: 1,
            pi_threads: HashMap::new(),
            next_pi_thread_id: 0x5000_0001,
            host_buffers: HashMap::new(),
            next_host_buf_id: 0x6000_0001,
            companion_modules: HashMap::new(),
            companion_by_base: HashMap::new(),
            companion_flat_exports: HashMap::new(),
            feature_mgr_ptr: 0,
            global_locale_ptr: 0,
            last_win32_error: 0,
        }
    }

    pub fn reset_fuel(&mut self, budget: u64) {
        self.fuel_remaining = budget;
    }

    /// Registers a relocated companion shared library (`.dll`/`.dylib`/`.so`) so static IAT/GOT/PLT
    /// imports and dynamic `LoadLibrary`/`GetProcAddress`/`dlopen`/`dlsym` calls resolve to it.
    pub fn register_companion_module(&mut self, module_name: &str, image_base: u64, exports: BTreeMap<String, u64>) {
        if module_name != "__primary__" {
            for (sym, &addr) in &exports {
                self.companion_flat_exports.entry(sym.clone()).or_insert(addr);
                let stripped = sym.strip_prefix('_').unwrap_or(sym);
                if !stripped.is_empty() {
                    self.companion_flat_exports.entry(stripped.to_string()).or_insert(addr);
                }
            }
        }
        let stem = normalize_lib_stem(module_name);
        let raw_lower = module_name.rsplit(['/', '\\']).next().unwrap_or(module_name).trim().to_ascii_lowercase();
        self.companion_by_base.insert(image_base, exports.clone());
        if !raw_lower.is_empty() {
            self.companion_modules.insert(raw_lower, (image_base, exports.clone()));
        }
        if !stem.is_empty() {
            self.companion_modules.insert(stem, (image_base, exports));
        }
    }

    fn resolve_companion_symbol(&self, library: &str, sym_name: &str) -> Option<u64> {
        if sym_name.is_empty() {
            return None;
        }
        let raw_lower = library.rsplit(['/', '\\']).next().unwrap_or(library).trim().to_ascii_lowercase();
        let stem = normalize_lib_stem(library);
        for key in [raw_lower.as_str(), stem.as_str()] {
            if !key.is_empty()
                && let Some((_, exports)) = self.companion_modules.get(key)
            {
                if let Some(&addr) = exports.get(sym_name) {
                    return Some(addr);
                }
                let stripped = sym_name.strip_prefix('_').unwrap_or(sym_name);
                if let Some(&addr) = exports.get(stripped) {
                    return Some(addr);
                }
            }
        }
        self.companion_flat_exports.get(sym_name).copied().or_else(|| {
            let stripped = sym_name.strip_prefix('_').unwrap_or(sym_name);
            self.companion_flat_exports.get(stripped).copied()
        })
    }

    /// Registers a host callback thunk and returns its guest callable function pointer address.
    pub fn register_host_callback(&mut self, callback_id: u32) -> u64 {
        let idx = self.thunks.len() as u32;
        self.thunks.push(ThunkBinding::HostCallback(callback_id));
        PagedMemory::thunk_addr(idx)
    }

    fn register_guest_bridge(&mut self, guest_fn_addr: u64) -> u64 {
        let idx = self.thunks.len() as u32;
        self.thunks.push(ThunkBinding::GuestBridge(guest_fn_addr));
        PagedMemory::thunk_addr(idx)
    }

    fn register_const_one_thunk(&mut self) -> u64 {
        let idx = self.thunks.len() as u32;
        self.thunks.push(ThunkBinding::ConstOne);
        PagedMemory::thunk_addr(idx)
    }

    /// Registers or reuses a named CRT/OS import thunk and returns its guest function address.
    pub fn register_crt_import(&mut self, sym_name: &str) -> u64 {
        let normalized = normalize_symbol(sym_name);
        if let Some(&idx) = self.crt_by_name.get(&normalized) {
            return PagedMemory::thunk_addr(idx);
        }
        let idx = self.thunks.len() as u32;
        self.thunks.push(ThunkBinding::Crt(normalized.clone()));
        self.crt_by_name.insert(normalized, idx);
        PagedMemory::thunk_addr(idx)
    }

    /// Binds all PE IAT, Mach-O GOT/stub, or ELF GOT/PLT entries in `imports` to companion DLL
    /// exports first, falling back to sandboxed CRT/OS thunks.
    pub fn bind_imports(&mut self, imports: &[ImportSymbol]) -> Result<()> {
        for imp in imports {
            if matches!(imp.name.as_str(), "__stack_chk_guard" | "___stack_chk_guard" | "_fltused") {
                let guard = self.mem.heap_alloc(16, true)?;
                self.mem.write_u64(guard, 0x0000_0ACE_CAFE_BEEF)?;
                let slot = imp.slot_addr & !(1u64 << 62);
                self.mem.write_u64(slot, guard)?;
                continue;
            }
            let target_ptr = self.resolve_companion_symbol(&imp.library, &imp.name).unwrap_or_else(|| self.register_crt_import(&imp.name));
            if (imp.slot_addr & (1u64 << 62)) != 0 {
                let stub_addr = imp.slot_addr & !(1u64 << 62);
                let branch_target =
                    if self.arch == GuestArch::AArch64 && ((target_ptr >> 16) & 0xFFFF) != 0 { self.register_guest_bridge(target_ptr) } else { target_ptr };
                self.write_direct_stub_branch(stub_addr, branch_target)?;
            } else {
                self.mem.write_u64(imp.slot_addr, target_ptr)?;
            }
        }
        Ok(())
    }

    fn write_direct_stub_branch(&mut self, stub_addr: u64, thunk_ptr: u64) -> Result<()> {
        match self.arch {
            GuestArch::AArch64 => {
                let lo16 = (thunk_ptr & 0xFFFF) as u32;
                let hi16 = ((thunk_ptr >> 32) & 0xFFFF) as u32;
                let movz = 0xD280_0010 | (lo16 << 5);
                let movk = 0xF2C0_0010 | (hi16 << 5);
                let br_x16 = 0xD61F_0200u32;
                self.mem.write_u32(stub_addr, movz)?;
                self.mem.write_u32(stub_addr + 4, movk)?;
                self.mem.write_u32(stub_addr + 8, br_x16)?;
            }
            GuestArch::X86_64 => {
                let mut code = [0u8; 12];
                code[0] = 0x48;
                code[1] = 0xB8;
                code[2..10].copy_from_slice(&thunk_ptr.to_le_bytes());
                code[10] = 0xFF;
                code[11] = 0xE0;
                self.mem.write_bytes(stub_addr, &code)?;
            }
        }
        Ok(())
    }

    /// Calls `DllMain(image_base, DLL_PROCESS_ATTACH = 1, 0)` if the PE image has an entrypoint.
    pub fn run_dll_attach(&mut self, image_base: u64, dll_entry: Option<u64>) -> Result<()> {
        let Some(entry) = dll_entry else { return Ok(()) };
        let mut noop = NoopHostHandler;
        let _ = self.call_guest(entry, &[image_base, 1, 0], &mut noop)?;
        Ok(())
    }

    /// Invokes a guest function `fn_addr` with up to 6 integer/pointer arguments and returns `RAX`/`X0`.
    pub fn call_guest(&mut self, fn_addr: u64, args: &[u64], handler: &mut dyn HostCallbackHandler) -> Result<u64> {
        if self.call_depth >= self.limits.max_call_depth {
            return Err(PluginHostError::Limit("guest call recursion depth exceeded".into()));
        }
        let depth = self.call_depth;
        let sp_base = super::mem::STACK_TOP - (depth as u64) * 0x8000 - 0x100;
        self.call_depth += 1;
        let res = match self.arch {
            GuestArch::X86_64 => {
                let mut cpu = X64Cpu::new_call(self.os, fn_addr, sp_base, args, &mut self.mem)?;
                cpu.run(self, handler)
            }
            GuestArch::AArch64 => {
                let mut cpu = Arm64Cpu::new_call(fn_addr, sp_base, args, &mut self.mem)?;
                cpu.run(self, handler)
            }
        };
        self.call_depth -= 1;
        res
    }

    /// Invokes a guest function that takes floating-point arguments (`double f(double, ...)` for C++ `.xll` UDFs).
    pub fn call_guest_f64(&mut self, fn_addr: u64, fargs: &[f64], handler: &mut dyn HostCallbackHandler) -> Result<f64> {
        if self.call_depth >= self.limits.max_call_depth {
            return Err(PluginHostError::Limit("guest call recursion depth exceeded".into()));
        }
        let depth = self.call_depth;
        let sp_base = super::mem::STACK_TOP - (depth as u64) * 0x8000 - 0x100;
        self.call_depth += 1;
        let res = match self.arch {
            GuestArch::X86_64 => {
                let mut cpu = X64Cpu::new_call(self.os, fn_addr, sp_base, &[], &mut self.mem)?;
                for (i, &v) in fargs.iter().take(4).enumerate() {
                    cpu.xmm[i] = u128::from(v.to_bits());
                    if self.os == GuestOs::Windows {
                        // Win64 varargs/shadow convention also mirrors XMM0..3 in RCX/RDX/R8/R9.
                        let reg_idx = [1usize, 2, 8, 9][i];
                        cpu.gpr[reg_idx] = v.to_bits();
                    }
                }
                let _ = cpu.run(self, handler)?;
                Ok(f64::from_bits(cpu.xmm[0] as u64))
            }
            GuestArch::AArch64 => {
                let mut cpu = Arm64Cpu::new_call(fn_addr, sp_base, &[], &mut self.mem)?;
                for (i, &v) in fargs.iter().take(8).enumerate() {
                    cpu.v[i] = u128::from(v.to_bits());
                }
                let _ = cpu.run(self, handler)?;
                Ok(f64::from_bits(cpu.v[0] as u64))
            }
        };
        self.call_depth -= 1;
        res
    }

    pub(crate) fn dispatch_thunk(&mut self, thunk_idx: u32, args: [u64; 12], fargs: [f64; 4], handler: &mut dyn HostCallbackHandler) -> Result<ThunkOutcome> {
        let binding = self.thunks.get(thunk_idx as usize).cloned().ok_or_else(|| PluginHostError::CpuTrap(format!("unregistered thunk index {thunk_idx}")))?;
        let outcome = match binding {
            ThunkBinding::HostCallback(cb_id) => self.invoke_host_thunk_bridge(cb_id, args, fargs, handler)?,
            ThunkBinding::Crt(name) => self.exec_crt_shim(&name, args, fargs)?,
            ThunkBinding::GuestBridge(fn_addr) => {
                let ret = self.call_guest(fn_addr, &args[..6], handler)?;
                ThunkOutcome::Int(ret)
            }
            ThunkBinding::ConstOne => ThunkOutcome::Int(1),
        };
        match outcome {
            ThunkOutcome::InitTerm { start, end, return_status } => {
                let mut cur = start;
                while cur < end && cur.saturating_sub(start) < 8192 {
                    let fp = self.mem.read_u64(cur)?;
                    if fp != 0 {
                        let r = self.call_guest(fp, &[], handler)?;
                        if return_status && (r as i32) != 0 {
                            return Ok(ThunkOutcome::Int(r));
                        }
                    }
                    cur += 8;
                }
                Ok(ThunkOutcome::Int(0))
            }
            ThunkOutcome::PiThreadsDoAll { worker_fn, handle } => {
                if let Some(pool) = self.pi_threads.get(&handle).cloned()
                    && worker_fn != 0
                {
                    for idx in 0..pool.num_threads {
                        let p = pool.params_ptr + u64::from(idx) * (pool.param_size as u64);
                        let _ = self.call_guest(worker_fn, &[p], handler)?;
                    }
                }
                Ok(ThunkOutcome::Int(1))
            }
            ThunkOutcome::DialogBox { dlg_proc, init_param } => {
                if dlg_proc != 0 {
                    // WM_INITDIALOG (0x0110), then WM_COMMAND (0x0111) with IDOK (1)
                    let _ = self.call_guest(dlg_proc, &[PSEUDO_HWND, 0x0110, 0, init_param], handler)?;
                    let _ = self.call_guest(dlg_proc, &[PSEUDO_HWND, 0x0111, 1, 0], handler)?;
                }
                Ok(ThunkOutcome::Int(1))
            }
            ThunkOutcome::Abort(reason) => Err(PluginHostError::CpuTrap(reason)),
            other => Ok(other),
        }
    }

    fn invoke_host_thunk_bridge(&mut self, cb_id: u32, args: [u64; 12], fargs: [f64; 4], handler: &mut dyn HostCallbackHandler) -> Result<ThunkOutcome> {
        let mut scratch_mem = PagedMemory::new(64);
        std::mem::swap(&mut self.mem, &mut scratch_mem);
        let mut ctx = ThunkCallCtx { arch: self.arch, os: self.os, args, fargs, mem: &mut scratch_mem };
        let res = handler.invoke_host_thunk(cb_id, &mut ctx, self);
        std::mem::swap(&mut self.mem, &mut scratch_mem);
        res
    }

    fn read_wide_string(&self, addr: u64, max_chars: usize) -> Result<String> {
        if addr == 0 {
            return Ok(String::new());
        }
        let mut units = Vec::new();
        for i in 0..max_chars {
            let u = self.mem.read_u16(addr + (i as u64) * 2)?;
            if u == 0 {
                break;
            }
            units.push(u);
        }
        Ok(String::from_utf16_lossy(&units))
    }

    fn resolve_module_handle(&self, mod_name: &str) -> u64 {
        let trimmed = mod_name.trim();
        if trimmed.is_empty() {
            return self.companion_modules.get("__primary__").map_or(SYNTHETIC_OS_MODULE_HANDLE, |(b, _)| *b);
        }
        let raw_lower = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed).to_ascii_lowercase();
        if let Some((base, _)) = self.companion_modules.get(&raw_lower) {
            return *base;
        }
        let stem = normalize_lib_stem(trimmed);
        if let Some((base, _)) = self.companion_modules.get(&stem) {
            return *base;
        }
        SYNTHETIC_OS_MODULE_HANDLE
    }

    fn resolve_proc_address(&mut self, hmod: u64, proc_arg: u64) -> Result<u64> {
        if proc_arg == 0 {
            return Ok(0);
        }
        // Win32 MAKEINTRESOURCE / ordinal < 0x10000
        let sym = if proc_arg < 0x1_0000 { format!("#{proc_arg}") } else { self.mem.read_cstring(proc_arg, 512)? };
        if sym.is_empty() {
            return Ok(0);
        }
        if let Some(exports) = self.companion_by_base.get(&hmod) {
            if let Some(&addr) = exports.get(&sym) {
                return Ok(addr);
            }
            let stripped = sym.strip_prefix('_').unwrap_or(&sym);
            if let Some(&addr) = exports.get(stripped) {
                return Ok(addr);
            }
        }
        if let Some(&addr) = self.companion_flat_exports.get(&sym) {
            return Ok(addr);
        }
        Ok(self.register_crt_import(&sym))
    }

    fn ensure_feature_manager(&mut self) -> Result<u64> {
        if self.feature_mgr_ptr != 0 {
            return Ok(self.feature_mgr_ptr);
        }
        let one_fn = self.register_const_one_thunk();
        let vtbl = self.mem.heap_alloc(32 * 8, true)?;
        for i in 0..32u64 {
            self.mem.write_u64(vtbl + i * 8, one_fn)?;
        }
        let obj = self.mem.heap_alloc(32, true)?;
        self.mem.write_u64(obj, vtbl)?;
        self.feature_mgr_ptr = obj;
        Ok(obj)
    }

    fn ensure_global_locale(&mut self) -> Result<u64> {
        if self.global_locale_ptr != 0 {
            return Ok(self.global_locale_ptr);
        }
        let loc = self.mem.heap_alloc(128, true)?;
        self.global_locale_ptr = loc;
        Ok(loc)
    }

    fn exec_crt_shim(&mut self, name: &str, args: [u64; 12], fargs: [f64; 4]) -> Result<ThunkOutcome> {
        if let Some(m) = exec_math_shim(name, fargs) {
            return Ok(m);
        }
        match name {
            // Standard C/C++ heap & memory
            "malloc" | "??2@YAPEAX_K@Z" | "??_U@YAPEAX_K@Z" | "_Znwm" | "_Znam" | "SPAllocate" => {
                Ok(ThunkOutcome::Int(self.mem.heap_alloc(args[0] as usize, false)?))
            }
            "calloc" => {
                let total = (args[0] as usize).saturating_mul(args[1] as usize);
                Ok(ThunkOutcome::Int(self.mem.heap_alloc(total, true)?))
            }
            "realloc" => Ok(ThunkOutcome::Int(self.mem.heap_realloc(args[0], args[1] as usize)?)),
            "posix_memalign" => {
                let align = (args[1] as usize).max(16);
                let sz = (args[2] as usize).saturating_add(align);
                let raw = self.mem.heap_alloc(sz, false)?;
                let aligned = (raw.saturating_add((align - 1) as u64)) & !((align as u64) - 1);
                if args[0] != 0 {
                    self.mem.write_u64(args[0], aligned)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            "aligned_alloc" | "memalign" | "_aligned_malloc" => {
                let (sz, align) =
                    if name == "_aligned_malloc" { (args[0] as usize, (args[1] as usize).max(16)) } else { (args[1] as usize, (args[0] as usize).max(16)) };
                let raw = self.mem.heap_alloc(sz.saturating_add(align), false)?;
                let aligned = (raw.saturating_add((align - 1) as u64)) & !((align as u64) - 1);
                Ok(ThunkOutcome::Int(aligned))
            }
            "__cxa_guard_acquire" => {
                let need_init = args[0] != 0 && self.mem.read_u8(args[0]).unwrap_or(1) == 0;
                Ok(ThunkOutcome::Int(u64::from(need_init)))
            }
            "__cxa_guard_release" => {
                if args[0] != 0 {
                    self.mem.write_u8(args[0], 1)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            "__cxa_guard_abort" => {
                if args[0] != 0 {
                    self.mem.write_u8(args[0], 0)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            "free" | "_aligned_free" | "??3@YAXPEAX@Z" | "??3@YAXPEAX_K@Z" | "??_V@YAXPEAX@Z" | "??_V@YAXPEAX_K@Z" | "_ZdlPv" | "_ZdaPv" | "PrDisposePtr"
            | "CoTaskMemFree" => {
                self.mem.heap_free(args[0]);
                Ok(ThunkOutcome::Int(0))
            }
            "CoTaskMemAlloc" => Ok(ThunkOutcome::Int(self.mem.heap_alloc(args[0] as usize, true)?)),
            "CoTaskMemRealloc" => Ok(ThunkOutcome::Int(self.mem.heap_realloc(args[0], args[1] as usize)?)),
            "VirtualAlloc" => {
                let sz = (args[1] as usize).max(4096);
                Ok(ThunkOutcome::Int(self.mem.heap_alloc(sz, true)?))
            }
            "VirtualFree" => {
                self.mem.heap_free(args[0]);
                Ok(ThunkOutcome::Int(1))
            }
            "GetProcessHeap" => Ok(ThunkOutcome::Int(PSEUDO_HEAP)),
            "HeapAlloc" => {
                let zeroed = (args[1] & 0x08) != 0; // HEAP_ZERO_MEMORY
                Ok(ThunkOutcome::Int(self.mem.heap_alloc(args[2] as usize, zeroed)?))
            }
            "HeapReAlloc" => Ok(ThunkOutcome::Int(self.mem.heap_realloc(args[2], args[3] as usize)?)),
            "HeapFree" => {
                self.mem.heap_free(args[2]);
                Ok(ThunkOutcome::Int(1))
            }
            "HeapSize" => Ok(ThunkOutcome::Int(self.mem.ptr_size(args[2]) as u64)),
            "GlobalAlloc" | "LocalAlloc" => {
                let zeroed = (args[0] & 0x0040) != 0;
                Ok(ThunkOutcome::Int(self.mem.heap_alloc(args[1] as usize, zeroed)?))
            }
            "GlobalLock" | "LocalLock" => Ok(ThunkOutcome::Int(args[0])),
            "GlobalUnlock" | "LocalUnlock" => Ok(ThunkOutcome::Int(1)),
            "GlobalFree" | "LocalFree" => {
                self.mem.heap_free(args[0]);
                Ok(ThunkOutcome::Int(0))
            }
            // Dynamic linker APIs (Win32 LoadLibrary/GetProcAddress & POSIX dlopen/dlsym)
            "LoadLibraryA" | "LoadLibraryExA" | "GetModuleHandleA" | "dlopen" => {
                let mod_name = if args[0] == 0 { String::new() } else { self.mem.read_cstring(args[0], 512)? };
                Ok(ThunkOutcome::Int(self.resolve_module_handle(&mod_name)))
            }
            "LoadLibraryW" | "LoadLibraryExW" | "GetModuleHandleW" => {
                let mod_name = self.read_wide_string(args[0], 512)?;
                Ok(ThunkOutcome::Int(self.resolve_module_handle(&mod_name)))
            }
            "GetModuleHandleExA" => {
                let mod_name = if args[1] == 0 { String::new() } else { self.mem.read_cstring(args[1], 512)? };
                let h = self.resolve_module_handle(&mod_name);
                if args[2] != 0 {
                    self.mem.write_u64(args[2], h)?;
                }
                Ok(ThunkOutcome::Int(1))
            }
            "GetModuleHandleExW" => {
                let mod_name = self.read_wide_string(args[1], 512)?;
                let h = self.resolve_module_handle(&mod_name);
                if args[2] != 0 {
                    self.mem.write_u64(args[2], h)?;
                }
                Ok(ThunkOutcome::Int(1))
            }
            "GetProcAddress" | "dlsym" => Ok(ThunkOutcome::Int(self.resolve_proc_address(args[0], args[1])?)),
            "FreeLibrary" => Ok(ThunkOutcome::Int(1)),
            "dlclose" => Ok(ThunkOutcome::Int(0)),
            "GetModuleFileNameA" => {
                if args[1] != 0 && args[2] > 0 {
                    let s = b"C:\\ArtCraft\\PlugIns\\plugin.dll\0";
                    let n = s.len().min(args[2] as usize);
                    self.mem.write_bytes(args[1], &s[..n])?;
                    self.mem.write_u8(args[1] + (n - 1) as u64, 0)?;
                    return Ok(ThunkOutcome::Int((n - 1) as u64));
                }
                Ok(ThunkOutcome::Int(0))
            }
            "GetModuleFileNameW" => {
                if args[1] != 0 && args[2] > 0 {
                    let units: Vec<u16> = "C:\\ArtCraft\\PlugIns\\plugin.dll".encode_utf16().collect();
                    let cap = (args[2] as usize).saturating_sub(1);
                    let n = units.len().min(cap);
                    for (i, &u) in units[..n].iter().enumerate() {
                        self.mem.write_u16(args[1] + (i as u64) * 2, u)?;
                    }
                    self.mem.write_u16(args[1] + (n as u64) * 2, 0)?;
                    return Ok(ThunkOutcome::Int(n as u64));
                }
                Ok(ThunkOutcome::Int(0))
            }
            // Memory & string operations
            "memcpy" | "memmove" | "__memcpy_chk" | "__memmove_chk" => {
                let len = (args[2] as usize).min(64 << 20);
                if len > 0 && args[0] != args[1] {
                    let data = self.mem.read_vec(args[1], len)?;
                    self.mem.write_bytes(args[0], &data)?;
                }
                Ok(ThunkOutcome::Int(args[0]))
            }
            "memset" | "__memset_chk" => {
                let len = (args[2] as usize).min(64 << 20);
                self.mem.fill_byte(args[0], (args[1] & 0xFF) as u8, len)?;
                Ok(ThunkOutcome::Int(args[0]))
            }
            "memcmp" => {
                let len = (args[2] as usize).min(1 << 20);
                let a = self.mem.read_vec(args[0], len)?;
                let b = self.mem.read_vec(args[1], len)?;
                let ord = a.cmp(&b) as i32;
                Ok(ThunkOutcome::Int(ord as i64 as u64))
            }
            "strlen" => {
                let s = self.mem.read_cstring(args[0], 65536)?;
                Ok(ThunkOutcome::Int(s.len() as u64))
            }
            "wcslen" => {
                let s = self.read_wide_string(args[0], 65536)?;
                Ok(ThunkOutcome::Int(s.encode_utf16().count() as u64))
            }
            "strcmp" => {
                let a = self.mem.read_cstring(args[0], 4096)?;
                let b = self.mem.read_cstring(args[1], 4096)?;
                Ok(ThunkOutcome::Int((a.cmp(&b) as i32) as i64 as u64))
            }
            "strncmp" => {
                let n = (args[2] as usize).min(4096);
                let a = self.mem.read_cstring(args[0], n)?;
                let b = self.mem.read_cstring(args[1], n)?;
                let al = &a.as_bytes()[..a.len().min(n)];
                let bl = &b.as_bytes()[..b.len().min(n)];
                Ok(ThunkOutcome::Int((al.cmp(bl) as i32) as i64 as u64))
            }
            "strcpy" => {
                let s = self.mem.read_cstring(args[1], 4096)?;
                self.mem.write_bytes(args[0], s.as_bytes())?;
                self.mem.write_u8(args[0] + s.len() as u64, 0)?;
                Ok(ThunkOutcome::Int(args[0]))
            }
            "strncpy" => {
                let n = (args[2] as usize).min(65536);
                let s = self.mem.read_cstring(args[1], n)?;
                let copy_len = s.len().min(n);
                self.mem.write_bytes(args[0], &s.as_bytes()[..copy_len])?;
                if n > copy_len {
                    self.mem.zero_fill(args[0] + copy_len as u64, n - copy_len)?;
                }
                Ok(ThunkOutcome::Int(args[0]))
            }
            "strcpy_s" => {
                let dst_sz = (args[1] as usize).min(65536);
                if args[0] != 0 && dst_sz > 0 {
                    let s = self.mem.read_cstring(args[2], dst_sz.saturating_sub(1))?;
                    let copy_len = s.len().min(dst_sz - 1);
                    self.mem.write_bytes(args[0], &s.as_bytes()[..copy_len])?;
                    self.mem.write_u8(args[0] + copy_len as u64, 0)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            "strncpy_s" => {
                let dst_sz = (args[1] as usize).min(65536);
                let count = (args[3] as usize).min(dst_sz.saturating_sub(1));
                if args[0] != 0 && dst_sz > 0 {
                    let s = self.mem.read_cstring(args[2], count)?;
                    let copy_len = s.len().min(count);
                    self.mem.write_bytes(args[0], &s.as_bytes()[..copy_len])?;
                    self.mem.write_u8(args[0] + copy_len as u64, 0)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            "MultiByteToWideChar" => {
                // MultiByteToWideChar(CodePage, dwFlags, lpMultiByteStr, cbMultiByte, lpWideCharStr, cchWideChar)
                if args[2] == 0 {
                    return Ok(ThunkOutcome::Int(0));
                }
                let src = if (args[3] as i32) < 0 {
                    let s = self.mem.read_cstring(args[2], 65536)?;
                    let mut u: Vec<u16> = s.encode_utf16().collect();
                    u.push(0);
                    u
                } else {
                    let b = self.mem.read_vec(args[2], (args[3] as usize).min(65536))?;
                    String::from_utf8_lossy(&b).encode_utf16().collect()
                };
                let out_cap = args[5] as usize;
                if args[4] != 0 && out_cap > 0 {
                    let n = src.len().min(out_cap);
                    for (i, &u) in src[..n].iter().enumerate() {
                        self.mem.write_u16(args[4] + (i as u64) * 2, u)?;
                    }
                    Ok(ThunkOutcome::Int(n as u64))
                } else {
                    Ok(ThunkOutcome::Int(src.len() as u64))
                }
            }
            "WideCharToMultiByte" => {
                // WideCharToMultiByte(CodePage, dwFlags, lpWideCharStr, cchWideChar, lpMultiByteStr, cbMultiByte, ...)
                if args[2] == 0 {
                    return Ok(ThunkOutcome::Int(0));
                }
                let utf8 = if (args[3] as i32) < 0 {
                    let mut s = self.read_wide_string(args[2], 65536)?.into_bytes();
                    s.push(0);
                    s
                } else {
                    let count = (args[3] as usize).min(65536);
                    let mut units = Vec::with_capacity(count);
                    for i in 0..count {
                        units.push(self.mem.read_u16(args[2] + (i as u64) * 2)?);
                    }
                    String::from_utf16_lossy(&units).into_bytes()
                };
                // On Win64 args[4] = lpMultiByteStr, args[5] = cbMultiByte (extracted by x86_64 stack args)
                let out_cap = args[5] as usize;
                if args[4] != 0 && out_cap > 0 {
                    let n = utf8.len().min(out_cap);
                    self.mem.write_bytes(args[4], &utf8[..n])?;
                    Ok(ThunkOutcome::Int(n as u64))
                } else {
                    Ok(ThunkOutcome::Int(utf8.len() as u64))
                }
            }
            "_Init_thread_header" => {
                if args[0] != 0 && self.mem.read_i32(args[0]).unwrap_or(0) == 0 {
                    self.mem.write_i32(args[0], -1)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            "_Init_thread_footer" => {
                if args[0] != 0 {
                    self.mem.write_i32(args[0], i32::MIN + 1)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            "_Init_thread_abort" => {
                if args[0] != 0 {
                    self.mem.write_i32(args[0], 0)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            _ => self.exec_adobe_and_os_shim(name, args, fargs),
        }
    }

    fn exec_adobe_and_os_shim(&mut self, name: &str, args: [u64; 12], fargs: [f64; 4]) -> Result<ThunkOutcome> {
        match name {
            // MSVCP140 C++ standard library shims
            "??0_Lockit@std@@QEAA@H@Z" | "??0_Lockit@std@@QEAA@XZ" => Ok(ThunkOutcome::Int(args[0])),
            "??1_Lockit@std@@QEAA@XZ" => Ok(ThunkOutcome::Int(0)),
            "?_Getgloballocale@locale@std@@CAPEAV_Locimp@12@XZ" => Ok(ThunkOutcome::Int(self.ensure_global_locale()?)),
            "?good@ios_base@std@@QEBA_NXZ" => Ok(ThunkOutcome::Int(1)),
            "?flags@ios_base@std@@QEBAHXZ" => Ok(ThunkOutcome::Int(0x0201)),
            "?width@ios_base@std@@QEBA_JXZ" | "?width@ios_base@std@@QEAA_J_J@Z" => Ok(ThunkOutcome::Int(0)),
            "_CxxThrowException"
            | "__cxa_throw"
            | "?_Xlength_error@std@@YAXPEBD@Z"
            | "?_Xout_of_range@std@@YAXPEBD@Z"
            | "?_Xbad_alloc@std@@YAXXZ"
            | "?_Xbad_function_call@std@@YAXXZ"
            | "?_Throw_Cpp_error@std@@YAXH@Z"
            | "abort"
            | "_invoke_watson"
            | "__fastfail" => Ok(ThunkOutcome::Abort(format!("guest C++ runtime abort/exception via `{name}`"))),
            // Photoshop PLUGIN.dll exports
            "NewPtr" | "NewPtrClear" => {
                let zeroed = name == "NewPtrClear";
                Ok(ThunkOutcome::Int(self.mem.heap_alloc(args[0] as usize, zeroed)?))
            }
            "DisposePtr" => {
                self.mem.heap_free(args[0]);
                Ok(ThunkOutcome::Int(0))
            }
            "GetPtrSize" => Ok(ThunkOutcome::Int(self.mem.ptr_size(args[0]) as u64)),
            "NewHandle" | "NewHandleClear" => {
                let zeroed = name == "NewHandleClear";
                Ok(ThunkOutcome::Int(self.mem.new_handle(args[0] as usize, zeroed)?))
            }
            "DisposeHandle" => {
                self.mem.dispose_handle(args[0]);
                Ok(ThunkOutcome::Int(0))
            }
            "GetHandleSize" => Ok(ThunkOutcome::Int(self.mem.handle_size(args[0]) as u64)),
            "SetHandleSize" => {
                self.mem.resize_handle(args[0], args[1] as usize)?;
                Ok(ThunkOutcome::Int(0))
            }
            "HLock" => Ok(ThunkOutcome::Int(self.mem.lock_handle(args[0])?)),
            "HUnlock" => {
                self.mem.unlock_handle(args[0]);
                Ok(ThunkOutcome::Int(0))
            }
            "WarnHostAdvanceStateAvailable" | "WarnHostBufferProcsAvailable" | "HostAdvanceStateAvailable" | "HostBufferProcsAvailable" => {
                Ok(ThunkOutcome::Int(1))
            }
            "FixRatio" => {
                let numer = i64::from(args[0] as i16);
                let denom = i64::from(args[1] as i16);
                let res = if denom == 0 { 0i32 } else { ((numer << 16) / denom) as i32 };
                Ok(ThunkOutcome::Int(res as i64 as u64))
            }
            "HostAllocateBuffer" => {
                // OSErr HostAllocateBuffer(BufferProcs* procs, const int32 inSize, BufferID* outBufferID)
                let (size, out_ptr) = if args[2] != 0 { (args[1] as usize, args[2]) } else { (args[0] as usize, args[1]) };
                let data_ptr = self.mem.heap_alloc(size.max(16), true)?;
                let id = self.next_host_buf_id;
                self.next_host_buf_id += 1;
                self.host_buffers.insert(id, data_ptr);
                if out_ptr != 0 {
                    self.mem.write_u64(out_ptr, id)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            "HostLockBuffer" => {
                // Ptr HostLockBuffer(BufferProcs* procs, const BufferID inBufferID, Boolean inMoveHigh)
                let id = if self.host_buffers.contains_key(&args[1]) { args[1] } else { args[0] };
                let ptr = self.host_buffers.get(&id).copied().unwrap_or(id);
                Ok(ThunkOutcome::Int(ptr))
            }
            "HostUnlockBuffer" | "HostFreeBuffer" => {
                if name == "HostFreeBuffer" {
                    let id = if self.host_buffers.contains_key(&args[1]) { args[1] } else { args[0] };
                    self.host_buffers.remove(&id);
                }
                Ok(ThunkOutcome::Int(0))
            }
            "PIThreadsInitWithThreadCount" => {
                let param_size = (args[0] as usize).clamp(8, 4096);
                let num_threads = 1u16;
                let params_ptr = self.mem.heap_alloc(param_size * usize::from(num_threads), true)?;
                let handle = self.next_pi_thread_id;
                self.next_pi_thread_id += 1;
                self.pi_threads.insert(handle, PiThreadPool { num_threads, params_ptr, param_size });
                Ok(ThunkOutcome::Int(handle))
            }
            "PIThreadsGetNumThreads" => {
                let n = self.pi_threads.get(&args[0]).map_or(1, |p| p.num_threads);
                Ok(ThunkOutcome::Int(u64::from(n)))
            }
            "PIThreadsGetParamsPtr" => {
                if let Some(pool) = self.pi_threads.get(&args[0]) {
                    let idx = (args[1] as usize).min(usize::from(pool.num_threads.saturating_sub(1)));
                    Ok(ThunkOutcome::Int(pool.params_ptr + (idx * pool.param_size) as u64))
                } else {
                    Ok(ThunkOutcome::Int(0))
                }
            }
            "PIThreadsDoAll" => {
                let worker_fn = if args[2] != 0 { args[2] } else { args[0] };
                Ok(ThunkOutcome::PiThreadsDoAll { worker_fn, handle: args[1] })
            }
            "PIThreadsEndThreads" => {
                self.pi_threads.remove(&args[0]);
                Ok(ThunkOutcome::Int(1))
            }
            // Illustrator SPBasic.dll & AIFM.dll exports
            "?SPBasicAllocateBlock@ai@@YAH_KPEAPEAX@Z" | "?SPSubAllocateBlock@ai@@YAH_KPEAPEAX@Z" => {
                let ptr = self.mem.heap_alloc(args[0] as usize, true)?;
                if args[1] != 0 {
                    self.mem.write_u64(args[1], ptr)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            "?SPBasicFreeBlock@ai@@YAHPEAX@Z" | "?SPSubFreeBlock@ai@@YAHPEAX@Z" => {
                self.mem.heap_free(args[0]);
                Ok(ThunkOutcome::Int(0))
            }
            "?SPBasicReallocateBlock@ai@@YAHPEAX_KPEAPEAX@Z" => {
                let ptr = self.mem.heap_realloc(args[0], args[1] as usize)?;
                if args[2] != 0 {
                    self.mem.write_u64(args[2], ptr)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            "?GetFeatureManager@ai@@YAPEAVIFeatureManager@1@XZ" => Ok(ThunkOutcome::Int(self.ensure_feature_manager()?)),
            // After Effects PF.dll & U.dll exports
            "PF_GetEffectWorldDepth" => {
                let depth = if args[0] != 0 {
                    let flags = self.mem.read_u32(args[0] + 4).unwrap_or(0);
                    if (flags & (1 << 25)) != 0 {
                        32u64
                    } else if (flags & (1 << 24)) != 0 {
                        16u64
                    } else {
                        8u64
                    }
                } else {
                    8u64
                };
                Ok(ThunkOutcome::Int(depth))
            }
            "U_CopyString" => {
                if args[0] != 0 && args[1] != 0 {
                    let max_len = (args[2] as usize).clamp(1, 4096);
                    let s = self.mem.read_cstring(args[0], max_len.saturating_sub(1))?;
                    let n = s.len().min(max_len.saturating_sub(1));
                    self.mem.write_bytes(args[1], &s.as_bytes()[..n])?;
                    self.mem.write_u8(args[1] + n as u64, 0)?;
                }
                Ok(ThunkOutcome::Int(args[1]))
            }
            "U_LongSwap" => Ok(ThunkOutcome::Int(u64::from((args[0] as u32).swap_bytes()))),
            "M_RoundDouble" => Ok(ThunkOutcome::Int(fargs[0].round() as i32 as i64 as u64)),
            _ => self.exec_win32_os_shim(name, args),
        }
    }

    fn exec_win32_os_shim(&mut self, name: &str, args: [u64; 12]) -> Result<ThunkOutcome> {
        match name {
            // Win32 USER32 / GDI32 / ADVAPI32 / OLE32 headless runtime shims
            "GetActiveWindow" | "GetDesktopWindow" | "GetForegroundWindow" | "GetParent" | "GetDlgItem" => Ok(ThunkOutcome::Int(PSEUDO_HWND)),
            "GetDC" | "GetWindowDC" | "CreateCompatibleDC" => Ok(ThunkOutcome::Int(PSEUDO_HDC)),
            "ReleaseDC" | "DeleteDC" | "DeleteObject" | "SelectObject" | "SaveDC" | "RestoreDC" | "ShowWindow" | "UpdateWindow" | "EndDialog"
            | "DestroyWindow" | "MessageBeep" => Ok(ThunkOutcome::Int(1)),
            "MessageBoxA" | "MessageBoxW" | "MessageBoxExA" | "MessageBoxExW" => Ok(ThunkOutcome::Int(1)), // IDOK
            "DialogBoxParamA" | "DialogBoxParamW" | "DialogBoxIndirectParamA" | "DialogBoxIndirectParamW" => {
                // DialogBoxParam(hInstance, lpTemplate, hWndParent, lpDialogFunc, dwInitParam)
                Ok(ThunkOutcome::DialogBox { dlg_proc: args[3], init_param: args[4] })
            }
            "GetDeviceCaps" => {
                let val = match args[1] as i32 {
                    8 => 1920,     // HORZRES
                    10 => 1080,    // VERTRES
                    12 => 32,      // BITSPIXEL
                    14 => 1,       // PLANES
                    88 | 90 => 96, // LOGPIXELSX / LOGPIXELSY
                    _ => 1,
                };
                Ok(ThunkOutcome::Int(val as u64))
            }
            "GetClientRect" | "GetWindowRect" => {
                if args[1] != 0 {
                    self.mem.write_i32(args[1], 0)?;
                    self.mem.write_i32(args[1] + 4, 0)?;
                    self.mem.write_i32(args[1] + 8, 1920)?;
                    self.mem.write_i32(args[1] + 12, 1080)?;
                }
                Ok(ThunkOutcome::Int(1))
            }
            "GetCursorPos" => {
                if args[0] != 0 {
                    self.mem.write_i32(args[0], 0)?;
                    self.mem.write_i32(args[0] + 4, 0)?;
                }
                Ok(ThunkOutcome::Int(1))
            }
            "GetMonitorInfoA" | "GetMonitorInfoW" => {
                if args[1] != 0 {
                    // MONITORINFO: cbSize (4), rcMonitor (16), rcWork (16), dwFlags (4)
                    self.mem.write_i32(args[1] + 4, 0)?;
                    self.mem.write_i32(args[1] + 8, 0)?;
                    self.mem.write_i32(args[1] + 12, 1920)?;
                    self.mem.write_i32(args[1] + 16, 1080)?;
                    self.mem.write_i32(args[1] + 20, 0)?;
                    self.mem.write_i32(args[1] + 24, 0)?;
                    self.mem.write_i32(args[1] + 28, 1920)?;
                    self.mem.write_i32(args[1] + 32, 1080)?;
                    self.mem.write_u32(args[1] + 36, 1)?; // MONITORINFOF_PRIMARY
                }
                Ok(ThunkOutcome::Int(1))
            }
            // Win32 Registry APIs MUST return ERROR_FILE_NOT_FOUND (2) rather than 0 (ERROR_SUCCESS)!
            "RegOpenKeyA" | "RegOpenKeyW" | "RegOpenKeyExA" | "RegOpenKeyExW" | "RegQueryValueA" | "RegQueryValueW" | "RegQueryValueExA"
            | "RegQueryValueExW" | "RegGetValueA" | "RegGetValueW" | "RegEnumKeyExA" | "RegEnumKeyExW" | "RegEnumValueA" | "RegEnumValueW" => {
                Ok(ThunkOutcome::Int(2))
            }
            "RegCreateKeyExA" | "RegCreateKeyExW" | "RegSetValueExA" | "RegSetValueExW" | "RegCloseKey" | "RegDeleteKeyA" | "RegDeleteKeyW"
            | "RegDeleteValueA" | "RegDeleteValueW" => Ok(ThunkOutcome::Int(0)),
            // Win32 / UCRT initialization, system info & threading shims
            "_initterm" => Ok(ThunkOutcome::InitTerm { start: args[0], end: args[1], return_status: false }),
            "_initterm_e" => Ok(ThunkOutcome::InitTerm { start: args[0], end: args[1], return_status: true }),
            "InitializeSListHead" => {
                if args[0] != 0 {
                    self.mem.zero_fill(args[0], 16)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            "GetSystemInfo" | "GetNativeSystemInfo" => {
                if args[0] != 0 {
                    self.mem.zero_fill(args[0], 48)?;
                    self.mem.write_u16(args[0], 9)?; // PROCESSOR_ARCHITECTURE_AMD64
                    self.mem.write_u32(args[0] + 4, 4096)?; // dwPageSize
                    self.mem.write_u64(args[0] + 8, 0x0001_0000)?; // lpMinimumApplicationAddress
                    self.mem.write_u64(args[0] + 16, 0x0000_7FFF_FFFE_FFFF)?; // lpMaximumApplicationAddress
                    self.mem.write_u64(args[0] + 24, 0xFF)?; // dwActiveProcessorMask
                    self.mem.write_u32(args[0] + 32, 8)?; // dwNumberOfProcessors
                    self.mem.write_u32(args[0] + 40, 65536)?; // dwAllocationGranularity
                }
                Ok(ThunkOutcome::Int(0))
            }
            "DisableThreadLibraryCalls" | "InitializeCriticalSectionAndSpinCount" | "InitializeCriticalSectionEx" | "TryEnterCriticalSection" => {
                Ok(ThunkOutcome::Int(1))
            }
            "IsProcessorFeaturePresent" => {
                let feat = args[0] as u32;
                let ok = matches!(feat, 6 | 10 | 13 | 14 | 17 | 23);
                Ok(ThunkOutcome::Int(u64::from(ok)))
            }
            "IsDebuggerPresent" => Ok(ThunkOutcome::Int(0)),
            "GetCurrentProcess" => Ok(ThunkOutcome::Int(u64::MAX)),
            "GetCurrentThread" => Ok(ThunkOutcome::Int(u64::MAX - 1)),
            "GetCurrentProcessId" => Ok(ThunkOutcome::Int(1000)),
            "GetCurrentThreadId" => Ok(ThunkOutcome::Int(1001)),
            "GetTickCount" | "GetTickCount64" => Ok(ThunkOutcome::Int(100_000)),
            "GetSystemTimeAsFileTime" | "GetSystemTimePreciseAsFileTime" => {
                if args[0] != 0 {
                    self.mem.write_u64(args[0], 133_500_000_000_000_000)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            "QueryPerformanceCounter" => {
                if args[0] != 0 {
                    self.mem.write_u64(args[0], 1_000_000)?;
                }
                Ok(ThunkOutcome::Int(1))
            }
            "QueryPerformanceFrequency" => {
                if args[0] != 0 {
                    self.mem.write_u64(args[0], 10_000_000)?;
                }
                Ok(ThunkOutcome::Int(1))
            }
            "TlsAlloc" | "FlsAlloc" => {
                let idx = self.next_tls_idx;
                self.next_tls_idx += 1;
                self.tls_values.insert(idx, 0);
                Ok(ThunkOutcome::Int(u64::from(idx)))
            }
            "TlsGetValue" | "FlsGetValue" => {
                let val = self.tls_values.get(&(args[0] as u32)).copied().unwrap_or(0);
                Ok(ThunkOutcome::Int(val))
            }
            "TlsSetValue" | "FlsSetValue" => {
                self.tls_values.insert(args[0] as u32, args[1]);
                Ok(ThunkOutcome::Int(1))
            }
            "TlsFree" | "FlsFree" => {
                self.tls_values.remove(&(args[0] as u32));
                Ok(ThunkOutcome::Int(1))
            }
            "GetLastError" => Ok(ThunkOutcome::Int(u64::from(self.last_win32_error))),
            "SetLastError" => {
                self.last_win32_error = args[0] as u32;
                Ok(ThunkOutcome::Int(0))
            }
            "_initialize_onexit_table"
            | "_register_onexit_function"
            | "_execute_onexit_table"
            | "_cexit"
            | "_configure_narrow_argv"
            | "_initialize_narrow_environment"
            | "_crt_atexit"
            | "_crt_at_quick_exit"
            | "__cxa_atexit"
            | "_Mtx_lock"
            | "_Mtx_unlock"
            | "_Mtx_init_in_situ"
            | "_Mtx_destroy_in_situ"
            | "AcquireSRWLockExclusive"
            | "ReleaseSRWLockExclusive"
            | "AcquireSRWLockShared"
            | "ReleaseSRWLockShared"
            | "EnterCriticalSection"
            | "LeaveCriticalSection"
            | "InitializeCriticalSection"
            | "DeleteCriticalSection"
            | "CoInitialize"
            | "CoInitializeEx"
            | "CoUninitialize"
            | "OleInitialize"
            | "OleUninitialize"
            | "SetUnhandledExceptionFilter" => Ok(ThunkOutcome::Int(0)),
            _ => Ok(ThunkOutcome::Int(0)),
        }
    }
}

fn normalize_symbol(sym: &str) -> String {
    // Preserve MSVC C++ mangled names (`?foo@bar@@...` and `??0_Lockit@...`), which legitimately contain `@`!
    if sym.starts_with('?') {
        return sym.to_string();
    }
    let base = sym.split('@').next().unwrap_or(sym);
    if let Some(rest) = base.strip_prefix("__Z") {
        return format!("_Z{rest}");
    }
    if let Some(rest) = base.strip_prefix("___") {
        return format!("__{rest}");
    }
    if base.starts_with("__")
        || base.starts_with("_init")
        || base.starts_with("_Init_")
        || base.starts_with("_aligned_")
        || base.starts_with("_cexit")
        || base.starts_with("_Z")
        || base.starts_with("_Mtx")
        || base.starts_with("_Cxx")
        || base.starts_with("_invoke_")
    {
        return base.to_string();
    }
    base.strip_prefix('_').unwrap_or(base).to_string()
}

fn f32_arg(v: f64) -> f32 {
    f32::from_bits(v.to_bits() as u32)
}

fn exec_math_shim(name: &str, fargs: [f64; 4]) -> Option<ThunkOutcome> {
    let a = fargs[0];
    let b = fargs[1];
    let af = f32_arg(a);
    let bf = f32_arg(b);
    let out = match name {
        "sin" => ThunkOutcome::Float64(a.sin()),
        "cos" => ThunkOutcome::Float64(a.cos()),
        "tan" => ThunkOutcome::Float64(a.tan()),
        "asin" => ThunkOutcome::Float64(a.asin()),
        "acos" => ThunkOutcome::Float64(a.acos()),
        "atan" => ThunkOutcome::Float64(a.atan()),
        "atan2" => ThunkOutcome::Float64(a.atan2(b)),
        "sinh" => ThunkOutcome::Float64(a.sinh()),
        "cosh" => ThunkOutcome::Float64(a.cosh()),
        "tanh" => ThunkOutcome::Float64(a.tanh()),
        "exp" => ThunkOutcome::Float64(a.exp()),
        "exp2" => ThunkOutcome::Float64(a.exp2()),
        "log" => ThunkOutcome::Float64(a.ln()),
        "log2" => ThunkOutcome::Float64(a.log2()),
        "log10" => ThunkOutcome::Float64(a.log10()),
        "pow" => ThunkOutcome::Float64(a.powf(b)),
        "sqrt" => ThunkOutcome::Float64(a.sqrt()),
        "cbrt" => ThunkOutcome::Float64(a.cbrt()),
        "hypot" => ThunkOutcome::Float64(a.hypot(b)),
        "fabs" => ThunkOutcome::Float64(a.abs()),
        "floor" => ThunkOutcome::Float64(a.floor()),
        "ceil" => ThunkOutcome::Float64(a.ceil()),
        "round" => ThunkOutcome::Float64(a.round()),
        "trunc" => ThunkOutcome::Float64(a.trunc()),
        "fmod" => ThunkOutcome::Float64(a % b),
        "fmin" => ThunkOutcome::Float64(a.min(b)),
        "fmax" => ThunkOutcome::Float64(a.max(b)),
        "sinf" => ThunkOutcome::Float32(af.sin()),
        "cosf" => ThunkOutcome::Float32(af.cos()),
        "tanf" => ThunkOutcome::Float32(af.tan()),
        "asinf" => ThunkOutcome::Float32(af.asin()),
        "acosf" => ThunkOutcome::Float32(af.acos()),
        "atanf" => ThunkOutcome::Float32(af.atan()),
        "atan2f" => ThunkOutcome::Float32(af.atan2(bf)),
        "expf" => ThunkOutcome::Float32(af.exp()),
        "logf" => ThunkOutcome::Float32(af.ln()),
        "log10f" => ThunkOutcome::Float32(af.log10()),
        "powf" => ThunkOutcome::Float32(af.powf(bf)),
        "sqrtf" => ThunkOutcome::Float32(af.sqrt()),
        "fabsf" => ThunkOutcome::Float32(af.abs()),
        "floorf" => ThunkOutcome::Float32(af.floor()),
        "ceilf" => ThunkOutcome::Float32(af.ceil()),
        "roundf" => ThunkOutcome::Float32(af.round()),
        "fmodf" => ThunkOutcome::Float32(af % bf),
        _ => return None,
    };
    Some(out)
}
