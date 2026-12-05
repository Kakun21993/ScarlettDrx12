//! A sampling of reads of the memory pools the planned memory model would
//! move (`DARNER_POOL_READS=1`, with `DARNER_POOL_CENSUS=1`; off by default,
//! and with it off nothing here runs: the hooks of the census that call in
//! are behind the census switch, and `forget` and `tick` return at a single
//! load of a cached flag or a counter).
//!
//! Pools of write-combined memory could live in card memory the CPU maps: the
//! CPU writes there at 10.7 GB/s, but every CPU read takes about a
//! microsecond whatever the method. A pool may move only if the title's own
//! code almost never reads it (Darner's own reads can be sent elsewhere), and
//! the census cannot see reads. This arms pages: of up to 64 4 KiB pages
//! chosen at random in the target pools (the ones the census marks movable;
//! with `=2` also the card-facing window, the placeholder pool whose
//! reservation protection has the 0x800 bit) it makes the page no-access, and
//! the first touch faults. The handler gives the page its protection back,
//! notes what the touch was (read, write, execute) and whose code made it (the
//! title's image, or ours and others'), and the access goes on. Darner's own
//! threads read these pools (the copies out) and write them (landings): those
//! faults are expected, and counted as ours. A page nothing touched in a
//! second is given back and counted as untouched; the census lines say, per
//! pool, how many reads by the title's code there were per armed page-second.
//!
//! The handler is the first in the chain (registered when sampling starts)
//! and looks only at access violations in a page it armed; for anything else
//! it returns at once, and `watch`'s handler and `safecopy` see what they saw
//! before. It takes no lock, allocates nothing and logs nothing: the armed
//! pages are in a fixed array of slots, each a page address and a state,
//! FREE, ARMING, ARMED, RESTORING and FREE again. The thread that takes a
//! slot from ARMED to RESTORING gives the protection back, notes the touch,
//! and frees the slot with a release store. A thread that faults on a page
//! whose slot is RESTORING spins until that is over and goes on. A thread
//! that arrives just after it, when the slot is FREE already, goes on too:
//! the slot keeps its page address and the time it was freed, and a fault on
//! it within 5 ms of that, on a page that is accessible now, is the other
//! thread's restore (without this, that second thread would pass the fault
//! on to the crash reporter).
//!
//! Pages the pool's other users own are left alone: the first page of every
//! 64 KiB block (`watch`'s guards take the block's protection from it, as
//! `readwatch` knows), blocks the guards hold now (`watch::guarded`), pages
//! that are not committed or are no-access or guarded already. The page is
//! made no-access before its slot is ARMED, so a remap's `forget` that comes
//! between cannot leave a page no-access that nobody holds; `forget` (called
//! from the census hooks ahead of a remap, an unmapping or a release) gives
//! the pages of the range back what they had if they are still no-access,
//! and frees the slots, counted as forgotten. A page whose protection was
//! changed by someone else is not touched again and counted as changed under
//! us.
//!
//! Not seen: reads through another view of the same physical pages, and the
//! kernel's: a system call that reads or writes an armed page (a file read
//! into it, say) gets an error instead of a fault. If the protection change
//! is refused (write-combined pages might refuse it), that is counted, the
//! reason is logged once, and sampling of that pool stops.
//!
//! shortcut: the first touch of an armed page is what is told, not every
//! read, so "reads per armed page-second" counts pages touched, a lower bound
//! of the reads. Whose code is told by the title's main image only: its DLLs
//! count as ours or other.

use std::sync::atomic::{
    AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
};
use std::sync::{Once, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, GetLastError, NTSTATUS};
use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
};
use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualProtect, VirtualQuery};

const PAGE: usize = 4096;
/// The guards' block (`crate::watch::PAGE`).
const BLOCK: usize = 64 << 10;
/// Pages armed at once, in all pools.
const SLOTS: usize = 64;
/// Pools sampled at most.
pub(super) const POOLS: usize = 8;
/// An armed page nothing touched in this long is given back.
const EXPIRY_US: u64 = 1_000_000;
/// How long a slot freed by one thread still answers a thread that faulted
/// just before.
const RECENT_US: u64 = 5_000;
/// How often the pages are looked at and topped up.
const EVERY: Duration = Duration::from_millis(100);

