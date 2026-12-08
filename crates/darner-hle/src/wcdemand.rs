//! The title's write-combined heap committed as it is used
//! (`DARNER_WC_ON_DEMAND=1`, off by default; ported from the port source's
//! `crates/*-gpu/src/wcdemand.rs`, GPL-3.0 as ours: the commit on
//! demand only, not the port source's larger heap or its alias pool).
//!
//! The title commits the whole heap at start (`xmem_init_memtype_heaps`:
//! `XMemVirtualAlloc` with kind 0x2000_3000, flags 0x283, protection
//! 0x2404; 1,277 MB on Series S, 2,199 MB on Series X, `DARNER_RT_HEAP_MB`
//! when that is set) and its allocator hands out ranges of it. The
//! allocator keeps its books beside the heap, not in it, and takes and
//! frees through two entries of its class (`xmem_extheap_alloc_vfn`,
//! `xmem_extheap_free_vfn`). Nothing of the title's needs a byte of the heap
//! outside a live allocation, and none relies on an allocation's memory
//! being cleared.
//!
//! So with the switch the heap is only reserved ([`on_demand`], asked by
//! `XMemVirtualAlloc`), and the two entries are hooked: an allocation's
//! pages are committed when the allocator hands it out ([`allocated`]),
//! and when it is freed the pages no live neighbour shares are given back
//! ([`freeing`]). The process's commit is then what the title has
//! allocated, not the console's worst case.
//!
//! The GPU side sees the heap as any watched title memory: told
//! (`darner_gpu::title_memory_allocated`) after a commit and
//! (`darner_gpu::title_memory_freed`) before a decommit, as `pager` does.
//! That free forgets the heap's write-combined mark and cuts its protection
//! record; both are put back at once for the heap (they are the
//! reservation's, not the allocation's).
//!
//! Only pages that are reserved are committed: a page a neighbour shares may
//! carry a protection of the GPU side's (`gpu_owned`, `readwatch`), which a
//! commit over it would undo.
//!
//! The pages are given back before the allocator hears of the free: until
//! then no other allocation can be handed their range, and one handed a
//! neighbouring range meanwhile commits its own pages again before its
//! caller has the address.
//!
//! On the console a freed range stays readable. A read or write of the
//! heap's reserved pages (the title's after a free, or one of ours of a
//! buffer just released) faults; the handler commits the page and has the
//! instruction run again. The GPU side hears of such a page at the next
//! commit or free (a handler takes no lock of theirs).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};

use darner_gpu::memcalls::sys::{MEM_COMMIT, MEM_DECOMMIT, MEM_RESERVE, MEMORY_BASIC_INFORMATION, VirtualAlloc, VirtualFree, VirtualQuery};
use darner_loader::callhook::{self, Regs};

/// The host's page.
const PAGE: usize = 4096;

/// How the title asks for the heap: kind, flags, protection (of its
/// `XMemVirtualAlloc` calls only the heap's passes these three).
const HEAP_ASK: (u32, u64, u32) = (0x2000_3000, 0x283, 0x2404);

/// `DARNER_WC_ON_DEMAND=1`.
pub fn wanted() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("DARNER_WC_ON_DEMAND").is_ok_and(|v| v.trim() == "1"))
}

/// The title's allocator object for the heap, 0 until [`install`].
static ALLOCATOR: AtomicUsize = AtomicUsize::new(0);
/// The stub the hooked allocation returns to.
static AFTER: AtomicUsize = AtomicUsize::new(0);
/// The heap's reservation, zeros until [`reserved`].
static RANGE: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];
/// The host protection its pages are committed with, and the console's
/// protection the title asked for (put back on the GPU side's records).
static PROTECT: AtomicU32 = AtomicU32::new(0);
static ASKED: AtomicU32 = AtomicU32::new(0);
/// Live allocations by address: their lengths.
static LIVE: Mutex<BTreeMap<usize, usize>> = Mutex::new(BTreeMap::new());
/// Pages the fault handler committed, not yet told to the GPU side.
static PENDING: [AtomicUsize; 64] = [const { AtomicUsize::new(0) }; 64];

/// Counts: bytes committed for live allocations now ([`NOW`]) and at most,
/// pages committed by the handler, commits the host refused, decommits it
/// refused, commits, decommits.
static COUNTS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
const NOW: usize = 0;
const PEAK: usize = 1;
const FAULTS: usize = 2;
const REFUSED: usize = 3;
const KEPT: usize = 4;
const COMMITS: usize = 5;
const DECOMMITS: usize = 6;

thread_local! {
    /// Of each hooked allocation running on this thread: its return address
    /// and the size asked for.
    static CALLS: RefCell<Vec<(u64, usize)>> = const { RefCell::new(Vec::new()) };
}

