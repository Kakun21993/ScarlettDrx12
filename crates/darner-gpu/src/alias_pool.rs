//! The title's alias pool on the card only (`DARNER_ALIAS_ON_CARD=1`; off by
//! default). Ported from CNF's regions.rs / xmem.rs (the uncommitted alias
//! pool section), adapted to Darner's xmem and fault handler.
//!
//! The title reserves one pool of addresses for the render targets and
//! pass-lifetime buffers of its render graph: `XMemVirtualAlloc(0, size,
//! MEM_RESERVE | 64 KiB pages, 0x23, 0x2404)`, the only call of its 23 with
//! these three arguments, and maps physical pages under it, the same pages
//! under resources whose passes do not overlap. No code of the title reads
//! or writes a pool resource's bytes with the CPU and none gets initial
//! data: the bytes live in the resources' copies on the card.
//!
//! Darner committed every page a view of the pool shows when it was mapped
//! (the sections are `SEC_RESERVE`, each view committed by `xmem`), so the
//! pool cost its full size in host RAM and commit charge. With the switch
//! on, views mapped inside a pool reservation are left uncommitted:
//! addresses to place resources at, and no memory. An access there all the
//! same (the title's, or a copy of ours) faults, and the handler here
//! commits that 64 KiB page and lets the access run again, counting it: the
//! RAM saved is what nothing touches.
//!
//! Everything here is behind the switch: off, [`on`] is one cached test,
//! nothing is recorded and no handler is installed.
//!
//! `DARNER_PLACEHOLDER_LAZY=1` (off by default; [`placeholder_lazy`]) does
//! the same for two views and works beside `DARNER_POOL_OWNED`: the pool's
//! views, and the view of all of the stream pool's physical pages the title
//! maps when it allocates them (6,236 MB committed and 0 resident in the RAM
//! census of 2026-12-06; the pool's pages are used through the pager's
//! windows). The views are left uncommitted by `xmem`, which keeps them in
//! its books and commits a touched 64 KiB page through the hook it gives
//! here ([`use_placeholder_lazy`]): that one also marks the page committed
//! in the section's own record, so other views of it count it. This module
//! keeps the ranges (the stream pool's as [`stream_placeholder`]), the
//! counts, and the line every 600 frames ([`line`]).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};

/// How the title reserves its alias pool: kind, XMem flags, protection.
const POOL: (u32, u64, u32) = (0x2040_2000, 0x23, 0x2404);

/// Pool reservations alive at once, at most (the title keeps one; a new
/// one replaces the old).
const SLOTS: usize = 8;

/// The pool's ranges, start and end (0, 0: free), read without a lock by
/// the fault handler; written under [`WRITE`].
static RANGES: [(AtomicUsize, AtomicUsize); SLOTS] = [const { (AtomicUsize::new(0), AtomicUsize::new(0)) }; SLOTS];
/// What each range of [`RANGES`] is: [`Lazy::Alias`] or [`Lazy::Stream`];
/// stored before its end.
static KINDS: [AtomicU8; SLOTS] = [const { AtomicU8::new(0) }; SLOTS];
static ANY: AtomicUsize = AtomicUsize::new(0);
static WRITE: Mutex<()> = Mutex::new(());

/// The two views [`placeholder_lazy`] leaves uncommitted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lazy {
    /// The alias pool's views.
    Alias = 0,
    /// The view of all of the stream pool's physical pages.
    Stream = 1,
}

/// `DARNER_PLACEHOLDER_LAZY=1`, read once.
pub fn placeholder_lazy() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("DARNER_PLACEHOLDER_LAZY").is_some_and(|v| v == "1");
        if on {
            tracing::info!("DARNER_PLACEHOLDER_LAZY=1: the alias pool's views and the stream pool's placeholder view are mapped uncommitted, a page committed when touched");
        }
        on
    })
}

/// Whether pool reservations are recorded: for either switch.
fn recording() -> bool {
    on() || placeholder_lazy()
}

