//! Adobe Illustrator `.aip` SweetPea / PICA C++ Plugin Host SDK runtime.
//!
//! Marshals `SPMessageData` (`check = 'SPCk' = 0x5350436b`, `basic: SPBasicSuite*` @ `+0x18`),
//! `"SP Access"` / `"Reload"` + `"SP Interface"` / `"Startup"`, `"PFW Basic Suite"` declarative
//! auto-suite acquisition & message dispatch, `AIFilterSuite`, `AILiveEffectSuite`, `AIMenuSuite`,
//! `AIArtSuite`, `AIMatchingArtSuite`, `AIMdMemorySuite`, `AIRealBezierSuite` (de Casteljau
//! cubic subdivision), and `AIPathSuite` (`AIPathSegment` 56-byte `AIReal` Bezier anchors) so
//! compiled C++ `.aip` vector filters & live effects execute deterministically on any OS.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::crt::{GuestVm, HostCallbackHandler, ThunkCallCtx, ThunkOutcome};
use super::linker::{CompanionLibrary, discover_companions_from_path, link_and_init_all};
use super::mem::PagedMemory;
use super::{GuestOs, Limits, PluginDescriptor, PluginFormat, PluginHostError, Result, load_any_image, pipl, resolve_plugin_entrypoint};

const SP_CHECK_MAGIC: i32 = 0x5350_436B; // 'SPCk' — verified against AddAnchor.aip
const SP_PLUGIN_SELF: u64 = 0xA100_0001;
const ART_HANDLE_BASE: u64 = 0xA1A7_0000;
const PATH_SEG_BYTES: u64 = 56; // 6 * f64 (p, in, out) + i32 corner + 4-byte align

const CB_SP_ACQUIRE: u32 = 200;
const CB_SP_RELEASE: u32 = 201;
const CB_SP_ISEQUAL: u32 = 202;
const CB_SP_ALLOC: u32 = 203;
const CB_SP_FREE: u32 = 204;
const CB_SP_REALLOC: u32 = 205;
const CB_NOOP_OK: u32 = 206;
const CB_PFW_DISPATCH: u32 = 207;

const CB_FILTER_ADD: u32 = 210;
const CB_LIVEEFFECT_ADD: u32 = 211;
const CB_MENU_ADD: u32 = 212;

const CB_ART_FIRST: u32 = 220;
const CB_ART_TYPE: u32 = 221;
const CB_ART_NEW: u32 = 222;
const CB_ART_DISPOSE: u32 = 223;
const CB_ART_DUPLICATE: u32 = 224;
const CB_MATCH_SELECTED: u32 = 225;
const CB_MATCH_MATCHING: u32 = 226;

const CB_MD_NEW: u32 = 230;
const CB_MD_DISPOSE: u32 = 231;
const CB_MD_SIZE: u32 = 232;
const CB_MD_RESIZE: u32 = 233;
const CB_MD_LOCK: u32 = 234;
const CB_MD_UNLOCK: u32 = 235;

const CB_PATH_GET_COUNT: u32 = 240;
const CB_PATH_SET_COUNT: u32 = 241;
const CB_PATH_GET_SEGS: u32 = 242;
const CB_PATH_SET_SEGS: u32 = 243;
const CB_PATH_INSERT_SEGS: u32 = 244;
const CB_PATH_REMOVE_SEGS: u32 = 245;
const CB_PATH_GET_CLOSED: u32 = 246;
const CB_PATH_SET_CLOSED: u32 = 247;

const CB_BEZIER_DIVIDE: u32 = 250;

/// One cubic Bezier anchor in Illustrator's `AIPathSegment` coordinate model.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AipBezierSegment {
    pub p: [f64; 2],
    pub h_in: [f64; 2],
    pub h_out: [f64; 2],
    pub corner: bool,
}

/// One vector subpath passed into and returned from [`AipHost::execute_paths`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AipSubpath {
    pub closed: bool,
    pub segments: Vec<AipBezierSegment>,
}

/// Summary of `AIFilterSuite`, `AILiveEffectSuite`, and `AIMenuSuite` items registered during
/// `"SP Interface"` / `"Startup"`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AipRegistrationProbe {
    pub filters: Vec<String>,
    pub effects: Vec<String>,
    pub menus: usize,
}

#[derive(Clone, Debug)]
struct GuestArtObject {
    alive: bool,
    replaced_input_idx: Option<usize>,
    subpath: AipSubpath,
}

struct AipRuntimeState {
    arts: Vec<GuestArtObject>,
    registered_filters: Vec<(u64, String)>,
    registered_effects: Vec<(u64, String)>,
    registered_menus: Vec<u64>,
    suite_cache: HashMap<String, u64>,
}

impl AipRuntimeState {
    fn new(inputs: &[AipSubpath]) -> Self {
        let arts =
            inputs.iter().enumerate().map(|(idx, subpath)| GuestArtObject { alive: true, replaced_input_idx: Some(idx), subpath: subpath.clone() }).collect();
        Self { arts, registered_filters: Vec::new(), registered_effects: Vec::new(), registered_menus: Vec::new(), suite_cache: HashMap::new() }
    }

    fn art_idx(handle: u64) -> Option<usize> {
        if ((ART_HANDLE_BASE + 1)..(ART_HANDLE_BASE + 1_000_000)).contains(&handle) { Some((handle - ART_HANDLE_BASE - 1) as usize) } else { None }
    }

    fn handle_for(idx: usize) -> u64 {
        ART_HANDLE_BASE + 1 + (idx as u64)
    }