const FREE: u8 = 0;
const ARMING: u8 = 1;
const ARMED: u8 = 2;
const RESTORING: u8 = 3;

/// `DARNER_POOL_READS`: 0 off, 1 the movable pools, 2 those and the
/// card-facing window.
pub(super) fn mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("DARNER_POOL_READS").ok().as_deref().map(str::trim) {
        Some("1") => 1,
        Some("2") => 2,
        // 3: also the CPU-side placeholder windows (no 0x800), guarded pages included.
        Some("3") => 3,
        _ => 0,
    })
}

/// One page that may be armed.
struct Slot {
    /// The page's address (4 KiB aligned), 0 before the first use. Kept after
    /// the slot is freed ([`RECENT_US`]).
    page: AtomicUsize,
    state: AtomicU8,
    /// Index into [`SEEN`].
    pool: AtomicU8,
    /// What the page had before it was made no-access.
    protect: AtomicU32,
    armed_us: AtomicU64,
    freed_us: AtomicU64,
}

impl Slot {
    const fn new() -> Slot {
        Slot {
            page: AtomicUsize::new(0),
            state: AtomicU8::new(FREE),
            pool: AtomicU8::new(0),
            protect: AtomicU32::new(0),
            armed_us: AtomicU64::new(0),
            freed_us: AtomicU64::new(0),
        }
    }
}

/// What was seen of one sampled pool.
struct Seen {
    base: AtomicUsize,
    size: AtomicUsize,
    /// The card-facing window, not a movable pool.
    window: AtomicBool,
    /// Sampling of this pool stopped (the protection change was refused).
    stopped: AtomicBool,
    armed: AtomicU64,
    /// First touches, by whose code (0 the title's image, 1 ours or other)
    /// and what (0 read, 1 write, 2 execute).
    touched: [[AtomicU64; 3]; 2],
    untouched: AtomicU64,
    forgotten: AtomicU64,
    changed: AtomicU64,
    refused: AtomicU64,
    /// Armed page-microseconds, summed when a page is resolved.
    page_us: AtomicU64,
}

impl Seen {
    const fn new() -> Seen {
        Seen {
            base: AtomicUsize::new(0),
            size: AtomicUsize::new(0),
            window: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            armed: AtomicU64::new(0),
            touched: [const { [const { AtomicU64::new(0) }; 3] }; 2],
            untouched: AtomicU64::new(0),
            forgotten: AtomicU64::new(0),
            changed: AtomicU64::new(0),
            refused: AtomicU64::new(0),
            page_us: AtomicU64::new(0),
        }
    }
}

static SLOT: [Slot; SLOTS] = [const { Slot::new() }; SLOTS];
static SEEN: [Seen; POOLS] = [const { Seen::new() }; POOLS];
static SEEN_N: AtomicUsize = AtomicUsize::new(0);
/// Slots that are not FREE.
static IN_USE: AtomicUsize = AtomicUsize::new(0);
/// The title's main image, from and to (0 until known).
static TITLE: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];

/// Microseconds since the first call (made before any page is armed).
fn now_us() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// The protection of the page at `page` if it is committed.
fn protect_of(page: usize) -> Option<u32> {
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size; any address may be asked about.
    let n = unsafe { VirtualQuery(page as *const _, &mut info, size_of_val(&info)) };
    (n != 0 && info.State == MEM_COMMIT).then_some(info.Protect)
}

/// Gives the page `protect` again.
fn give_back(page: usize, protect: u32) -> bool {
    let mut was = 0;
    // SAFETY: a page of ours that was made no-access, given back what it had.
    unsafe { VirtualProtect(page as *const _, PAGE, protect, &mut was) != 0 }
}

/// Frees a slot (after its page was given back or let go).
fn free(s: &Slot) {
    s.freed_us.store(now_us(), Relaxed);
    s.state.store(FREE, Release);
    IN_USE.fetch_sub(1, Relaxed);
}

