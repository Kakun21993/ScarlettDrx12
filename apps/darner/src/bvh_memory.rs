//! The title's ray-tracing structure memory as host buffers
//! (`DARNER_HW_RT=1` with `DARNER_HW_RT_HOST=inplace`, off unless set): its two
//! functions every block of structure memory comes from and goes back
//! through (`xmem_alloc_wc_256_or_break`, `xmem_free_bvh`) are detoured into
//! `darner_gpu::hwrt::larp` (`block`, `freed`), which builds the title's
//! structures inside that memory.
//!
//! Ported from CNF-Larp (recklessfish, GPL-3.0-or-later),
//! `apps/larp/src/hooks.rs` `bvh_memory`, `bvh_alloc`, `bvh_freed`: the same
//! sites and the same mechanism (`darner_game::hooks::Hooks::bvh_alloc`,
//! `bvh_free`, `bvh_arena`, `bvh_alloc_fail`). Adapted: the switch, and the
//! builder's calls arrive through `darner-hle`'s `xboxbvh` (the DLL is
//! replaced), so only the detours are placed here.

use std::sync::atomic::{AtomicUsize, Ordering};

use darner_hle::heap_announce as log;
use darner_hle::rt_host;

/// `xmem_alloc_wc_256_or_break` and `xmem_free_bvh` as they were.
static BVH_ALLOC: AtomicUsize = AtomicUsize::new(0);
static BVH_FREE: AtomicUsize = AtomicUsize::new(0);

/// In place of `xmem_alloc_wc_256_or_break(size)`: a host buffer's card
/// address (`rt_host::block`), or what the function as it was makes, a block
/// of the write-combined heap.
extern "system" fn bvh_alloc(size: u64) -> u64 {
    rt_host::block(size, |size| {
        // SAFETY: the function as it was, which takes the size and returns the address.
        let original: extern "system" fn(u64) -> u64 = unsafe { std::mem::transmute(BVH_ALLOC.load(Ordering::Acquire)) };
        original(size)
    })
}

/// In place of `xmem_free_bvh(memory)`: the layer ends what it holds at the
/// address (`rt_host::freed`), then the function as it was gives the memory
/// back unless it was a buffer of the layer's. The function returns nothing
/// its callers read, so 0 stands for it when it does not run.
extern "system" fn bvh_freed(memory: u64) -> u64 {
    if !rt_host::freed(memory) {
        return 0;
    }
    // SAFETY: the function as it was, which takes the address; its `rax` is passed back.
    let original: extern "system" fn(u64) -> u64 = unsafe { std::mem::transmute(BVH_FREE.load(Ordering::Acquire)) };
    original(memory)
}

/// Detours `xmem_alloc_wc_256_or_break` and `xmem_free_bvh` in the image at
/// `base`, both or neither (both entries compared first), and gives the
/// layer the structure arena's global, the allocation-failure counts and the
/// pager's window globals.
/// Only when both are in place does the layer answer the builder's calls
/// (`rt_host::memory_hooked`); otherwise hardware ray tracing is off for the
/// run (`rt_host::refused`: the translated ray queries skip procedural
/// primitives, which the earlier side builds). Call before the title runs.
pub fn install(blake3_hex: &str, base: usize) {
    if !rt_host::wanted() {
        return;
    }
    const WITHOUT: &str = "hardware ray tracing, in place, is not used: hardware ray tracing is off for this run (leave DARNER_HW_RT_HOST unset, or legacy, for the legacy side)";
    let hooks = darner_game::hooks::hooks(blake3_hex);
    let (Some(alloc), Some(free), Some(arena)) =
        (hooks.and_then(|h| h.bvh_alloc), hooks.and_then(|h| h.bvh_free), hooks.and_then(|h| h.bvh_arena))
    else {
        log::say(true, format_args!("hook: none for this build (xmem_alloc_wc_256_or_break, xmem_free_bvh): {WITHOUT}"));
        return;
    };
    // SAFETY: the image is mapped at `base`; each entry's bytes are read.
    let differs = [("xmem_alloc_wc_256_or_break", alloc), ("xmem_free_bvh", free)]
        .into_iter()
        .find(|(_, f)| unsafe { std::slice::from_raw_parts((base + f.rva) as *const u8, f.entry.len()) } != f.entry);
    if let Some((name, f)) = differs {
        log::say(true, format_args!("hook: {name} at title+{:#x} is not the code the table names: {WITHOUT}", f.rva));
        return;
    }
    rt_host::arena_at(base + arena, hooks.and_then(|h| h.bvh_alloc_fail).map(|rva| base + rva));
    // The pager's windows: the title moves a structure's name from A to B in
    // its views and instances (`rt_host::windows_at`).
    let windows = hooks.and_then(|h| {
        h.stream_pager
            .map(|p| (p.window_a, p.window_size, p.window_b))
            .or(h.streamed.map(|s| (s.window_a, s.window_size, s.window_b)))
            .or(h.pieces.map(|p| (p.globals.window_a, p.globals.window_size, p.globals.window_b)))
    });
    match windows {
        Some((a, size, b)) => rt_host::windows_at(base + a, base + size, base + b),
        None => log::say(true, format_args!("hook: the pager's windows are not known for this build: structure views that name window B miss")),
    }
    let placed = [
        ("xmem_alloc_wc_256_or_break", alloc, bvh_alloc as *const () as usize, &BVH_ALLOC),
        ("xmem_free_bvh", free, bvh_freed as *const () as usize, &BVH_FREE),
    ];
    for (name, f, hook, original) in placed {
        // SAFETY: the table is for this exact image (its hash), mapped at
        // `base`, its entry compared above, and no title code runs yet. A
        // detour placed before the other fails runs the function as it was:
        // the layer answers nothing until both are placed.
        match unsafe { darner_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, original) } {
            Ok(()) => log::info(format_args!("hook: {name} at title+{:#x} (hardware ray tracing, in place)", f.rva)),
            Err(e) => {
                log::say(true, format_args!("hook: {name} at title+{:#x} not placed: {e}; {WITHOUT}", f.rva));
                return;
            }
        }
    }
    rt_host::memory_hooked();
}