/// Bytes of views mapped in the pool and left uncommitted (0), 64 KiB pages
/// committed by an access (1).
static STATS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

const PAGE: usize = 64 << 10;

/// `DARNER_ALIAS_ON_CARD=1`.
pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let asked = std::env::var_os("DARNER_ALIAS_ON_CARD").is_some_and(|v| v == "1");
        // Ours (`crate::poolheap`, `DARNER_POOL_OWNED`, on by default) owns
        // the same pool: it wins.
        if asked && crate::poolheap::on() {
            tracing::warn!("DARNER_ALIAS_ON_CARD=1 ignored: DARNER_POOL_OWNED owns the alias pool (set DARNER_POOL_OWNED=0 for this one)");
            return false;
        }
        let on = asked;
        if on {
            tracing::info!("DARNER_ALIAS_ON_CARD=1: the title's alias pool is mapped uncommitted (its targets live on the card only)");
        }
        on
    })
}

/// A reservation the title made at an address of our choice, with its own
/// arguments: the pool's is recorded (replacing an earlier pool), any other
/// that lies over a pool range ends it.
pub fn reserved(at: usize, len: usize, kind: u32, flags: u64, protect: u32) {
    if !recording() || at == 0 || len == 0 {
        return;
    }
    let end = at.saturating_add(len);
    let pool = (kind, flags, protect) == POOL;
    let _w = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    for (i, (s, e)) in RANGES.iter().enumerate() {
        let (rs, re) = (s.load(Ordering::Acquire), e.load(Ordering::Acquire));
        if re == 0 {
            continue;
        }
        // One pool at a time: the title gives the whole pool back before it
        // reserves the next, which we do not see. (The stream pool's range
        // ends only under a new reservation.)
        let alias = KINDS[i].load(Ordering::Acquire) == Lazy::Alias as u8;
        if (pool && alias) || (rs < end && at < re) {
            e.store(0, Ordering::Release);
            s.store(0, Ordering::Release);
            ANY.fetch_sub(1, Ordering::AcqRel);
            tracing::info!(at = format_args!("{rs:#x}"), len = re - rs, alias, "alias pool: a reservation of it ended");
        }
    }
    if !pool {
        return;
    }
    if take_slot(at, end, Lazy::Alias) {
        install();
        tracing::info!(
            at = format_args!("{at:#x}"),
            mb = len >> 20,
            "alias pool reserved: its views stay uncommitted ({})",
            if on() { "DARNER_ALIAS_ON_CARD" } else { "DARNER_PLACEHOLDER_LAZY" }
        );
    }
}

/// Records `[at, end)` as a range of `kind` in a free slot; whether there
/// was one. Under [`WRITE`].
fn take_slot(at: usize, end: usize, kind: Lazy) -> bool {
    let Some(i) = RANGES.iter().position(|(_, e)| e.load(Ordering::Acquire) == 0) else {
        return false;
    };
    KINDS[i].store(kind as u8, Ordering::Release);
    RANGES[i].0.store(at, Ordering::Release);
    RANGES[i].1.store(end, Ordering::Release);
    ANY.fetch_add(1, Ordering::AcqRel);
    true
}

/// The view of all of the stream pool's pages is at `[at, at + len)`
/// (`xmem`, which asks only with [`placeholder_lazy`] on): views there are
/// left uncommitted from now on, until a reservation over the range ends it
/// ([`reserved`]).
pub fn stream_placeholder(at: usize, len: usize) {
    if at == 0 || len == 0 || in_kind(at, len, Lazy::Stream) {
        return;
    }
    let _w = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    if take_slot(at, at.saturating_add(len), Lazy::Stream) {
        install();
        tracing::info!(at = format_args!("{at:#x}"), mb = len >> 20, "the stream pool's placeholder view stays uncommitted (DARNER_PLACEHOLDER_LAZY)");
    }
}