    fn write_matching_arts_handle(&self, mem: &mut PagedMemory, out_matches_ptr: u64, out_count_ptr: u64) -> Result<()> {
        let alive_handles: Vec<u64> = self.arts.iter().enumerate().filter(|(_, a)| a.alive).map(|(i, _)| Self::handle_for(i)).collect();
        let hdl = mem.new_handle((alive_handles.len().max(1)) * 8, true)?;
        let arr_ptr = mem.lock_handle(hdl)?;
        for (i, &h) in alive_handles.iter().enumerate() {
            mem.write_u64(arr_ptr + (i as u64) * 8, h)?;
        }
        if out_matches_ptr != 0 {
            mem.write_u64(out_matches_ptr, hdl)?;
        }
        if out_count_ptr != 0 {
            mem.write_i32(out_count_ptr, alive_handles.len() as i32)?;
        }
        Ok(())
    }

    fn build_suite(&mut self, name: &str, ctx: &mut ThunkCallCtx<'_>, vm: &mut GuestVm) -> Result<u64> {
        if let Some(&cached) = self.suite_cache.get(name) {
            return Ok(cached);
        }
        let noop = vm.register_host_callback(CB_NOOP_OK);
        let ptr = match name {
            "PFW Basic Suite" => {
                let s = ctx.mem.heap_alloc(64, true)?;
                let disp = vm.register_host_callback(CB_PFW_DISPATCH);
                ctx.mem.write_u64(s, disp)?;
                for i in 1..8 {
                    ctx.mem.write_u64(s + i * 8, noop)?;
                }
                s
            }
            "AI Filter Suite" => {
                let s = ctx.mem.heap_alloc(160, true)?;
                let add_fn = vm.register_host_callback(CB_FILTER_ADD);
                ctx.mem.write_u64(s, add_fn)?;
                for i in 1..20 {
                    ctx.mem.write_u64(s + i * 8, noop)?;
                }
                s
            }
            "AI Live Effect Suite" => {
                let s = ctx.mem.heap_alloc(160, true)?;
                let add_fn = vm.register_host_callback(CB_LIVEEFFECT_ADD);
                ctx.mem.write_u64(s, add_fn)?;
                for i in 1..20 {
                    ctx.mem.write_u64(s + i * 8, noop)?;
                }
                s
            }
            "AI Menu Suite" => {
                let s = ctx.mem.heap_alloc(256, true)?;
                let add_fn = vm.register_host_callback(CB_MENU_ADD);
                ctx.mem.write_u64(s, add_fn)?;
                for i in 1..32 {
                    ctx.mem.write_u64(s + i * 8, noop)?;
                }
                s
            }
            "AI Art Suite" => {
                // Must be >= 512 bytes (64 slots): `TransferAttributes` is at `+0x150`!
                let s = ctx.mem.heap_alloc(512, true)?;
                let new_art = vm.register_host_callback(CB_ART_NEW);
                let disp_art = vm.register_host_callback(CB_ART_DISPOSE);
                let dup_art = vm.register_host_callback(CB_ART_DUPLICATE);
                let first_art = vm.register_host_callback(CB_ART_FIRST);
                let art_type = vm.register_host_callback(CB_ART_TYPE);
                for i in 0..64 {
                    ctx.mem.write_u64(s + i * 8, noop)?;
                }
                ctx.mem.write_u64(s, new_art)?;
                ctx.mem.write_u64(s + 0x08, disp_art)?;
                ctx.mem.write_u64(s + 0x18, dup_art)?;
                ctx.mem.write_u64(s + 0x20, first_art)?;
                ctx.mem.write_u64(s + 0x30, art_type)?; // `GetArtType(art, short *type)`
                s
            }
            "AI Matching Art Suite" => {
                let s = ctx.mem.heap_alloc(64, true)?;
                let get_sel = vm.register_host_callback(CB_MATCH_SELECTED);
                let get_match = vm.register_host_callback(CB_MATCH_MATCHING);
                for i in 0..8 {
                    ctx.mem.write_u64(s + i * 8, noop)?;
                }
                ctx.mem.write_u64(s, get_sel)?;
                ctx.mem.write_u64(s + 0x08, get_match)?;
                s
            }
            "AI MdMemory Suite" => {
                let s = ctx.mem.heap_alloc(64, true)?;
                let mn = vm.register_host_callback(CB_MD_NEW);
                let md = vm.register_host_callback(CB_MD_DISPOSE);
                let ms = vm.register_host_callback(CB_MD_SIZE);
                let mr = vm.register_host_callback(CB_MD_RESIZE);
                let ml = vm.register_host_callback(CB_MD_LOCK);
                let mu = vm.register_host_callback(CB_MD_UNLOCK);
                ctx.mem.write_u64(s, mn)?;
                ctx.mem.write_u64(s + 0x08, md)?;
                ctx.mem.write_u64(s + 0x10, ms)?;
                ctx.mem.write_u64(s + 0x18, mr)?;
                ctx.mem.write_u64(s + 0x20, ml)?;
                ctx.mem.write_u64(s + 0x28, mu)?;
                s
            }
            "SP Blocks Suite" => {
                let s = ctx.mem.heap_alloc(32, true)?;
                let a = vm.register_host_callback(CB_SP_ALLOC);
                let f = vm.register_host_callback(CB_SP_FREE);
                let r = vm.register_host_callback(CB_SP_REALLOC);
                ctx.mem.write_u64(s, a)?;
                ctx.mem.write_u64(s + 8, f)?;
                ctx.mem.write_u64(s + 16, r)?;
                s
            }
            "AI Real Bezier Suite" => {
                let s = ctx.mem.heap_alloc(128, true)?;
                let div_fn = vm.register_host_callback(CB_BEZIER_DIVIDE);
                for i in 0..16 {
                    ctx.mem.write_u64(s + i * 8, noop)?;
                }
                ctx.mem.write_u64(s + 0x30, div_fn)?; // `Divide(b, t, b1, b2)`
                s
            }
            "AI Path Suite" => {
                let s = ctx.mem.heap_alloc(256, true)?;
                let g_cnt = vm.register_host_callback(CB_PATH_GET_COUNT);
                let s_cnt = vm.register_host_callback(CB_PATH_SET_COUNT);
                let g_seg = vm.register_host_callback(CB_PATH_GET_SEGS);
                let s_seg = vm.register_host_callback(CB_PATH_SET_SEGS);
                let i_seg = vm.register_host_callback(CB_PATH_INSERT_SEGS);
                let r_seg = vm.register_host_callback(CB_PATH_REMOVE_SEGS);
                let g_cls = vm.register_host_callback(CB_PATH_GET_CLOSED);
                let s_cls = vm.register_host_callback(CB_PATH_SET_CLOSED);
                ctx.mem.write_u64(s, g_cnt)?;
                ctx.mem.write_u64(s + 0x08, s_cnt)?;
                ctx.mem.write_u64(s + 0x10, g_seg)?;
                ctx.mem.write_u64(s + 0x18, s_seg)?;
                ctx.mem.write_u64(s + 0x20, i_seg)?;
                ctx.mem.write_u64(s + 0x28, r_seg)?;
                ctx.mem.write_u64(s + 0x30, g_cls)?;
                ctx.mem.write_u64(s + 0x38, s_cls)?;
                for i in 8..32 {
                    ctx.mem.write_u64(s + i * 8, noop)?;
                }
                s
            }
            _ => {
                let s = ctx.mem.heap_alloc(512, true)?;
                for i in 0..64 {
                    ctx.mem.write_u64(s + i * 8, noop)?;
                }
                s
            }
        };
        self.suite_cache.insert(name.to_string(), ptr);
        Ok(ptr)
    }