/// The outcome of arming a page.
#[derive(Debug, PartialEq, Eq)]
enum Arm {
    /// The slot that holds it.
    Armed(usize),
    /// Not a page to arm (held already, not committed, no-access, guarded).
    Skipped,
    /// No slot is free.
    Full,
    /// Windows refused the protection change (the last error).
    Refused(u32),
}

/// Makes `page` no-access and holds it in a slot, for pool `pool` of [`SEEN`].
fn arm_page(pool: usize, page: usize) -> Arm {
    if SLOT.iter().any(|s| s.page.load(Relaxed) == page && s.state.load(Relaxed) != FREE) {
        return Arm::Skipped;
    }
    let Some(protect) = protect_of(page) else { return Arm::Skipped };
    if protect & (PAGE_NOACCESS | PAGE_GUARD) != 0 {
        return Arm::Skipped;
    }
    let Some(i) = (0..SLOTS).find(|&i| SLOT[i].state.compare_exchange(FREE, ARMING, Acquire, Relaxed).is_ok()) else {
        return Arm::Full;
    };
    let s = &SLOT[i];
    IN_USE.fetch_add(1, Relaxed);
    s.pool.store(pool as u8, Relaxed);
    s.protect.store(protect, Relaxed);
    s.armed_us.store(now_us(), Relaxed);
    s.page.store(page, Release);
    let mut was = 0;
    // SAFETY: a committed page of a pool; the handler below gives it its
    // protection back at the first touch, and `forget`, `expire` when
    // nothing touches it.
    if unsafe { VirtualProtect(page as *const _, PAGE, PAGE_NOACCESS, &mut was) } == 0 {
        // SAFETY: reads the thread's last error.
        let error = unsafe { GetLastError() };
        SEEN[pool].refused.fetch_add(1, Relaxed);
        s.page.store(0, Release);
        free(s);
        return Arm::Refused(error);
    }
    // Armed only now: a thread that faults in between waits for it (ARMING).
    s.state.store(ARMED, Release);
    SEEN[pool].armed.fetch_add(1, Relaxed);
    Arm::Armed(i)
}

/// Why a slot is let go.
#[derive(Clone, Copy)]
enum Why {
    Expired,
    Forgotten,
}

/// Lets go of an armed slot: the page gets its protection back if it is
/// still no-access. False if a thread touching the page has it (or it is not
/// armed).
fn retire(s: &Slot, why: Why) -> bool {
    if s.state.compare_exchange(ARMED, RESTORING, AcqRel, Relaxed).is_err() {
        return false;
    }
    let page = s.page.load(Relaxed);
    let seen = &SEEN[s.pool.load(Relaxed) as usize];
    seen.page_us.fetch_add(now_us().saturating_sub(s.armed_us.load(Relaxed)), Relaxed);
    match (protect_of(page), why) {
        (Some(PAGE_NOACCESS), _) => {
            if !give_back(page, s.protect.load(Relaxed)) {
                seen.refused.fetch_add(1, Relaxed);
            }
            match why {
                Why::Expired => seen.untouched.fetch_add(1, Relaxed),
                Why::Forgotten => seen.forgotten.fetch_add(1, Relaxed),
            };
        }
        (_, Why::Forgotten) => {
            seen.forgotten.fetch_add(1, Relaxed);
        }
        (_, Why::Expired) => {
            seen.changed.fetch_add(1, Relaxed);
        }
    }
    free(s);
    true
}

/// Gives back the armed pages that nothing touched for a second as of `now`
/// (microseconds, [`now_us`]).
fn expire(now: u64) {
    for s in &SLOT {
        if s.state.load(Relaxed) == ARMED && now.saturating_sub(s.armed_us.load(Relaxed)) >= EXPIRY_US {
            retire(s, Why::Expired);
        }
    }
}