/// Whether all of `[at, at + len)` lies in a range of `kind`.
fn in_kind(at: usize, len: usize, kind: Lazy) -> bool {
    if ANY.load(Ordering::Acquire) == 0 {
        return false;
    }
    let end = at.saturating_add(len.max(1));
    RANGES.iter().zip(&KINDS).any(|((s, e), k)| {
        let re = e.load(Ordering::Acquire);
        re != 0 && k.load(Ordering::Acquire) == kind as u8 && s.load(Ordering::Acquire) <= at && end <= re
    })
}

/// Whether all of `[at, at + len)` lies in a pool reservation.
pub fn in_pool(at: usize, len: usize) -> bool {
    in_kind(at, len, Lazy::Alias)
}

/// Whether all of `[at, at + len)` lies in the stream pool's placeholder
/// view ([`stream_placeholder`]).
pub fn in_stream_placeholder(at: usize, len: usize) -> bool {
    in_kind(at, len, Lazy::Stream)
}

/// Whether any of `[at, at + len)` lies in a recorded range of either kind:
/// the cheap test before `xmem`'s books are looked at.
pub fn lazy_region(at: usize, len: usize) -> bool {
    if ANY.load(Ordering::Acquire) == 0 {
        return false;
    }
    let end = at.saturating_add(len.max(1));
    RANGES.iter().any(|(s, e)| {
        let re = e.load(Ordering::Acquire);
        re != 0 && s.load(Ordering::Acquire) < end && at < re
    })
}

/// Whether a view of physical pages mapped at `[at, at + len)` is left
/// uncommitted (`xmem` then skips its commit).
pub fn leave_uncommitted(at: usize, len: usize) -> bool {
    // (Recorded for `DARNER_PLACEHOLDER_LAZY` alone: `xmem` decides itself.)
    if !on() || !in_pool(at, len) {
        return false;
    }
    let bytes = STATS[0].fetch_add(len as u64, Ordering::Relaxed) + len as u64;
    let before = bytes - len as u64;
    // Said at each 256 MiB.
    if bytes >> 28 != before >> 28 {
        tracing::info!(
            mb = bytes >> 20,
            touched_mb = (STATS[1].load(Ordering::Relaxed) * PAGE as u64) >> 20,
            "alias pool: views mapped uncommitted so far, and pages committed by an access"
        );
    }
    true
}

/// Mapped uncommitted, committed by an access: bytes.
pub fn stats() -> (u64, u64) {
    (STATS[0].load(Ordering::Relaxed), STATS[1].load(Ordering::Relaxed) * PAGE as u64)
}

/// An access violation at `at` (`code`: where it came from, `write`: a
/// write): if it is a reserved page of a mapped view in the pool, the page
/// is committed and `true` says the access may run again. No lock is
/// taken; called from vectored handlers (ours and `crate::watch`'s, which
/// sees our own copies' faults first).
pub fn fault(at: usize, code: usize, write: bool) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_MAPPED, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_READWRITE, VirtualAlloc, VirtualQuery,
    };
    // `xmem`'s views left uncommitted (`DARNER_PLACEHOLDER_LAZY`): it
    // commits the page and marks it in the section's record.
    if let Some(commit) = LAZY_FAULT.get()
        && lazy_region(at, 1)
        && commit(at, code, write)
    {
        return true;
    }
    // (`DARNER_ALIAS_ON_CARD`'s own path: the pool may be recorded for
    // `DARNER_PLACEHOLDER_LAZY` alone, whose views the hook above takes.)
    if !on() || !in_pool(at, 1) {
        return false;
    }
    let page = at & !(PAGE - 1);
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: queries our own address space into `info`.
    let known = unsafe { VirtualQuery(page as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } != 0;
    if !known || info.Type != MEM_MAPPED || info.State != MEM_RESERVE {
        return false;
    }
    // The view is 64 KiB aligned and a multiple of 64 KiB long (physical
    // pages), so the page lies in it whole; else commit the 4 KiB page.
    let (from, len) = if info.BaseAddress as usize <= page && page + PAGE <= info.BaseAddress as usize + info.RegionSize {
        (page, PAGE)
    } else {
        (at & !0xFFF, 0x1000)
    };
    // SAFETY: reserved pages of a view of a reserved section of ours.
    if unsafe { VirtualAlloc(from as *const _, len, MEM_COMMIT, PAGE_READWRITE) }.is_null() {
        return false;
    }
    let n = STATS[1].fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 8 || n.is_power_of_two() {
        tracing::warn!(
            n,
            at = format_args!("{at:#x}"),
            code = format_args!("{code:#x}"),
            write,
            "alias pool: its memory was accessed, the page committed (DARNER_ALIAS_ON_CARD)"
        );
    }
    true
}