/// Hooks the allocator's two entries (`alloc` and `free`: address and the
/// first whole instructions there) for the allocator object at `allocator`;
/// from then on the heap's reservation is made without its commit. Both or
/// neither: the bytes of both are compared first.
///
/// # Safety
/// The addresses are in the mapped title image, whose build the table is
/// for, and no title code runs yet.
pub unsafe fn install(allocator: usize, alloc: (usize, &[u8]), free: (usize, &[u8])) -> Result<(), String> {
    for (name, (at, entry)) in [("xmem_extheap_alloc_vfn", alloc), ("xmem_extheap_free_vfn", free)] {
        // SAFETY: the caller's mapped image.
        if unsafe { std::slice::from_raw_parts(at as *const u8, entry.len()) } != entry {
            return Err(format!("{name} at {at:#x} is not the code the table names"));
        }
    }
    let stub = callhook::after_stub(alloc_returned).map_err(|e| format!("no return stub: {e}"))?;
    AFTER.store(stub, Relaxed);
    // SAFETY: compared above; by the caller's promise nothing runs yet. The
    // allocation's hook goes first: alone (not armed) it does nothing.
    unsafe { callhook::hook_entry(alloc.0, alloc.1, alloc_entered) }.map_err(|e| format!("xmem_extheap_alloc_vfn: {e}"))?;
    // SAFETY: as above.
    unsafe { callhook::hook_entry(free.0, free.1, free_entered) }.map_err(|e| format!("xmem_extheap_free_vfn: {e} (the heap stays committed whole)"))?;
    ALLOCATOR.store(allocator, Relaxed);
    Ok(())
}

/// Before `xmem_extheap_alloc_vfn(allocator, size, align)`: for the heap's
/// allocator, its return is taken so that [`alloc_returned`] sees the address.
unsafe extern "C" fn alloc_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved registers and stack return slot.
    let regs = unsafe { &mut *regs };
    if regs.rcx as usize != ALLOCATOR.load(Relaxed) || RANGE[0].load(Relaxed) == 0 {
        return;
    }
    CALLS.with(|c| c.borrow_mut().push((regs.ret, regs.rdx as usize)));
    regs.ret = AFTER.load(Relaxed) as u64;
}

/// `xmem_extheap_alloc_vfn` returned `rax` to the stub: its pages are
/// committed, then it goes back to its caller.
unsafe extern "C" fn alloc_returned(rax: u64, slot: *mut u64) {
    let Some((ret, size)) = CALLS.with(|c| c.borrow_mut().pop()) else {
        std::process::abort();
    };
    // SAFETY: `after_code`'s return-address slot on the stack.
    unsafe { *slot = ret };
    allocated(ALLOCATOR.load(Relaxed), rax as usize, size);
}

/// Before `xmem_extheap_free_vfn(allocator, address)`.
unsafe extern "C" fn free_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved registers.
    let regs = unsafe { &*regs };
    freeing(regs.rcx as usize, regs.rdx as usize);
}

/// Whether `XMemVirtualAlloc` with these arguments is the heap's
/// reservation, to be made without its commit: the first such call once
/// the hooks are in.
pub(crate) fn on_demand(base_null: bool, kind: u32, flags: u64, protect: u32) -> bool {
    base_null && ALLOCATOR.load(Relaxed) != 0 && RANGE[0].load(Relaxed) == 0 && (kind, flags, protect) == HEAP_ASK
}

/// The heap was reserved at `[base, base + len)`, its pages to be committed
/// with the host protection `protect`; `asked` is the title's protection.
pub(crate) fn reserved(base: usize, len: usize, protect: u32, asked: u32) {
    PROTECT.store(protect, Relaxed);
    ASKED.store(asked, Relaxed);
    RANGE[1].store(base + len, Relaxed);
    RANGE[0].store(base, Relaxed);
    install_handler();
    tracing::info!(
        at = format_args!("{base:#x}"),
        mb = len >> 20,
        "write-combined heap reserved, committed as the title allocates from it (DARNER_WC_ON_DEMAND)"
    );
}

fn in_range(at: usize) -> bool {
    let base = RANGE[0].load(Relaxed);
    base != 0 && base <= at && at < RANGE[1].load(Relaxed)
}

fn live() -> std::sync::MutexGuard<'static, BTreeMap<usize, usize>> {
    LIVE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The pages the handler committed, told to the GPU side.
fn tell_pending() {
    for slot in &PENDING {
        let page = slot.swap(0, Relaxed);
        if page != 0 {
            darner_gpu::title_memory_allocated(page, PAGE);
        }
    }
}