/// `[at, at + len)` is about to be mapped again, unmapped or released: the
/// armed pages in it are let go (counted as forgotten). Called from the
/// census hooks, which come ahead of the change; a page is given back what it
/// had if it is still no-access, so a thread that touches it in between does
/// not fault on a page nobody holds.
pub(super) fn forget(at: usize, len: usize) {
    if IN_USE.load(Relaxed) == 0 || len == 0 {
        return;
    }
    let end = at.saturating_add(len);
    for s in &SLOT {
        let page = s.page.load(Acquire);
        if page != 0 && page + PAGE > at && page < end {
            retire(s, Why::Forgotten);
        }
    }
}

/// The first-in-chain handler: see the module's note.
unsafe extern "system" fn on_fault(info: *mut EXCEPTION_POINTERS) -> i32 {
    // SAFETY: the system passes the exception being dispatched.
    let r = unsafe { &*(*info).ExceptionRecord };
    if r.ExceptionCode != EXCEPTION_ACCESS_VIOLATION as NTSTATUS || r.NumberParameters < 2 {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let page = r.ExceptionInformation[1] & !(PAGE - 1);
    if page == 0 {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let mut waited = false;
    let mut spins = 0u32;
    loop {
        let Some(s) = SLOT.iter().find(|s| s.page.load(Acquire) == page) else {
            // The slot was taken for another page while this thread waited
            // for it: the page was given back.
            return if waited { EXCEPTION_CONTINUE_EXECUTION } else { EXCEPTION_CONTINUE_SEARCH };
        };
        match s.state.load(Acquire) {
            ARMED => {
                if s.state.compare_exchange(ARMED, RESTORING, AcqRel, Acquire).is_ok() {
                    return restore(s, page, r.ExceptionInformation[0], r.ExceptionAddress as usize);
                }
            }
            FREE => {
                // Given back by another thread: this one faulted just before.
                let fresh = now_us().saturating_sub(s.freed_us.load(Relaxed)) < RECENT_US;
                // Open only as given back: a page someone else protected since
                // (a write guard) is theirs to handle, not to retry here.
                let open = protect_of(page) == Some(s.protect.load(Relaxed));
                return if (waited || fresh) && open { EXCEPTION_CONTINUE_EXECUTION } else { EXCEPTION_CONTINUE_SEARCH };
            }
            // Being armed or given back by another thread: a moment.
            _ => waited = true,
        }
        spins += 1;
        if spins > 5_000_000 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        std::hint::spin_loop();
    }
}

/// The thread that won the slot: gives the page its protection back, notes
/// the touch (`kind` as `ExceptionInformation[0]`, `code` the address of the
/// instruction), frees the slot.
fn restore(s: &Slot, page: usize, kind: usize, code: usize) -> i32 {
    let seen = &SEEN[s.pool.load(Relaxed) as usize];
    seen.page_us.fetch_add(now_us().saturating_sub(s.armed_us.load(Relaxed)), Relaxed);
    let still = protect_of(page) == Some(PAGE_NOACCESS);
    let opened = still && give_back(page, s.protect.load(Relaxed));
    if opened {
        let (lo, hi) = (TITLE[0].load(Relaxed), TITLE[1].load(Relaxed));
        let whose = usize::from(!(lo != 0 && (lo..hi).contains(&code)));
        let what = match kind {
            0 => 0,
            1 => 1,
            _ => 2,
        };
        seen.touched[whose][what].fetch_add(1, Relaxed);
    } else if still {
        seen.refused.fetch_add(1, Relaxed);
    } else {
        seen.changed.fetch_add(1, Relaxed);
    }
    free(s);
    if opened { EXCEPTION_CONTINUE_EXECUTION } else { EXCEPTION_CONTINUE_SEARCH }
}

/// Registers the handler first in the chain, once.
fn install_handler() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = now_us();
        // SAFETY: the handler looks only at the pages armed here.
        unsafe { AddVectoredExceptionHandler(1, Some(on_fault)) };
    });
}

