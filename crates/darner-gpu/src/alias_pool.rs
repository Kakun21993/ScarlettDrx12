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

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// How the title reserves its alias pool: kind, XMem flags, protection.
const POOL: (u32, u64, u32) = (0x2040_2000, 0x23, 0x2404);

/// Pool reservations alive at once, at most (the title keeps one; a new
/// one replaces the old).
const SLOTS: usize = 8;

/// The pool's ranges, start and end (0, 0: free), read without a lock by
/// the fault handler; written under [`WRITE`].
static RANGES: [(AtomicUsize, AtomicUsize); SLOTS] = [const { (AtomicUsize::new(0), AtomicUsize::new(0)) }; SLOTS];
static ANY: AtomicUsize = AtomicUsize::new(0);
static WRITE: Mutex<()> = Mutex::new(());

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
    if !on() || at == 0 || len == 0 {
        return;
    }
    let end = at.saturating_add(len);
    let pool = (kind, flags, protect) == POOL;
    let _w = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    for (s, e) in &RANGES {
        let (rs, re) = (s.load(Ordering::Acquire), e.load(Ordering::Acquire));
        if re == 0 {
            continue;
        }
        // One pool at a time: the title gives the whole pool back before it
        // reserves the next, which we do not see.
        if pool || (rs < end && at < re) {
            e.store(0, Ordering::Release);
            s.store(0, Ordering::Release);
            ANY.fetch_sub(1, Ordering::AcqRel);
            tracing::info!(at = format_args!("{rs:#x}"), len = re - rs, "alias pool: a reservation of it ended");
        }
    }
    if !pool {
        return;
    }
    if let Some((s, e)) = RANGES.iter().find(|(_, e)| e.load(Ordering::Acquire) == 0) {
        s.store(at, Ordering::Release);
        e.store(end, Ordering::Release);
        ANY.fetch_add(1, Ordering::AcqRel);
        install();
        tracing::info!(at = format_args!("{at:#x}"), mb = len >> 20, "alias pool reserved: its views stay uncommitted (DARNER_ALIAS_ON_CARD)");
    }
}

/// Whether all of `[at, at + len)` lies in a pool reservation.
pub fn in_pool(at: usize, len: usize) -> bool {
    if ANY.load(Ordering::Acquire) == 0 {
        return false;
    }
    let end = at.saturating_add(len.max(1));
    RANGES.iter().any(|(s, e)| {
        let re = e.load(Ordering::Acquire);
        re != 0 && s.load(Ordering::Acquire) <= at && end <= re
    })
}

/// Whether a view of physical pages mapped at `[at, at + len)` is left
/// uncommitted (`xmem` then skips its commit).
pub fn leave_uncommitted(at: usize, len: usize) -> bool {
    if !in_pool(at, len) {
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
    if !in_pool(at, 1) {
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