/// The runs of `[from, to)` that are reserved and not committed, in order.
fn reserved_runs(from: usize, to: usize) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut at = from;
    while at < to {
        // SAFETY: plain data, filled by the call.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is an out-parameter of the right size.
        if unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
            break;
        }
        let end = (info.BaseAddress as usize).saturating_add(info.RegionSize).min(to);
        if end <= at {
            break;
        }
        if info.State == MEM_RESERVE {
            runs.push((at, end - at));
        }
        at = end;
    }
    runs
}

/// The allocator object `allocator` handed out `[at, at + len)`: its pages
/// are committed before the caller has the address.
pub fn allocated(allocator: usize, at: usize, len: usize) {
    if at == 0 || allocator != ALLOCATOR.load(Relaxed) || !in_range(at) {
        return;
    }
    tell_pending();
    let len = len.max(1);
    let (from, to) = (at & !(PAGE - 1), (at + len).next_multiple_of(PAGE).min(RANGE[1].load(Relaxed)));
    let mut live = live();
    live.insert(at, len);
    for (run, n) in reserved_runs(from, to) {
        // SAFETY: reserved pages of the heap's reservation.
        let done = unsafe { VirtualAlloc(run as *const _, n, MEM_COMMIT, PROTECT.load(Relaxed)) };
        if done.is_null() {
            let error = std::io::Error::last_os_error();
            if COUNTS[REFUSED].fetch_add(1, Relaxed) < 8 {
                tracing::error!(at = format_args!("{run:#x}"), n, %error, "write-combined heap: an allocation's pages could not be committed");
            }
            continue;
        }
        COUNTS[COMMITS].fetch_add(1, Relaxed);
        darner_gpu::title_memory_allocated(run, n);
    }
    let now = COUNTS[NOW].fetch_add((to - from) as u64, Relaxed) + (to - from) as u64;
    let before = COUNTS[PEAK].fetch_max(now, Relaxed);
    // Said at each new peak of another 256 MB.
    if now >> 28 > before >> 28 {
        say("new peak");
    }
}

/// The allocator object `allocator` is about to free the allocation at
/// `at`: the pages no live neighbour shares are given back.
pub fn freeing(allocator: usize, at: usize) {
    if at == 0 || allocator != ALLOCATOR.load(Relaxed) || !in_range(at) {
        return;
    }
    tell_pending();
    let mut live = live();
    let Some(len) = live.remove(&at) else {
        return;
    };
    let below = live.range(..at).next_back().map_or(0, |(&a, &n)| a + n);
    let above = live.range(at..).next().map_or(usize::MAX, |(&a, _)| a);
    let from = (at & !(PAGE - 1)).max(below.next_multiple_of(PAGE));
    let to = (at + len).next_multiple_of(PAGE).min(above & !(PAGE - 1)).min(RANGE[1].load(Relaxed));
    // What the commit counted and this does not give back stays counted with
    // the neighbours that share it: the figure is pages, a page two
    // allocations share counted by each.
    let counted = ((at + len).next_multiple_of(PAGE).min(RANGE[1].load(Relaxed)) - (at & !(PAGE - 1))) as u64;
    let _ = COUNTS[NOW].fetch_update(Relaxed, Relaxed, |n| Some(n.saturating_sub(counted)));
    if from >= to {
        return;
    }
    let (base, end) = (RANGE[0].load(Relaxed), RANGE[1].load(Relaxed));
    darner_gpu::title_memory_freed(from, to - from);
    // The reservation's own marks, which that free took: the heap stays
    // write-combined memory of the protection the title asked for.
    darner_gpu::title_memory_write_combined(base, end - base);
    crate::modules::xmem::note_heap_protection(from, to - from, ASKED.load(Relaxed));
    // SAFETY: whole pages of the heap's reservation that no live allocation
    // reaches; the allocator has not freed the range yet, so none is handed
    // it meanwhile.
    if unsafe { VirtualFree(from as *mut _, to - from, MEM_DECOMMIT) } == 0 {
        // (A host heap opened on the pages that still stands: they stay.)
        let error = std::io::Error::last_os_error();
        if COUNTS[KEPT].fetch_add(1, Relaxed) < 8 {
            tracing::warn!(at = format_args!("{from:#x}"), len = to - from, %error, "write-combined heap: freed pages could not be given back");
        }
        return;
    }
    COUNTS[DECOMMITS].fetch_add(1, Relaxed);
}

/// The figures, in the log.
fn say(what: &str) {
    let c: [u64; 7] = std::array::from_fn(|i| COUNTS[i].load(Relaxed));
    tracing::info!(
        now_mb = c[NOW] >> 20,
        peak_mb = c[PEAK] >> 20,
        heap_mb = (RANGE[1].load(Relaxed) - RANGE[0].load(Relaxed)) >> 20,
        commits = c[COMMITS],
        decommits = c[DECOMMITS],
        faulted_pages = c[FAULTS],
        refused = c[REFUSED],
        kept = c[KEPT],
        "write-combined heap on demand: {what}"
    );
}

