//! mimalloc's own figures (the global allocator's library, v3, linked
//! statically): what it reserved and committed from the system, and where
//! its arenas lie.
//!
//! - `mi_subproc_stats_get_exclusive(mi_subproc_main())`: the main
//!   sub-process's statistics as mimalloc keeps them, `reserved` and
//!   `committed` (current and peak) among the essential ones kept in every
//!   build. (`mi_process_info` reads the same `committed` and then
//!   overwrites it with the process's `PagefileUsage`, which is why it gave
//!   the process commit.) The structure is version 5 of `mimalloc-stats.h`;
//!   the call checks its size and version and fails on another library.
//! - Arenas: mimalloc has no call that lists them, but
//!   `mi_debug_show_arenas` prints each one's id (`arena N at <id>`), and an
//!   arena's id is its start; `mi_arena_area(id)` gives its size. The print
//!   goes to the output function `mi_register_output` sets, set to ours for
//!   that call and put back to stderr after (mimalloc's start-up default is
//!   stderr behind a buffer; it has no call to read the one that was set).
//!   Memory mimalloc took from the system outside arenas (huge blocks over
//!   its arena limit, its own metadata) is not in them.

use std::ffi::{c_char, c_void};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// `mi_stats_t` of `mimalloc-stats.h` version 5: two `size_t`, 15 counts of
/// three `i64` and 21 counters of one, 4 reserved counts and counters,
/// 74 + 74 bins and 6 chunk bins of counts.
const STATS_BYTES: usize = 16 + 15 * 24 + 21 * 8 + 4 * 24 + 4 * 8 + (74 + 74 + 6) * 24;
const STATS_VERSION: usize = 5;
/// `i64` indices: `reserved` follows `pages` (count: total, peak, current).
const RESERVED_PEAK: usize = 2 + 3 + 1;
const RESERVED_NOW: usize = 2 + 3 + 2;
const COMMITTED_PEAK: usize = 2 + 6 + 1;
const COMMITTED_NOW: usize = 2 + 6 + 2;

unsafe extern "C" {
    fn mi_subproc_main() -> *mut c_void;
    fn mi_subproc_stats_get_exclusive(subproc: *mut c_void, stats: *mut i64) -> bool;
    fn mi_register_output(out: Option<unsafe extern "C" fn(*const c_char, *mut c_void)>, arg: *mut c_void);
    fn mi_debug_show_arenas();
    fn mi_arena_area(arena: *mut c_void, size: *mut usize) -> *mut c_void;
    fn mi_collect(force: bool);
}

/// mimalloc's reserved and committed bytes, now and at the peak.
#[derive(Clone, Copy, Default)]
pub(crate) struct Figures {
    pub reserved: u64,
    pub reserved_peak: u64,
    pub committed: u64,
    pub committed_peak: u64,
}

/// mimalloc's figures, or `None` if its statistics are of another layout.
pub(crate) fn figures() -> Option<Figures> {
    let mut stats = vec![0i64; STATS_BYTES / 8];
    stats[0] = STATS_BYTES as i64;
    stats[1] = STATS_VERSION as i64;
    // SAFETY: a buffer of the structure's size with its size and version set,
    // which the call checks before it copies.
    let ok = unsafe { mi_subproc_stats_get_exclusive(mi_subproc_main(), stats.as_mut_ptr()) };
    let at = |i: usize| stats[i].max(0) as u64;
    ok.then(|| Figures { reserved: at(RESERVED_NOW), reserved_peak: at(RESERVED_PEAK), committed: at(COMMITTED_NOW), committed_peak: at(COMMITTED_PEAK) })
}

/// Arena ids read from the print, at most this many (mimalloc's own limit
/// is 160).
const MOST: usize = 256;
static FOUND: [AtomicUsize; MOST] = [const { AtomicUsize::new(0) }; MOST];
static FOUND_N: AtomicUsize = AtomicUsize::new(0);

/// Takes `arena N at 0x...:` (or `(sub)arena`) from a printed line; the
/// rest of the print (its chunk maps) is passed over. It allocates nothing.
unsafe extern "C" fn listen(message: *const c_char, _: *mut c_void) {
    if message.is_null() {
        return;
    }
    // SAFETY: mimalloc passes a terminated string.
    let line = unsafe { std::ffi::CStr::from_ptr(message) }.to_bytes();
    if let Some(id) = arena_id(line) {
        let n = FOUND_N.fetch_add(1, Relaxed);
        if n < MOST {
            FOUND[n].store(id, Relaxed);
        }
    }
}