/// `xmem`'s commit of a touched page of a view it left uncommitted
/// ([`placeholder_lazy`]): `(address, code, write)`, whether the access may
/// run again. Takes no lock that a thread touching title memory may hold.
static LAZY_FAULT: std::sync::OnceLock<fn(usize, usize, bool) -> bool> = std::sync::OnceLock::new();

/// `xmem` leaves views uncommitted ([`placeholder_lazy`]): [`fault`] asks
/// `commit` first, and the handler is installed.
pub fn use_placeholder_lazy(commit: fn(usize, usize, bool) -> bool) {
    let _ = LAZY_FAULT.set(commit);
    install();
}

/// Per [`Lazy`]: 64 KiB blocks committed on first touch, and their bytes,
/// since the start.
static LAZY_STATS: [[AtomicU64; 2]; 2] = [const { [const { AtomicU64::new(0) }; 2] }; 2];

/// The first distinct code addresses whose access committed a block (0:
/// none yet).
static LAZY_CODES: [AtomicUsize; 8] = [const { AtomicUsize::new(0) }; 8];

/// A block of `bytes` of `pool` was committed by a touch (`xmem`).
pub fn lazy_committed(pool: Lazy, bytes: usize) {
    LAZY_STATS[pool as usize][0].fetch_add(1, Ordering::Relaxed);
    LAZY_STATS[pool as usize][1].fetch_add(bytes as u64, Ordering::Relaxed);
}

/// Code at `code` touched a view left uncommitted: kept if it is one of the
/// first [`LAZY_CODES`] distinct ones. No lock (a fault handler calls it).
pub fn lazy_touched_by(code: usize) {
    if code == 0 {
        return;
    }
    for slot in &LAZY_CODES {
        match slot.compare_exchange(0, code, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return,
            Err(there) if there == code => return,
            Err(_) => {}
        }
    }
}

/// Blocks and bytes committed on first touch since the start, per [`Lazy`].
pub fn lazy_stats() -> [(u64, u64); 2] {
    std::array::from_fn(|p| (LAZY_STATS[p][0].load(Ordering::Relaxed), LAZY_STATS[p][1].load(Ordering::Relaxed)))
}

/// Frames since the last [`line`].
static FRAMES: Mutex<f64> = Mutex::new(0.0);

/// With the frame-rate line, while [`placeholder_lazy`] is on: every 600
/// frames, the blocks committed on first touch per view since the start,
/// and the first code addresses that touched them.
pub(crate) fn line(frames: f64) {
    if !placeholder_lazy() {
        return;
    }
    {
        let mut since = FRAMES.lock().unwrap_or_else(|e| e.into_inner());
        *since += frames;
        if *since < 600.0 {
            return;
        }
        *since = 0.0;
    }
    let [alias, stream] = lazy_stats();
    let mut modules = crate::ramcensus::Modules::new();
    let codes: Vec<String> = LAZY_CODES
        .iter()
        .map(|c| c.load(Ordering::Relaxed))
        .take_while(|&c| c != 0)
        .map(|c| modules.place(c))
        .collect();
    tracing::info!(
        "placeholder views committed on first touch (DARNER_PLACEHOLDER_LAZY), since the start: alias pool {} blocks ({} MB), stream pool placeholder {} blocks ({} MB); first touching code: {}",
        alias.0,
        alias.1 >> 20,
        stream.0,
        stream.1 >> 20,
        if codes.is_empty() { "none".to_string() } else { codes.join(", ") }
    );
}