/// Installs the handler for an access of the heap's reserved pages, once.
fn install_handler() {
    use windows_sys::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, NTSTATUS};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
    };
    use windows_sys::Win32::System::Memory as m;
    unsafe extern "system" fn outside(info: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: the system passes the exception being dispatched.
        let r = unsafe { &*(*info).ExceptionRecord };
        if r.ExceptionCode != EXCEPTION_ACCESS_VIOLATION as NTSTATUS || r.NumberParameters < 2 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let (what, at) = (r.ExceptionInformation[0], r.ExceptionInformation[1]);
        if what > 1 || !in_range(at) {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let page = at & !(PAGE - 1);
        // A committed page that faults is another handler's (a protection of
        // the GPU side's): left to it.
        // SAFETY: plain data, filled by the call.
        let mut q: m::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `q` is an out-parameter of the right size.
        if unsafe { m::VirtualQuery(page as *const _, &mut q, size_of::<m::MEMORY_BASIC_INFORMATION>()) } == 0
            || q.State != m::MEM_RESERVE
        {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        // SAFETY: a reserved page of the heap's reservation. No lock is
        // taken: a free giving the same page back at this moment leaves it
        // to fault once more.
        if unsafe { m::VirtualAlloc(page as *const _, PAGE, m::MEM_COMMIT, PROTECT.load(Relaxed)) }.is_null() {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        // Told to the GPU side later ([`tell_pending`]); a full list leaves
        // it to the GPU side's own look at its holes.
        for slot in &PENDING {
            if slot.compare_exchange(0, page, Relaxed, Relaxed).is_ok() {
                break;
            }
        }
        if COUNTS[FAULTS].fetch_add(1, Relaxed) < 8 {
            tracing::warn!(
                at = format_args!("{at:#x}"),
                code = format_args!("{:#x}", r.ExceptionAddress as usize),
                write = what == 1,
                "write-combined heap: an access outside a live allocation, its page committed"
            );
        }
        EXCEPTION_CONTINUE_EXECUTION
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: a handler that reads the record it is given and commits memory
    // of ours.
    ONCE.call_once(|| unsafe {
        AddVectoredExceptionHandler(1, Some(outside));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A heap of ours, reserved, with the hooks' state armed by hand: an
    /// allocation commits its pages, a free gives back those no neighbour
    /// shares, and a touch of a freed page is committed by the handler.
    #[test]
    fn commits_on_hand_out_and_gives_back_on_free() {
        const LEN: usize = 64 * PAGE;
        // SAFETY: a fresh reservation of ours.
        let base = unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE, 4) } as usize;
        assert_ne!(base, 0);
        let allocator = 0x1234_5678;
        ALLOCATOR.store(allocator, Relaxed);
        reserved(base, LEN, 4, 0x2404);
        let state = |at: usize| {
            // SAFETY: plain data, filled by the call.
            let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: an out-parameter of the right size.
            unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
            info.State
        };
        // Another allocator's hand-out changes nothing.
        allocated(allocator + 8, base, PAGE);
        assert_eq!(state(base), MEM_RESERVE);
        // Two allocations sharing page 1.
        let (a, b) = (base + 0x100, base + PAGE + 0x800);
        allocated(allocator, a, PAGE + 0x100);
        allocated(allocator, b, 2 * PAGE);
        for p in 0..4 {
            assert_eq!(state(base + p * PAGE), MEM_COMMIT, "page {p}");
        }
        assert_eq!(state(base + 4 * PAGE), MEM_RESERVE);
        // SAFETY: committed pages of ours.
        unsafe { (b as *mut u8).write_volatile(7) };
        // Freeing a: page 0 goes, page 1 (b's too) stays.
        freeing(allocator, a);
        assert_eq!(state(base), MEM_RESERVE);
        assert_eq!(state(base + PAGE), MEM_COMMIT);
        // SAFETY: as above.
        assert_eq!(unsafe { (b as *const u8).read_volatile() }, 7);
        // A touch of page 0 now faults and is committed again.
        // SAFETY: a page of the heap; the handler commits it.
        unsafe { (base as *mut u8).write_volatile(1) };
        assert_eq!(state(base), MEM_COMMIT);
        assert!(COUNTS[FAULTS].load(Relaxed) >= 1);
        freeing(allocator, b);
        for p in 1..4 {
            assert_eq!(state(base + p * PAGE), MEM_RESERVE, "page {p}");
        }
        assert!(live().is_empty());
        // A free of an address never handed out changes nothing.
        freeing(allocator, base + 8 * PAGE);
        ALLOCATOR.store(0, Relaxed);
    }
}