    fn populate_pfw_auto_suites(&mut self, desc_ptr: u64, ctx: &mut ThunkCallCtx<'_>, vm: &mut GuestVm) -> Result<()> {
        if desc_ptr <= 0x10000 {
            return Ok(());
        }
        let info_ptr = ctx.mem.read_u64(desc_ptr + 0x10).unwrap_or(0);
        if info_ptr <= 0x10000 {
            return Ok(());
        }
        for k in 0..16u64 {
            let tag = ctx.mem.read_u64(info_ptr + k * 8).unwrap_or(0);
            if tag == 0xFFFF_FFFF_FFFF_FFFF {
                break;
            }
            if tag != 0x0A {
                continue;
            }
            let table_ptr = ctx.mem.read_u64(info_ptr + (k + 1) * 8).unwrap_or(0);
            if table_ptr <= 0x10000 {
                continue;
            }
            // Validate first entry (`+0x08` = `suite_name_ptr`)
            let first_name_ptr = ctx.mem.read_u64(table_ptr + 0x08).unwrap_or(0);
            if first_name_ptr <= 0x10000 {
                continue;
            }
            let Ok(first_name) = ctx.mem.read_cstring(first_name_ptr, 128) else { continue };
            if !first_name.contains("Suite") {
                continue;
            }
            for entry_idx in 0..64u64 {
                let entry_addr = table_ptr + entry_idx * 32;
                let name_ptr = ctx.mem.read_u64(entry_addr + 0x08).unwrap_or(0);
                let out_global_ptr = ctx.mem.read_u64(entry_addr + 0x18).unwrap_or(0);
                if name_ptr == 0 || out_global_ptr == 0 {
                    break;
                }
                let suite_name = ctx.mem.read_cstring(name_ptr, 128)?;
                if suite_name.is_empty() {
                    break;
                }
                let suite_addr = self.build_suite(&suite_name, ctx, vm)?;
                ctx.mem.write_u64(out_global_ptr, suite_addr)?;
            }
            break;
        }
        Ok(())
    }

    fn dispatch_pfw_message(&mut self, ctx: &mut ThunkCallCtx<'_>, vm: &mut GuestVm) -> Result<ThunkOutcome> {
        let desc_ptr = ctx.arg(0);
        let caller = if ctx.arg(1) != 0 { ctx.mem.read_cstring(ctx.arg(1), 128)? } else { String::new() };
        let selector = if ctx.arg(2) != 0 { ctx.mem.read_cstring(ctx.arg(2), 128)? } else { String::new() };
        let msg_ptr = ctx.arg(3);

        self.populate_pfw_auto_suites(desc_ptr, ctx, vm)?;

        let candidate_ids: &[u64] = match (caller.as_str(), selector.as_str()) {
            ("SP Access", "Reload") => &[0x06],
            ("SP Access", "Unload") => &[0x05],
            ("SP Interface", "Startup") => &[0x03],
            ("SP Interface", "Shutdown") => &[0x08, 0x04],
            ("SP Interface", "About") => &[0x02],
            ("AI Menu", "Go") => &[0x0A],
            ("AI Filter", "Go") => &[0x0C, 0x0D, 0x0A],
            ("AI Live Effect", "Go Live Effect") => &[0x10, 0x11, 0x0A],
            ("AI Action Manager", "DoAction") => &[0x14, 0x0A],
            _ => &[],
        };

        let mut target_fn = 0u64;
        let handler_table = ctx.mem.read_u64(desc_ptr + 0x18).unwrap_or(0);
        if handler_table > 0x10000 {
            'search_main: for &want_id in candidate_ids {
                for i in 0..32u64 {
                    let id = ctx.mem.read_u64(handler_table + i * 16).unwrap_or(0);
                    let fp = ctx.mem.read_u64(handler_table + i * 16 + 8).unwrap_or(0);
                    if id == 0 && fp == 0 {
                        break;
                    }
                    if id == want_id && fp > 0x10000 {
                        target_fn = fp;
                        break 'search_main;
                    }
                }
            }
        }
        if target_fn == 0 {
            let aux_table = ctx.mem.read_u64(desc_ptr + 0x20).unwrap_or(0);
            if aux_table > 0x10000 {
                'search_aux: for &want_id in candidate_ids {
                    for i in 0..32u64 {
                        let id = ctx.mem.read_u64(aux_table + i * 24).unwrap_or(0);
                        let fp = ctx.mem.read_u64(aux_table + i * 24 + 8).unwrap_or(0);
                        if id == 0 && fp == 0 {
                            break;
                        }
                        if id == want_id && fp > 0x10000 {
                            target_fn = fp;
                            break 'search_aux;
                        }
                    }
                }
            }
        }

        if target_fn == 0 {
            return Ok(ThunkOutcome::Int(0));
        }

        std::mem::swap(&mut vm.mem, ctx.mem);
        let call_res = vm.call_guest(target_fn, &[msg_ptr], self);
        std::mem::swap(&mut vm.mem, ctx.mem);
        Ok(ThunkOutcome::Int(call_res?))
    }
}