/// The entry of `pool` (a base) in [`SEEN`], made if there is room.
fn seen_for(base: usize, size: usize, window: bool) -> Option<usize> {
    let n = SEEN_N.load(Acquire);
    if let Some(i) = (0..n).find(|&i| SEEN[i].base.load(Relaxed) == base) {
        SEEN[i].size.store(size, Relaxed);
        return Some(i);
    }
    if n >= POOLS {
        return None;
    }
    SEEN[n].base.store(base, Relaxed);
    SEEN[n].size.store(size, Relaxed);
    SEEN[n].window.store(window, Relaxed);
    SEEN_N.store(n + 1, Release);
    Some(n)
}

/// Arms pages at random in `targets` (base, size, window) up to each pool's
/// share of the slots.
fn top_up(targets: &[(usize, usize, bool)], rng: &mut u64) {
    if targets.is_empty() {
        return;
    }
    let per = (SLOTS / targets.len()).max(1);
    for &(base, size, window) in targets {
        let Some(p) = seen_for(base, size, window) else { continue };
        if SEEN[p].stopped.load(Relaxed) {
            continue;
        }
        let pages = size / PAGE;
        let mut have = SLOT.iter().filter(|s| s.state.load(Relaxed) != FREE && s.pool.load(Relaxed) as usize == p).count();
        let mut tries = 0;
        while have < per && tries < per * 16 && pages > 0 {
            tries += 1;
            let page = base + (super::xorshift(rng) as usize % pages) * PAGE;
            if page % BLOCK == 0 || mode() != 3 && crate::watch::guarded(page, page + 1) {
                continue;
            }
            match arm_page(p, page) {
                Arm::Armed(_) => have += 1,
                Arm::Skipped => {}
                Arm::Full => return,
                Arm::Refused(error) => {
                    SEEN[p].stopped.store(true, Relaxed);
                    tracing::warn!(
                        pool = format_args!("{base:#x}"),
                        error,
                        "pool reads: Windows refused to make a page of the pool no-access; sampling of this pool stops"
                    );
                    break;
                }
            }
        }
    }
}

/// Called with the census's tick: starts the sampling thread once.
pub(super) fn tick() {
    if mode() == 0 {
        return;
    }
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new().name("darner-pool-reads".into()).spawn(run);
    });
}

/// The sampling thread: every 100 ms gives back the pages nothing touched,
/// and tops the armed ones up (the targets are looked at again every second).
fn run() {
    install_handler();
    let mut rng = super::seed(0x5eed);
    let mut targets: Vec<(usize, usize, bool)> = Vec::new();
    let mut looked: Option<Instant> = None;
    loop {
        std::thread::sleep(EVERY);
        if let Some((lo, hi)) = crate::remote::title_image() {
            TITLE[0].store(lo as usize, Relaxed);
            TITLE[1].store(hi as usize, Relaxed);
        }
        expire(now_us());
        if looked.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            targets = super::target_pools(mode());
            looked = Some(Instant::now());
        }
        top_up(&targets, &mut rng);
    }
}