/// The id in an arena line of `mi_debug_show_arenas`.
fn arena_id(line: &[u8]) -> Option<usize> {
    let line = line.strip_prefix(b"(sub)").unwrap_or(line);
    let rest = line.strip_prefix(b"arena ")?;
    let at = rest.windows(4).position(|w| w == b" at ")?;
    let hex = &rest[at + 4..];
    let hex = hex.strip_prefix(b"0x").or_else(|| hex.strip_prefix(b"0X")).unwrap_or(hex);
    let end = hex.iter().position(|c| !c.is_ascii_hexdigit())?;
    if end == 0 || hex.get(end) != Some(&b':') {
        return None;
    }
    usize::from_str_radix(std::str::from_utf8(&hex[..end]).ok()?, 16).ok()
}

/// mimalloc's arenas: start and size each.
pub(crate) fn arenas() -> Vec<(usize, usize)> {
    static ONE: Mutex<()> = Mutex::new(());
    let _held = ONE.lock().unwrap_or_else(|e| e.into_inner());
    FOUND_N.store(0, Relaxed);
    // SAFETY: our function for mimalloc's output for the one print, then
    // stderr again; the print reads the arenas' bitmaps and changes nothing.
    unsafe {
        mi_register_output(Some(listen), std::ptr::null_mut());
        mi_debug_show_arenas();
        mi_register_output(None, std::ptr::null_mut());
    }
    let n = FOUND_N.load(Relaxed).min(MOST);
    let mut out = Vec::with_capacity(n);
    for id in FOUND.iter().take(n).map(|a| a.load(Relaxed)) {
        let mut size = 0usize;
        // SAFETY: an id mimalloc printed for one of its arenas.
        let start = unsafe { mi_arena_area(id as *mut c_void, &mut size) } as usize;
        if start != 0 && size != 0 {
            out.push((start, size));
        }
    }
    out
}

/// Seconds between `mi_collect(false)` calls on the heap's thread
/// (`DARNER_HEAP_COLLECT_S`, 5 unset; `0`: no thread, as before).
fn collect_every_s() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("DARNER_HEAP_COLLECT_S").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(5))
}

static COLLECTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `mi_collect` calls since the start.
pub(crate) fn collects() -> u64 {
    COLLECTS.load(Relaxed)
}

/// Starts the heap's thread once (`darner-heap`, lowest priority): it sleeps
/// and every [`collect_every_s`] asks mimalloc to give back what it holds
/// free (`mi_collect(false)`: this thread's pages, and the purges others
/// left due). mimalloc v3.3's purge delay is 1000 ms by default
/// (`mi_option_purge_delay`, arenas' multiplier 1), so its options are left
/// as they are. Takes no lock of Darner's.
pub(crate) fn collect_start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let every = collect_every_s();
        if every == 0 {
            return;
        }
        let made = std::thread::Builder::new().name("darner-heap".into()).spawn(move || {
            use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST};
            // SAFETY: this thread's own pseudo-handle.
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST) };
            loop {
                std::thread::sleep(std::time::Duration::from_secs(every));
                // SAFETY: mimalloc's own call, safe from any thread.
                unsafe { mi_collect(false) };
                COLLECTS.fetch_add(1, Relaxed);
            }
        });
        match made {
            Ok(_) => tracing::info!(every_s = every, "mimalloc gives back freed memory from a thread of its own (DARNER_HEAP_COLLECT_S)"),
            Err(e) => tracing::warn!(error = %e, "no thread for mimalloc's collect"),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ram_census_reads_arena_lines() {
        assert_eq!(arena_id(b"arena 0 at 0x000001F2A0000000: 16384 slices (1024 MiB), subproc: 0x1, numa: -1\n"), Some(0x1F2A0000000));
        assert_eq!(arena_id(b"(sub)arena 3 at 0000020000000000: 8 slices (0 MiB)"), Some(0x20000000000));
        assert_eq!(arena_id(b"  total pages: 12\n"), None);
        assert_eq!(arena_id(b"arena chunks (p:page)"), None);
    }

    /// The statistics' layout is the library's: the call accepts it and
    /// mimalloc has committed something by now.
    #[test]
    fn ram_census_allocator_figures() {
        let keep = vec![7u8; 4096];
        let f = figures().expect("mimalloc statistics of the layout this file names");
        assert!(f.committed > 0 && f.reserved >= f.committed, "reserved {} committed {}", f.reserved, f.committed);
        let a = arenas();
        assert!(!a.is_empty(), "no arena printed");
        // A small block of the global allocator (mimalloc in tests too) lies
        // in one of them.
        let at = keep.as_ptr() as usize;
        assert!(a.iter().any(|&(s, n)| at >= s && at < s + n), "a block at {at:#x} outside every arena {a:x?}");
    }
}