impl HostCallbackHandler for AipRuntimeState {
    fn invoke_host_thunk(&mut self, thunk_id: u32, ctx: &mut ThunkCallCtx<'_>, vm: &mut GuestVm) -> Result<ThunkOutcome> {
        match thunk_id {
            CB_NOOP_OK | CB_SP_RELEASE | CB_MD_UNLOCK => Ok(ThunkOutcome::Int(0)),
            CB_PFW_DISPATCH => self.dispatch_pfw_message(ctx, vm),
            CB_SP_ACQUIRE => {
                let name = ctx.mem.read_cstring(ctx.arg(0), 256)?;
                let out_ptr = ctx.arg(2);
                let suite = self.build_suite(&name, ctx, vm)?;
                if out_ptr != 0 {
                    ctx.mem.write_u64(out_ptr, suite)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_SP_ISEQUAL => {
                let a = ctx.mem.read_cstring(ctx.arg(0), 256)?;
                let b = ctx.mem.read_cstring(ctx.arg(1), 256)?;
                Ok(ThunkOutcome::Int(u64::from(a == b)))
            }
            CB_SP_ALLOC => {
                let ptr = ctx.mem.heap_alloc(ctx.arg(0) as usize, true)?;
                if ctx.arg(1) != 0 {
                    ctx.mem.write_u64(ctx.arg(1), ptr)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_SP_FREE => {
                ctx.mem.heap_free(ctx.arg(0));
                Ok(ThunkOutcome::Int(0))
            }
            CB_SP_REALLOC => {
                let ptr = ctx.mem.heap_realloc(ctx.arg(0), ctx.arg(1) as usize)?;
                if ctx.arg(2) != 0 {
                    ctx.mem.write_u64(ctx.arg(2), ptr)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_FILTER_ADD => {
                let id = 0xF100_0001 + self.registered_filters.len() as u64;
                let title = if ctx.arg(1) != 0 {
                    let s_ptr = ctx.mem.read_u64(ctx.arg(1) + 8).unwrap_or(0);
                    if s_ptr != 0 { ctx.mem.read_cstring(s_ptr, 128).unwrap_or_default() } else { String::new() }
                } else {
                    String::new()
                };
                let out_slot = if ctx.arg(4) != 0 { ctx.arg(4) } else { ctx.arg(3) };
                if out_slot > 0x10000 {
                    ctx.mem.write_u64(out_slot, id)?;
                }
                self.registered_filters.push((id, title));
                Ok(ThunkOutcome::Int(0))
            }
            CB_LIVEEFFECT_ADD => {
                let id = 0xEF00_0001 + self.registered_effects.len() as u64;
                let (data_ptr, out_slot) = if ctx.arg(0) == SP_PLUGIN_SELF {
                    let slot = if ctx.arg(2) > 0x10000 { ctx.arg(2) } else { ctx.arg(3) };
                    (ctx.arg(1), slot)
                } else {
                    let slot = if ctx.arg(1) > 0x10000 && ctx.arg(2) == 0 {
                        ctx.arg(1)
                    } else if ctx.arg(2) > 0x10000 {
                        ctx.arg(2)
                    } else {
                        ctx.arg(3)
                    };
                    (ctx.arg(0), slot)
                };
                let title = if data_ptr > 0x10000 {
                    let t_ptr = ctx
                        .mem
                        .read_u64(data_ptr + 0x10)
                        .ok()
                        .filter(|&p| p > 0x10000)
                        .or_else(|| ctx.mem.read_u64(data_ptr + 0x08).ok().filter(|&p| p > 0x10000))
                        .unwrap_or(0);
                    if t_ptr > 0x10000 { ctx.mem.read_cstring(t_ptr, 128).unwrap_or_default() } else { String::new() }
                } else {
                    String::new()
                };
                if out_slot > 0x10000 {
                    ctx.mem.write_u64(out_slot, id)?;
                }
                self.registered_effects.push((id, title));
                Ok(ThunkOutcome::Int(0))
            }
            CB_MENU_ADD => {
                // `AddMenuItem(self=arg0, uniqueName=arg1, data=arg2, options=arg3, AIMenuItemHandle *menuItem=arg4)`
                let id = 0xAE10_0001 + self.registered_menus.len() as u64;
                if ctx.arg(4) > 0x10000 {
                    ctx.mem.write_u64(ctx.arg(4), id)?;
                }
                self.registered_menus.push(id);
                Ok(ThunkOutcome::Int(0))
            }
            CB_ART_FIRST => {
                let first = self.arts.iter().position(|a| a.alive).map_or(0, Self::handle_for);
                if ctx.arg(1) != 0 {
                    ctx.mem.write_u64(ctx.arg(1), first)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_ART_TYPE => {
                if ctx.arg(1) != 0 {
                    ctx.mem.write_i16(ctx.arg(1), 1)?; // kPathArt = 1
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_ART_NEW => {
                let idx = self.arts.len();
                self.arts.push(GuestArtObject { alive: true, replaced_input_idx: None, subpath: AipSubpath { closed: false, segments: Vec::new() } });
                let out = if ctx.arg(3) > 0x10000 { ctx.arg(3) } else { ctx.arg(2) };
                if out > 0x10000 {
                    ctx.mem.write_u64(out, Self::handle_for(idx))?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_ART_DUPLICATE => {
                // `DuplicateArt(AIArtHandle thisArt=arg0, int16 paintOrder=arg1, AIArtHandle prep=arg2, AIArtHandle *newArt=arg3)`
                let (cloned_subpath, origin_idx) = Self::art_idx(ctx.arg(0))
                    .and_then(|i| self.arts.get(i))
                    .map_or_else(|| (AipSubpath { closed: false, segments: Vec::new() }, None), |a| (a.subpath.clone(), a.replaced_input_idx));
                let new_idx = self.arts.len();
                self.arts.push(GuestArtObject { alive: true, replaced_input_idx: origin_idx, subpath: cloned_subpath });
                if ctx.arg(3) > 0x10000 {
                    ctx.mem.write_u64(ctx.arg(3), Self::handle_for(new_idx))?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_ART_DISPOSE => {
                if let Some(idx) = Self::art_idx(ctx.arg(0))
                    && let Some(a) = self.arts.get_mut(idx)
                {
                    a.alive = false;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_MATCH_SELECTED => {
                self.write_matching_arts_handle(ctx.mem, ctx.arg(0), ctx.arg(1))?;
                Ok(ThunkOutcome::Int(0))
            }
            CB_MATCH_MATCHING => {
                // `GetMatchingArt(AIMatchingArtSpec *specs=arg0, int16 numSpecs=arg1, AIArtHandle ***matches=arg2, int32 *numMatches=arg3)`
                self.write_matching_arts_handle(ctx.mem, ctx.arg(2), ctx.arg(3))?;
                Ok(ThunkOutcome::Int(0))
            }
            CB_MD_NEW => {
                let h = ctx.mem.new_handle(ctx.arg(0) as usize, true)?;
                if ctx.arg(1) != 0 {
                    ctx.mem.write_u64(ctx.arg(1), h)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_MD_DISPOSE => {
                ctx.mem.dispose_handle(ctx.arg(0));
                Ok(ThunkOutcome::Int(0))
            }
            CB_MD_SIZE => {
                if ctx.arg(1) != 0 {
                    ctx.mem.write_u64(ctx.arg(1), ctx.mem.handle_size(ctx.arg(0)) as u64)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_MD_RESIZE => {
                ctx.mem.resize_handle(ctx.arg(0), ctx.arg(1) as usize)?;
                Ok(ThunkOutcome::Int(0))
            }
            CB_MD_LOCK => {
                let p = ctx.mem.lock_handle(ctx.arg(0))?;
                if ctx.arg(1) != 0 {
                    ctx.mem.write_u64(ctx.arg(1), p)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_BEZIER_DIVIDE => {
                divide_ai_real_bezier(ctx)?;
                Ok(ThunkOutcome::Int(0))
            }
            CB_PATH_GET_COUNT..=CB_PATH_SET_CLOSED => self.invoke_path_thunk(thunk_id, ctx),
            other => Err(PluginHostError::Abi(format!("unknown .aip PICA callback {other}"))),
        }
    }
}

impl AipRuntimeState {
    fn invoke_path_thunk(&mut self, thunk_id: u32, ctx: &mut ThunkCallCtx<'_>) -> Result<ThunkOutcome> {
        match thunk_id {
            CB_PATH_GET_COUNT => {
                let cnt = Self::art_idx(ctx.arg(0)).and_then(|i| self.arts.get(i)).map_or(0, |a| a.subpath.segments.len() as i32);
                if ctx.arg(1) != 0 {
                    ctx.mem.write_i32(ctx.arg(1), cnt)?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_PATH_SET_COUNT => {
                let new_cnt = (ctx.arg(1) as i16 as i32).clamp(0, 100_000) as usize;
                if let Some(idx) = Self::art_idx(ctx.arg(0))
                    && let Some(art) = self.arts.get_mut(idx)
                {
                    art.subpath.segments.resize(new_cnt, AipBezierSegment { p: [0.0; 2], h_in: [0.0; 2], h_out: [0.0; 2], corner: true });
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_PATH_GET_SEGS => {
                let start = (ctx.arg(1) as i16 as i32).max(0) as usize;
                let count = (ctx.arg(2) as i16 as i32).clamp(0, 100_000) as usize;
                let out_buf = ctx.arg(3);
                if let Some(idx) = Self::art_idx(ctx.arg(0))
                    && let Some(art) = self.arts.get(idx)
                    && out_buf != 0
                {
                    for i in 0..count {
                        let Some(seg) = art.subpath.segments.get(start + i) else { break };
                        write_ai_segment(ctx.mem, out_buf + (i as u64) * PATH_SEG_BYTES, seg)?;
                    }
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_PATH_SET_SEGS => {
                let start = (ctx.arg(1) as i16 as i32).max(0) as usize;
                let count = (ctx.arg(2) as i16 as i32).clamp(0, 100_000) as usize;
                let in_buf = ctx.arg(3);
                if let Some(idx) = Self::art_idx(ctx.arg(0))
                    && let Some(art) = self.arts.get_mut(idx)
                    && in_buf != 0
                {
                    if start + count > art.subpath.segments.len() {
                        art.subpath.segments.resize(start + count, AipBezierSegment { p: [0.0; 2], h_in: [0.0; 2], h_out: [0.0; 2], corner: true });
                    }
                    for i in 0..count {
                        art.subpath.segments[start + i] = read_ai_segment(ctx.mem, in_buf + (i as u64) * PATH_SEG_BYTES)?;
                    }
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_PATH_INSERT_SEGS => {
                let at = (ctx.arg(1) as i16 as i32).max(0) as usize;
                let count = (ctx.arg(2) as i16 as i32).clamp(0, 100_000) as usize;
                let in_buf = ctx.arg(3);
                if let Some(idx) = Self::art_idx(ctx.arg(0))
                    && let Some(art) = self.arts.get_mut(idx)
                    && in_buf != 0
                {
                    let mut inserted = Vec::with_capacity(count);
                    for i in 0..count {
                        inserted.push(read_ai_segment(ctx.mem, in_buf + (i as u64) * PATH_SEG_BYTES)?);
                    }
                    let pos = at.min(art.subpath.segments.len());
                    art.subpath.segments.splice(pos..pos, inserted);
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_PATH_REMOVE_SEGS => {
                let at = (ctx.arg(1) as i16 as i32).max(0) as usize;
                let count = (ctx.arg(2) as i16 as i32).max(0) as usize;
                if let Some(idx) = Self::art_idx(ctx.arg(0))
                    && let Some(art) = self.arts.get_mut(idx)
                    && at < art.subpath.segments.len()
                {
                    let end = (at + count).min(art.subpath.segments.len());
                    art.subpath.segments.drain(at..end);
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_PATH_GET_CLOSED => {
                let closed = Self::art_idx(ctx.arg(0)).and_then(|i| self.arts.get(i)).is_some_and(|a| a.subpath.closed);
                if ctx.arg(1) != 0 {
                    ctx.mem.write_i32(ctx.arg(1), i32::from(closed))?;
                }
                Ok(ThunkOutcome::Int(0))
            }
            CB_PATH_SET_CLOSED => {
                if let Some(idx) = Self::art_idx(ctx.arg(0))
                    && let Some(art) = self.arts.get_mut(idx)
                {
                    art.subpath.closed = (ctx.arg(1) & 0xFF) != 0;
                }
                Ok(ThunkOutcome::Int(0))
            }
            other => Err(PluginHostError::Abi(format!("unknown .aip PICA callback {other}"))),
        }
    }
}

fn divide_ai_real_bezier(ctx: &mut ThunkCallCtx<'_>) -> Result<()> {
    // `Divide(const AIRealBezier *b, AIReal t, AIRealBezier *b1, AIRealBezier *b2)`:
    // - Win64 positional slots: `b = arg(0)`, `t = farg_f64(1)`, `b1 = arg(2)`, `b2 = arg(3)`
    // - SysV AMD64 / AAPCS64 split counters: `b = arg(0)`, `t = farg_f64(0)`, `b1 = arg(1)`, `b2 = arg(2)`
    let (b_ptr, t_raw, b1_ptr, b2_ptr) = match ctx.os {
        GuestOs::Windows => (ctx.arg(0), ctx.farg_f64(1), ctx.arg(2), ctx.arg(3)),
        GuestOs::MacOs | GuestOs::Linux | GuestOs::Android => (ctx.arg(0), ctx.farg_f64(0), ctx.arg(1), ctx.arg(2)),
    };
    if b_ptr <= 0x10000 {
        return Ok(());
    }
    let t = if t_raw.is_finite() { t_raw.clamp(0.0, 1.0) } else { 0.5 };
    let read_pt = |mem: &PagedMemory, addr: u64| -> Result<[f64; 2]> { Ok([mem.read_f64(addr)?, mem.read_f64(addr + 8)?]) };
    let lerp = |a: [f64; 2], b: [f64; 2]| [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];

    let p0 = read_pt(ctx.mem, b_ptr)?;
    let p1 = read_pt(ctx.mem, b_ptr + 0x10)?;
    let p2 = read_pt(ctx.mem, b_ptr + 0x20)?;
    let p3 = read_pt(ctx.mem, b_ptr + 0x30)?;

    let q0 = lerp(p0, p1);
    let q1 = lerp(p1, p2);
    let q2 = lerp(p2, p3);
    let r0 = lerp(q0, q1);
    let r1 = lerp(q1, q2);
    let s = lerp(r0, r1);

    if b1_ptr > 0x10000 {
        for (i, pt) in [p0, q0, r0, s].iter().enumerate() {
            ctx.mem.write_f64(b1_ptr + (i as u64) * 16, pt[0])?;
            ctx.mem.write_f64(b1_ptr + (i as u64) * 16 + 8, pt[1])?;
        }
    }
    if b2_ptr > 0x10000 {
        for (i, pt) in [s, r1, q2, p3].iter().enumerate() {
            ctx.mem.write_f64(b2_ptr + (i as u64) * 16, pt[0])?;
            ctx.mem.write_f64(b2_ptr + (i as u64) * 16 + 8, pt[1])?;
        }
    }
    Ok(())
}

fn write_ai_segment(mem: &mut PagedMemory, addr: u64, seg: &AipBezierSegment) -> Result<()> {
    mem.write_f64(addr, seg.p[0])?;
    mem.write_f64(addr + 0x08, seg.p[1])?;
    mem.write_f64(addr + 0x10, seg.h_in[0])?;
    mem.write_f64(addr + 0x18, seg.h_in[1])?;
    mem.write_f64(addr + 0x20, seg.h_out[0])?;
    mem.write_f64(addr + 0x28, seg.h_out[1])?;
    mem.write_i32(addr + 0x30, i32::from(seg.corner))?;
    Ok(())
}

fn read_ai_segment(mem: &PagedMemory, addr: u64) -> Result<AipBezierSegment> {
    let clean = |v: f64| if v.is_finite() { v.clamp(-4.0e6, 4.0e6) } else { 0.0 };
    Ok(AipBezierSegment {
        p: [clean(mem.read_f64(addr)?), clean(mem.read_f64(addr + 0x08)?)],
        h_in: [clean(mem.read_f64(addr + 0x10)?), clean(mem.read_f64(addr + 0x18)?)],
        h_out: [clean(mem.read_f64(addr + 0x20)?), clean(mem.read_f64(addr + 0x28)?)],
        corner: mem.read_i32(addr + 0x30)? != 0,
    })
}

/// Cross-platform Adobe Illustrator `.aip` SweetPea / PICA C++ binary host.
#[derive(Clone)]
pub struct AipHost {
    binary: Vec<u8>,
    companions: Vec<CompanionLibrary>,
    descriptor: PluginDescriptor,
    limits: Limits,
}

impl AipHost {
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
        let (ep_name, ep_addr) = resolve_plugin_entrypoint(&info, &pipl, PluginFormat::IllustratorAip)?;
        let descriptor = PluginDescriptor {
            plugin_format: PluginFormat::IllustratorAip,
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

    pub fn with_companions(mut self, companions: Vec<CompanionLibrary>) -> Self {
        self.companions = companions;
        self
    }

    pub fn companions(&self) -> &[CompanionLibrary] {
        &self.companions
    }

    pub fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    pub fn with_instruction_budget(&self, instruction_budget: u64) -> Self {
        Self {
            binary: self.binary.clone(),
            companions: self.companions.clone(),
            descriptor: self.descriptor.clone(),
            limits: Limits { instruction_budget, ..self.limits },
        }
    }

    /// Runs `"SP Access"` / `"Reload"` + `"SP Interface"` / `"Startup"` + `"Shutdown"` + `"Unload"`
    /// in an isolated VM instance to discover registered `AIFilterSuite`, `AILiveEffectSuite`, and
    /// `AIMenuSuite` commands.
    pub fn probe_registration(&self) -> Result<AipRegistrationProbe> {
        let probe_limits = Limits { instruction_budget: self.limits.instruction_budget.min(5_000_000), ..self.limits };
        let mut mem = PagedMemory::new(probe_limits.max_memory_bytes);
        let (info, _) = load_any_image(&self.binary, &mut mem)?;
        let (_, ep_addr) = resolve_plugin_entrypoint(&info, &self.descriptor.pipl, PluginFormat::IllustratorAip)?;

        let mut vm = GuestVm::new(info.arch, info.os, mem, probe_limits);
        link_and_init_all(&mut vm, &info, &self.companions, true)?;

        let sp_basic = build_sp_basic_suite(&mut vm)?;
        let msg_buf = vm.mem.heap_alloc(128, true)?;
        let mut state = AipRuntimeState::new(&[]);

        let c_sp_acc = vm.mem.alloc_cstring("SP Access")?;
        let s_reload = vm.mem.alloc_cstring("Reload")?;
        let s_unload = vm.mem.alloc_cstring("Unload")?;
        let c_sp_if = vm.mem.alloc_cstring("SP Interface")?;
        let s_startup = vm.mem.alloc_cstring("Startup")?;
        let s_shutdown = vm.mem.alloc_cstring("Shutdown")?;

        write_sp_message_header(&mut vm.mem, msg_buf, 0, sp_basic)?;
        let _ = vm.call_guest(ep_addr, &[c_sp_acc, s_reload, msg_buf], &mut state)?;
        let mut globals = vm.mem.read_u64(msg_buf + 0x10)?;

        vm.reset_fuel(probe_limits.instruction_budget);
        write_sp_message_header(&mut vm.mem, msg_buf, globals, sp_basic)?;
        let _ = vm.call_guest(ep_addr, &[c_sp_if, s_startup, msg_buf], &mut state)?;
        globals = vm.mem.read_u64(msg_buf + 0x10)?;

        write_sp_message_header(&mut vm.mem, msg_buf, globals, sp_basic)?;
        let _ = vm.call_guest(ep_addr, &[c_sp_if, s_shutdown, msg_buf], &mut state);
        write_sp_message_header(&mut vm.mem, msg_buf, globals, sp_basic)?;
        let _ = vm.call_guest(ep_addr, &[c_sp_acc, s_unload, msg_buf], &mut state);

        Ok(AipRegistrationProbe {
            filters: state.registered_filters.into_iter().map(|(_, t)| t).collect(),
            effects: state.registered_effects.into_iter().map(|(_, t)| t).collect(),
            menus: state.registered_menus.len(),
        })
    }

    /// Executes the `.aip` C++ vector filter or live effect over `subpaths` and returns the
    /// transformed Bezier subpaths!
    pub fn execute_paths(&self, subpaths: &[AipSubpath], param_scalar: f64) -> Result<Vec<AipSubpath>> {
        let (kept, added) = self.execute_paths_detailed(subpaths, param_scalar)?;
        Ok(kept.into_iter().flatten().chain(added).collect())
    }

    /// Executes the `.aip` C++ vector filter or live effect over `subpaths`, returning per-input
    /// transformed subpaths (`None` if disposed without replacement) plus any newly added subpaths.
    pub fn execute_paths_detailed(&self, subpaths: &[AipSubpath], param_scalar: f64) -> Result<(Vec<Option<AipSubpath>>, Vec<AipSubpath>)> {
        if subpaths.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let mut mem = PagedMemory::new(self.limits.max_memory_bytes);
        let (info, _) = load_any_image(&self.binary, &mut mem)?;
        let (_, ep_addr) = resolve_plugin_entrypoint(&info, &self.descriptor.pipl, PluginFormat::IllustratorAip)?;

        let mut vm = GuestVm::new(info.arch, info.os, mem, self.limits);
        link_and_init_all(&mut vm, &info, &self.companions, true)?;

        let sp_basic = build_sp_basic_suite(&mut vm)?;
        let msg_buf = vm.mem.heap_alloc(128, true)?;
        let param_blk = vm.mem.heap_alloc(64, true)?;
        vm.mem.write_f64(param_blk, param_scalar)?;

        let mut state = AipRuntimeState::new(subpaths);

        let c_sp_acc = vm.mem.alloc_cstring("SP Access")?;
        let s_reload = vm.mem.alloc_cstring("Reload")?;
        let s_unload = vm.mem.alloc_cstring("Unload")?;
        let c_sp_if = vm.mem.alloc_cstring("SP Interface")?;
        let s_startup = vm.mem.alloc_cstring("Startup")?;
        let s_shutdown = vm.mem.alloc_cstring("Shutdown")?;

        // 1. Reload + Startup
        write_sp_message_header(&mut vm.mem, msg_buf, 0, sp_basic)?;
        let _ = vm.call_guest(ep_addr, &[c_sp_acc, s_reload, msg_buf], &mut state)?;
        let mut globals = vm.mem.read_u64(msg_buf + 0x10)?;

        vm.reset_fuel(self.limits.instruction_budget);
        write_sp_message_header(&mut vm.mem, msg_buf, globals, sp_basic)?;
        let _ = vm.call_guest(ep_addr, &[c_sp_if, s_startup, msg_buf], &mut state)?;
        globals = vm.mem.read_u64(msg_buf + 0x10)?;

        // 2. Determine registered dispatch caller/selector (`AI Filter`, `AI Live Effect`, or `AI Menu`)
        let (caller_str, sel_str, handle_id, per_art) = if let Some(&(fid, _)) = state.registered_filters.first() {
            ("AI Filter", "Go", fid, false)
        } else if let Some(&(eid, _)) = state.registered_effects.first() {
            ("AI Live Effect", "Go Live Effect", eid, true)
        } else if let Some(&mid) = state.registered_menus.first() {
            ("AI Menu", "Go", mid, false)
        } else {
            ("AI Filter", "Go", 0xF100_0001, false)
        };

        let c_go_caller = vm.mem.alloc_cstring(caller_str)?;
        let s_go = vm.mem.alloc_cstring(sel_str)?;
        vm.reset_fuel(self.limits.instruction_budget);

        let pass_count = if per_art { subpaths.len() } else { 1 };
        let mut last_err = 0i32;
        for idx in 0..pass_count {
            if idx > 0 && state.arts.get(idx).is_none_or(|a| !a.alive || Some(&a.subpath) != subpaths.get(idx)) {
                continue;
            }
            write_sp_message_header(&mut vm.mem, msg_buf, globals, sp_basic)?;
            vm.mem.write_u64(msg_buf + 0x20, handle_id)?;
            vm.mem.write_u64(msg_buf + 0x28, param_blk)?;
            vm.mem.write_u64(msg_buf + 0x30, AipRuntimeState::handle_for(idx))?;
            last_err = vm.call_guest(ep_addr, &[c_go_caller, s_go, msg_buf], &mut state)? as i32;
        }
        if last_err != 0 && last_err != -1 {
            let unchanged = state.arts.iter().filter(|a| a.alive).map(|a| &a.subpath).eq(subpaths.iter());
            if unchanged {
                return Err(PluginHostError::PluginError(last_err));
            }
        }

        // 3. Shutdown + Unload
        write_sp_message_header(&mut vm.mem, msg_buf, globals, sp_basic)?;
        vm.mem.write_u64(msg_buf + 0x20, 0)?;
        vm.mem.write_u64(msg_buf + 0x28, 0)?;
        vm.mem.write_u64(msg_buf + 0x30, 0)?;
        let _ = vm.call_guest(ep_addr, &[c_sp_if, s_shutdown, msg_buf], &mut state);
        write_sp_message_header(&mut vm.mem, msg_buf, globals, sp_basic)?;
        let _ = vm.call_guest(ep_addr, &[c_sp_acc, s_unload, msg_buf], &mut state);

        let orig_len = subpaths.len();
        let mut kept: Vec<Option<AipSubpath>> =
            state.arts.iter().take(orig_len).map(|a| (a.alive && !a.subpath.segments.is_empty()).then(|| a.subpath.clone())).collect();

        // Reconcile `DuplicateArt` + `DisposeArt` in-place replacements (e.g., `AddAnchor.aip`)
        let mut added = Vec::new();
        for art in state.arts.into_iter().skip(orig_len) {
            if !art.alive || art.subpath.segments.is_empty() {
                continue;
            }
            if let Some(orig_idx) = art.replaced_input_idx
                && let Some(slot) = kept.get_mut(orig_idx)
                && slot.is_none()
            {
                *slot = Some(art.subpath);
                continue;
            }
            added.push(art.subpath);
        }
        Ok((kept, added))
    }
}

fn build_sp_basic_suite(vm: &mut GuestVm) -> Result<u64> {
    let s = vm.mem.heap_alloc(64, true)?;
    let acq = vm.register_host_callback(CB_SP_ACQUIRE);
    let rel = vm.register_host_callback(CB_SP_RELEASE);
    let eq = vm.register_host_callback(CB_SP_ISEQUAL);
    let al = vm.register_host_callback(CB_SP_ALLOC);
    let fr = vm.register_host_callback(CB_SP_FREE);
    let ra = vm.register_host_callback(CB_SP_REALLOC);
    let un = vm.register_host_callback(CB_NOOP_OK);
    vm.mem.write_u64(s, acq)?;
    vm.mem.write_u64(s + 0x08, rel)?;
    vm.mem.write_u64(s + 0x10, eq)?;
    vm.mem.write_u64(s + 0x18, al)?;
    vm.mem.write_u64(s + 0x20, fr)?;
    vm.mem.write_u64(s + 0x28, ra)?;
    vm.mem.write_u64(s + 0x30, un)?;
    Ok(s)
}

fn write_sp_message_header(mem: &mut PagedMemory, msg: u64, globals: u64, sp_basic: u64) -> Result<()> {
    mem.write_i32(msg, SP_CHECK_MAGIC)?;
    mem.write_u64(msg + 0x08, SP_PLUGIN_SELF)?;
    mem.write_u64(msg + 0x10, globals)?;
    mem.write_u64(msg + 0x18, sp_basic)?;
    Ok(())
}