/// The handler for accesses that come before `crate::watch`'s is installed.
fn install() {
    use windows_sys::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, NTSTATUS};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
    };
    unsafe extern "system" fn touched(info: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: the system passes the exception being dispatched.
        let r = unsafe { &*(*info).ExceptionRecord };
        if r.ExceptionCode != EXCEPTION_ACCESS_VIOLATION as NTSTATUS || r.NumberParameters < 2 || r.ExceptionInformation[0] > 1 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        if fault(r.ExceptionInformation[1], r.ExceptionAddress as usize, r.ExceptionInformation[0] == 1) {
            EXCEPTION_CONTINUE_EXECUTION
        } else {
            EXCEPTION_CONTINUE_SEARCH
        }
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: the handler reads the record it is given and commits memory
    // of a view of ours.
    ONCE.call_once(|| unsafe {
        AddVectoredExceptionHandler(1, Some(touched));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pool's arguments are recorded, another reservation over it ends
    /// it, and a second pool replaces the first.
    #[test]
    fn pool_ranges_follow_the_titles_reservations() {
        // SAFETY: tests of this module only; the switch is read once.
        // (`DARNER_POOL_OWNED`, ours, would win over it.)
        unsafe { std::env::set_var("DARNER_POOL_OWNED", "0") };
        unsafe { std::env::set_var("DARNER_ALIAS_ON_CARD", "1") };
        assert!(on());
        let (k, f, p) = POOL;
        reserved(0x1_0000_0000, 0x100_0000, k, f, p);
        assert!(in_pool(0x1_0000_0000, 0x10000));
        assert!(in_pool(0x1_00ff_0000, 0x10000));
        assert!(!in_pool(0x1_00ff_0000, 0x20000));
        // Not the pool's arguments, elsewhere: nothing changes.
        reserved(0x2_0000_0000, 0x10000, k, f, 0x2004);
        assert!(in_pool(0x1_0000_0000, 1));
        assert!(!in_pool(0x2_0000_0000, 1));
        // The next pool: the first ends.
        reserved(0x3_0000_0000, 0x10_0000, k, f, p);
        assert!(!in_pool(0x1_0000_0000, 1));
        assert!(in_pool(0x3_0000_0000, 1));
        // Another reservation over it ends it.
        reserved(0x3_0008_0000, 0x10000, 0x2000, 0, 0x4);
        assert!(!in_pool(0x3_0000_0000, 1));
        assert!(!leave_uncommitted(0x3_0000_0000, 0x10000));
        an_access_commits_a_reserved_view_page();
    }

    /// A reserved page of a view in the pool is committed by an access.
    /// (Run by the test above: the ranges are global.)
    fn an_access_commits_a_reserved_view_page() {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, PAGE_READWRITE, SEC_RESERVE, UnmapViewOfFile,
            MEMORY_MAPPED_VIEW_ADDRESS,
        };
        const SIZE: usize = 4 * PAGE;
        // SAFETY: a new pagefile section, reserved.
        let section = unsafe {
            CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE | SEC_RESERVE, 0, SIZE as u32, std::ptr::null())
        };
        assert!(!section.is_null());
        // SAFETY: a view of the whole section.
        let view = unsafe { MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, SIZE) }.Value as usize;
        assert_ne!(view, 0);
        let (k, f, p) = POOL;
        reserved(view, SIZE, k, f, p);
        assert!(leave_uncommitted(view, SIZE));
        let before = stats().1;
        // SAFETY: the view's second page, reserved: the fault commits it.
        unsafe { std::ptr::write_volatile((view + PAGE + 8) as *mut u32, 7) };
        assert_eq!(unsafe { std::ptr::read_volatile((view + PAGE + 8) as *const u32) }, 7);
        assert!(stats().1 > before);
        reserved(view, SIZE, 0x2000, 0, 0x4);
        // SAFETY: our view and section.
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: view as *mut _ });
            windows_sys::Win32::Foundation::CloseHandle(section);
        }
    }
}