/// The census lines: per sampled pool, what the armed pages saw since the
/// sampling began.
pub(super) fn lines() -> Vec<String> {
    if mode() == 0 {
        return Vec::new();
    }
    let n = SEEN_N.load(Acquire);
    if n == 0 {
        return vec!["no pool sampled yet".into()];
    }
    let mut out = Vec::new();
    for (index, s) in SEEN[..n].iter().enumerate() {
        let get = |a: &AtomicU64| a.load(Relaxed);
        let (base, size) = (s.base.load(Relaxed), s.size.load(Relaxed));
        let page_seconds = get(&s.page_us) as f64 / 1e6;
        let game_reads = get(&s.touched[0][0]);
        out.push(format!(
            "pool {base:#x} {:.0} MB ({}): armed {} pages in {page_seconds:.1} page-seconds (in use now {}); first touch by the title's code: {game_reads} reads, {} writes, {} executes; \
             by ours or other code: {} reads, {} writes, {} executes; untouched at expiry {}; forgotten in a remap {}; changed under us {}; protection change refused {}{}; \
             title's reads per armed page-second {:.4}",
            size as f64 / (1 << 20) as f64,
            if s.window.load(Relaxed) { "card-facing window" } else { "movable" },
            get(&s.armed),
            SLOT.iter().filter(|x| x.state.load(Relaxed) != FREE && x.pool.load(Relaxed) as usize == index).count(),
            get(&s.touched[0][1]),
            get(&s.touched[0][2]),
            get(&s.touched[1][0]),
            get(&s.touched[1][1]),
            get(&s.touched[1][2]),
            get(&s.untouched),
            get(&s.forgotten),
            get(&s.changed),
            get(&s.refused),
            if s.stopped.load(Relaxed) { " (sampling stopped)" } else { "" },
            if page_seconds > 0.0 { game_reads as f64 / page_seconds } else { 0.0 },
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{MEM_RESERVE, PAGE_READWRITE, PAGE_WRITECOMBINE, VirtualAlloc};

    /// The tests share the slots and the handler.
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        let guard = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        install_handler();
        guard
    }

    const RW_WC: u32 = PAGE_READWRITE | PAGE_WRITECOMBINE;

    /// A region of 64 KiB, read-write and write-combined, kept for the
    /// process's life (its address is not used again).
    fn region() -> usize {
        // SAFETY: a fresh allocation of our own.
        let at = unsafe { VirtualAlloc(std::ptr::null(), BLOCK, MEM_COMMIT | MEM_RESERVE, RW_WC) } as usize;
        assert_ne!(at, 0, "VirtualAlloc of write-combined memory");
        at
    }

    fn held(page: usize) -> Option<&'static Slot> {
        SLOT.iter().find(|s| s.page.load(Relaxed) == page)
    }

    fn counted(pool: usize) -> [u64; 8] {
        let s = &SEEN[pool];
        [
            s.touched[1][0].load(Relaxed),
            s.touched[1][1].load(Relaxed),
            s.touched[0][0].load(Relaxed),
            s.untouched.load(Relaxed),
            s.forgotten.load(Relaxed),
            s.changed.load(Relaxed),
            s.refused.load(Relaxed),
            s.armed.load(Relaxed),
        ]
    }

    /// Whether write-combined memory takes PAGE_NOACCESS and gives its
    /// protection back (the question the probe left: it is the premise).
    #[test]
    fn a_write_combined_page_goes_no_access_and_comes_back() {
        let _one = serial();
        let page = region() + PAGE;
        assert_eq!(protect_of(page), Some(RW_WC));
        let mut was = 0;
        // SAFETY: a page of the region made above.
        assert_ne!(unsafe { VirtualProtect(page as *const _, PAGE, PAGE_NOACCESS, &mut was) }, 0, "no-access on write-combined memory");
        assert_eq!(was, RW_WC);
        assert_eq!(protect_of(page), Some(PAGE_NOACCESS));
        assert!(give_back(page, was));
        assert_eq!(protect_of(page), Some(RW_WC));
    }

    /// A read of an armed page goes on with the value that was there, is
    /// counted as ours, and leaves the slot free and the page as it was.
    #[test]
    fn a_read_of_an_armed_page_is_counted_and_goes_on() {
        let _one = serial();
        let base = region();
        let page = base + PAGE;
        let pool = seen_for(base, BLOCK, false).unwrap();
        // SAFETY: a page of the region made above.
        unsafe { (page as *mut u32).write_volatile(0xC0FFEE) };
        let before = counted(pool);
        assert!(matches!(arm_page(pool, page), Arm::Armed(_)));
        assert_eq!(protect_of(page), Some(PAGE_NOACCESS));
        // SAFETY: as above; the handler makes it readable and the read is made again.
        let value = unsafe { (page as *const u32).read_volatile() };
        assert_eq!(value, 0xC0FFEE);
        let after = counted(pool);
        // Ours: reads one more, writes none.
        assert_eq!(after[0], before[0] + 1);
        assert_eq!(after[1], before[1]);
        assert_eq!(after[7], before[7] + 1);
        assert_eq!(held(page).map(|s| s.state.load(Relaxed)), Some(FREE));
        assert_eq!(protect_of(page), Some(RW_WC));
    }

    /// The same for a write.
    #[test]
    fn a_write_to_an_armed_page_is_counted_and_goes_on() {
        let _one = serial();
        let base = region();
        let page = base + 2 * PAGE;
        let pool = seen_for(base, BLOCK, false).unwrap();
        let before = counted(pool);
        assert!(matches!(arm_page(pool, page), Arm::Armed(_)));
        // SAFETY: a page of the region made above.
        unsafe { (page as *mut u32).write_volatile(0xBEEF) };
        let after = counted(pool);
        assert_eq!(after[1], before[1] + 1);
        assert_eq!(after[0], before[0]);
        // SAFETY: as above.
        assert_eq!(unsafe { (page as *const u32).read_volatile() }, 0xBEEF);
        assert_eq!(held(page).map(|s| s.state.load(Relaxed)), Some(FREE));
        assert_eq!(protect_of(page), Some(RW_WC));
    }

    /// Two threads that touch one armed page at once both go on, with the
    /// value intact; the touch is counted once.
    #[test]
    fn two_threads_on_one_armed_page_both_go_on() {
        let _one = serial();
        let pool = seen_for(region(), BLOCK, false).unwrap();
        for round in 0..50 {
            let page = region() + PAGE;
            // SAFETY: a page of the region made above.
            unsafe { (page as *mut u32).write_volatile(0x1234_5678 + round) };
            let before = counted(pool);
            assert!(matches!(arm_page(pool, page), Arm::Armed(_)));
            let gate = std::sync::Barrier::new(2);
            let (a, b) = std::thread::scope(|scope| {
                let touch = || {
                    gate.wait();
                    // SAFETY: as above.
                    unsafe { (page as *const u32).read_volatile() }
                };
                let a = scope.spawn(touch);
                let b = scope.spawn(touch);
                (a.join().unwrap(), b.join().unwrap())
            });
            assert_eq!((a, b), (0x1234_5678 + round, 0x1234_5678 + round));
            assert_eq!(counted(pool)[0], before[0] + 1);
            assert_eq!(held(page).map(|s| s.state.load(Relaxed)), Some(FREE));
            assert_eq!(protect_of(page), Some(RW_WC));
        }
    }

    /// A page nothing touched is given back at expiry, and counted as
    /// untouched; a page in a range that is remapped is given back and
    /// counted as forgotten; one whose protection someone else changed is
    /// left alone and counted as changed.
    #[test]
    fn expiry_forgetting_and_changed_pages_are_told_apart() {
        let _one = serial();
        let base = region();
        let pool = seen_for(base, BLOCK, false).unwrap();
        let before = counted(pool);
        let (a, b, c) = (base + PAGE, base + 2 * PAGE, base + 3 * PAGE);
        assert!(matches!(arm_page(pool, a), Arm::Armed(_)));
        // Not yet.
        expire(now_us());
        assert_eq!(held(a).map(|s| s.state.load(Relaxed)), Some(ARMED));
        expire(now_us() + EXPIRY_US + 1);
        assert_eq!(protect_of(a), Some(RW_WC));
        assert_eq!(held(a).map(|s| s.state.load(Relaxed)), Some(FREE));
        assert_eq!(counted(pool)[3], before[3] + 1);
        // Forgotten: only the page in the range.
        for page in [b, c] {
            assert!(matches!(arm_page(pool, page), Arm::Armed(_)));
        }
        forget(b, PAGE);
        assert_eq!(protect_of(b), Some(RW_WC));
        assert_eq!(held(b).map(|s| s.state.load(Relaxed)), Some(FREE));
        assert_eq!(held(c).map(|s| s.state.load(Relaxed)), Some(ARMED));
        assert_eq!(counted(pool)[4], before[4] + 1);
        // Changed under us: given a protection of the title's own (Windows
        // keeps a page's write-combine attribute when the new protection
        // names none).
        assert!(give_back(c, PAGE_READWRITE));
        expire(now_us() + EXPIRY_US + 1);
        assert_eq!(protect_of(c).map(|p| p & 0xff), Some(PAGE_READWRITE));
        assert_eq!(counted(pool)[5], before[5] + 1);
        assert_eq!(counted(pool)[7], before[7] + 3);
    }
}
