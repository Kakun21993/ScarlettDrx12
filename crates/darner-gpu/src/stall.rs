//! A freeze report for release builds (on unless `DARNER_STALL_REPORT=0`: a sleeping thread and one store a frame). When frames had been
//! shown and none has come for [`STALL_SECS`] seconds, it logs once which of the process's
//! threads used the CPU over [`SAMPLE_MS`] milliseconds, by name: a thread spinning names
//! itself, and none busy says every thread waits on another (a deadlock or a wait on the
//! card). Logs of an 8 GB card whose picture froze for good at the world's first frame had no
//! line after it but our timers', and nothing told the two apart (Fluxer reports,
//! 2026-12-02). The diagnostics build's timeline (`DARNER_TIMELINE_STALL`) says more.
//!
//! Also (ported from the port source): what our threads are waiting for. Each thread
//! that waits at one of our locks or conditions notes it in a slot of its
//! own ([`doing`]), and [`say`] tells every slot that is not idle and the
//! state of the locks. The port source's watcher thread ([`start`]), which says them when
//! no frame has begun for a while, is off by default here (Darner's report
//! above is the default): `DARNER_PORTED_STALL_S=<seconds>` turns it on.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// Seconds without a frame shown before the report.
const STALL_SECS: u64 = 15;
/// How long threads' CPU time is sampled over.
const SAMPLE_MS: u64 = 3000;

/// Milliseconds since [`START`] at the last frame shown; 0 before the first.
static LAST: AtomicU64 = AtomicU64::new(0);
/// A report was made for the stall going on now.
static REPORTED: AtomicBool = AtomicBool::new(false);
static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_STALL_REPORT").is_none_or(|v| v != "0"))
}

/// A frame was shown: the clock starts again, and the first one starts the watch.
pub(crate) fn presented() {
    if !on() {
        return;
    }
    let start = *START.get_or_init(|| {
        let _ = std::thread::Builder::new().name("darner stall report".into()).spawn(watch);
        Instant::now()
    });
    LAST.store((start.elapsed().as_millis() as u64).max(1), Relaxed);
    if REPORTED.swap(false, Relaxed) {
        tracing::info!("frames shown again after the stall reported above");
    }
}

/// Whether `now_ms` is a stall after a last frame at `last_ms` (0: none yet).
fn stalled(last_ms: u64, now_ms: u64) -> bool {
    last_ms != 0 && now_ms.saturating_sub(last_ms) >= STALL_SECS * 1000
}

fn watch() {
    let Some(start) = START.get().copied() else { return };
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let last = LAST.load(Relaxed);
        if REPORTED.load(Relaxed) || !stalled(last, start.elapsed().as_millis() as u64) {
            continue;
        }
        let before = threads();
        std::thread::sleep(Duration::from_millis(SAMPLE_MS));
        // Frames came back while sampling: no stall to tell of.
        if LAST.load(Relaxed) != last {
            continue;
        }
        let after = threads();
        REPORTED.store(true, Relaxed);
        report(start.elapsed().as_millis() as u64 - last, &before, &after);
    }
}

/// One thread: its id, its name (the description it was given, or none) and its CPU time
/// (kernel plus user) in 100 ns units.
struct Thread {
    id: u32,
    name: String,
    cpu: u64,
}

/// The CPU time each thread used between `before` and `after`, busiest first: `(id, name, ms)`.
fn busy(before: &[Thread], after: &[Thread]) -> Vec<(u32, String, u64)> {
    let mut out: Vec<(u32, String, u64)> = after
        .iter()
        .filter_map(|t| {
            let was = before.iter().find(|b| b.id == t.id).map_or(0, |b| b.cpu);
            let ms = t.cpu.saturating_sub(was) / 10_000;
            (ms > 0).then(|| (t.id, t.name.clone(), ms))
        })
        .collect();
    out.sort_by_key(|&(_, _, ms)| std::cmp::Reverse(ms));
    out
}

fn report(since_ms: u64, before: &[Thread], after: &[Thread]) {
    let busy = busy(before, after);
    let total: u64 = busy.iter().map(|b| b.2).sum();
    let named: Vec<String> = busy
        .iter()
        .take(8)
        .map(|(id, name, ms)| format!("{} ({id}) {ms} ms", if name.is_empty() { "unnamed" } else { name }))
        .collect();
    tracing::warn!(
        "no frame shown for {:.1} s: over {:.1} s the process's {} threads used {} ms of CPU; the busiest: [{}] \
         (one thread near {} ms spins; none busy: every thread waits; DARNER_STALL_REPORT=0 turns this off)",
        since_ms as f64 / 1000.0,
        SAMPLE_MS as f64 / 1000.0,
        after.len(),
        total,
        named.join(", "),
        SAMPLE_MS
    );
}

#[cfg(windows)]
fn threads() -> Vec<Thread> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, GetThreadDescription, GetThreadTimes, OpenThread, THREAD_QUERY_LIMITED_INFORMATION,
    };
    let mut out = Vec::new();
    // SAFETY: a snapshot of our own, walked with a sized entry; handles opened here are closed,
    // names freed as asked.
    unsafe {
        let own = GetCurrentProcessId();
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut entry = THREADENTRY32 { dwSize: size_of::<THREADENTRY32>() as u32, ..Default::default() };
        let mut more = Thread32First(snapshot, &mut entry) != 0;
        while more {
            if entry.th32OwnerProcessID == own {
                let thread = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, entry.th32ThreadID);
                if !thread.is_null() {
                    let mut name = String::new();
                    let mut text = std::ptr::null_mut();
                    if GetThreadDescription(thread, &mut text) >= 0 && !text.is_null() {
                        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
                        name = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
                        LocalFree(text.cast());
                    }
                    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
                    let (mut made, mut ended, mut kernel, mut user) = (zero, zero, zero, zero);
                    let ft = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
                    if GetThreadTimes(thread, &mut made, &mut ended, &mut kernel, &mut user) != 0 {
                        out.push(Thread { id: entry.th32ThreadID, name, cpu: ft(kernel) + ft(user) });
                    }
                    CloseHandle(thread);
                }
            }
            more = Thread32Next(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    out
}

#[cfg(not(windows))]
fn threads() -> Vec<Thread> {
    Vec::new()
}

// ---- the port source: what our threads wait for (slots, notes, the watcher) ----
//
// What our threads are waiting for when the title stops making frames.
//
// Each thread that waits at one of our locks or conditions notes what it
// waits for in a slot of its own ([`doing`]: a word, an address or number,
// and since when), and puts back what it noted before when the wait ends.
// The noting is a few atomic stores, made only where a thread is about to
// block (a lock found held, a condition waited on), so it costs nothing
// on the paths that do not wait.
//
// A thread of ours ([`start`]) looks at the frame count once a second.
// When no frame has begun for `DARNER_PORTED_STALL_S` seconds (unset or 0:
// off, Darner's default; the port source's own default was 20) it says, once per stall, every slot that is not idle: the
// thread (its id and name), what it waits for, where, and for how long;
// and the state of the locks it can look at without waiting (the guards'
// and the journal's: held or free, and the thread that last took each).
// One run stopped for 4 min 30 s with nothing said; this says who waits for
// whom.

/// What a thread is doing, as noted in its slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub(crate) enum Doing {
    /// Nothing noted (running, or never waited).
    Nothing = 0,
    /// A kept thread with nothing to do (`crate::shadow`'s wide refresh).
    Idle,
    /// Waiting for the guards' lock (`crate::watch`).
    GuardsLock,
    /// Waiting for the write-watch journal's lock.
    JournalLock,
    /// Waiting to read title memory in place while the runtime changes its
    /// mapping (argument: the address).
    ReadingWait,
    /// The runtime waiting to change title memory's mapping until reads in
    /// place end (argument: the address).
    ChangeWait,
    /// Our handler of a write to a guarded block (argument: the address).
    Handler,
    /// Waiting for the card (a fence).
    CardWait,
    /// Waiting for the line of submissions sent ahead to move (a flight
    /// landed, joined, or the relay moved).
    LineWait,
    /// Waiting for the other threads' jobs of a wide refresh.
    WideWait,
    /// Waiting for a pipeline another thread makes.
    PipelineWait,
    /// Making a pipeline on this thread (a draw or dispatch waits for it).
    PipelineMake,
}

impl Doing {
    fn from(n: u32) -> Doing {
        const ALL: [Doing; 12] = [
            Doing::Nothing,
            Doing::Idle,
            Doing::GuardsLock,
            Doing::JournalLock,
            Doing::ReadingWait,
            Doing::ChangeWait,
            Doing::Handler,
            Doing::CardWait,
            Doing::LineWait,
            Doing::WideWait,
            Doing::PipelineWait,
            Doing::PipelineMake,
        ];
        ALL.get(n as usize).copied().unwrap_or(Doing::Nothing)
    }
}

/// Threads with a slot at most; later ones note nothing.
const SLOTS: usize = 256;

/// A cache line of its own: only its thread writes it, and a slot shared
/// a line with two others before (each store of one thread took the line
/// from the others).
#[repr(align(64))]
struct Slot {
    /// The thread's id (0: free).
    thread: AtomicU32,
    what: AtomicU32,
    arg: AtomicU64,
    /// Milliseconds since the process's clock began, as [`COARSE`] had it.
    since: AtomicU64,
    /// Notes made ([`doing`]) and locks taken ([`took`]) by the thread
    /// (diagnostics; only the thread itself counts, with a plain store).
    #[cfg(feature = "diagnostics")]
    counts: [AtomicU64; 2],
}

static SLOT: [Slot; SLOTS] = [const {
    Slot {
        thread: AtomicU32::new(0),
        what: AtomicU32::new(0),
        arg: AtomicU64::new(0),
        since: AtomicU64::new(0),
        #[cfg(feature = "diagnostics")]
        counts: [const { AtomicU64::new(0) }; 2],
    }
}; SLOTS];

/// The process's clock in milliseconds ([`now_ms`]) as the thread that
/// watches for stalls last read it (every 100 ms): what a note stores,
/// with no clock read of its own. One run: 8,346 notes and 26,239 locks
/// taken a frame, each with a read of the clock.
static COARSE: AtomicU64 = AtomicU64::new(0);

/// [`COARSE`], or the clock itself while nothing keeps it (the watching
/// thread not started, or `DARNER_PORTED_STALL_S=0`).
fn coarse() -> u64 {
    match COARSE.load(Relaxed) {
        0 => now_ms(),
        at => at,
    }
}
static TAKEN: AtomicU32 = AtomicU32::new(0);

thread_local! {
    /// This thread's slot (`u32::MAX`: none yet; `SLOTS`: none left).
    static MINE: std::cell::Cell<u32> = const { std::cell::Cell::new(u32::MAX) };
}

fn now_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

fn thread_id() -> u32 {
    // SAFETY: a plain query.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

fn slot() -> Option<&'static Slot> {
    let i = MINE.try_with(|m| {
        if m.get() == u32::MAX {
            let i = TAKEN.fetch_add(1, Relaxed).min(SLOTS as u32);
            if (i as usize) < SLOTS {
                SLOT[i as usize].thread.store(thread_id(), Relaxed);
            }
            m.set(i);
        }
        m.get()
    });
    i.ok().and_then(|i| SLOT.get(i as usize))
}

/// What [`doing`] returns: puts the slot back as it was when dropped.
pub(crate) struct Noted {
    before: Option<(u32, u64, u64)>,
    /// The profiler's zone of it (`darner_tracy`).
    #[allow(dead_code)]
    zone: darner_tracy::Zone,
}

/// The profiler's zone of `what`.
fn zone(what: Doing) -> darner_tracy::Zone {
    use darner_tracy::location as at;
    if !darner_tracy::connected() {
        return darner_tracy::Zone::off();
    }
    darner_tracy::Zone::at(match what {
        Doing::Nothing => return darner_tracy::Zone::off(),
        Doing::Idle => at!("idle"),
        Doing::GuardsLock => at!("wait: the guards' lock"),
        Doing::JournalLock => at!("wait: the write-watch journal's lock"),
        Doing::ReadingWait => at!("wait: reading in place while the mapping changes"),
        Doing::ChangeWait => at!("wait: a mapping change until reads in place end"),
        Doing::Handler => at!("guard fault: a write to a guarded block"),
        Doing::CardWait => at!("wait: the card (a fence)"),
        Doing::LineWait => at!("wait: the line of flights"),
        Doing::WideWait => at!("wait: the other threads' refresh jobs"),
        Doing::PipelineWait => at!("pipeline: wait for another thread's"),
        Doing::PipelineMake => at!("pipeline: make here"),
    })
}

impl Drop for Noted {
    fn drop(&mut self) {
        if let (Some((what, arg, since)), Some(s)) = (self.before, slot()) {
            s.what.store(what, Relaxed);
            s.arg.store(arg, Relaxed);
            s.since.store(since, Relaxed);
        }
    }
}

/// Notes in this thread's slot that it is doing `what` (at `arg`) until
/// what this returns is dropped: plain stores into the thread's own cache
/// line, the time from [`COARSE`].
pub(crate) fn doing(what: Doing, arg: u64) -> Noted {
    let zone = zone(what);
    let Some(s) = slot() else {
        return Noted { before: None, zone };
    };
    #[cfg(feature = "diagnostics")]
    s.counts[0].store(s.counts[0].load(Relaxed) + 1, Relaxed);
    let before = (s.what.load(Relaxed), s.arg.load(Relaxed), s.since.load(Relaxed));
    s.arg.store(arg, Relaxed);
    s.since.store(coarse(), Relaxed);
    s.what.store(what as u32, Relaxed);
    Noted { before: Some(before), zone }
}

/// Diagnostics: notes made ([`doing`]) and locks taken ([`took`]) since
/// the last call, all threads: summed from the slots.
#[cfg(feature = "diagnostics")]
pub(crate) fn notes() -> [u64; 2] {
    static LAST: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    let taken = (TAKEN.load(Relaxed) as usize).min(SLOTS);
    std::array::from_fn(|i| {
        let all: u64 = SLOT[..taken].iter().map(|s| s.counts[i].load(Relaxed)).sum();
        all.saturating_sub(LAST[i].swap(all, Relaxed))
    })
}

/// The thread that last took a lock of [`crate::watch`] (0 the guards', 1
/// the journal's), and when ([`COARSE`]).
pub(crate) static TAKER: [[AtomicU64; 2]; 2] = [const { [const { AtomicU64::new(0) }; 2] }; 2];

/// This thread took lock `which` of [`TAKER`]. Stored only where it
/// changes: a thread that takes the lock again and again within the same
/// tenth of a second reads the line and leaves it shared.
pub(crate) fn took(which: usize) {
    #[cfg(feature = "diagnostics")]
    if let Some(s) = slot() {
        s.counts[1].store(s.counts[1].load(Relaxed) + 1, Relaxed);
    }
    let (thread, at) = (u64::from(thread_id()), coarse());
    if TAKER[which][0].load(Relaxed) != thread {
        TAKER[which][0].store(thread, Relaxed);
    }
    if TAKER[which][1].load(Relaxed) != at {
        TAKER[which][1].store(at, Relaxed);
    }
}

/// The seconds without a new frame after which the stall is said
/// (`DARNER_PORTED_STALL_S`; unset or 0: never, Darner's default).
fn after_s() -> u64 {
    static S: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *S.get_or_init(|| parse_stall_s(std::env::var("DARNER_PORTED_STALL_S").ok().as_deref()))
}

/// `DARNER_PORTED_STALL_S`'s value in seconds: 0 (off) when unset, 20 when
/// set but not a number.
/// Trimmed like the other env numbers: `set DARNER_PORTED_STALL_S=0 && ...` in
/// cmd keeps the space, and a padded `0` must still turn the watcher off.
fn parse_stall_s(value: Option<&str>) -> u64 {
    value.map_or(0, |v| v.trim().parse().unwrap_or(20))
}

/// Starts the thread that watches for stalls, once.
pub(crate) fn start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    if after_s() == 0 && sampling().is_none() {
        return;
    }
    ONCE.call_once(|| {
        COARSE.store(now_ms(), Relaxed);
        if let Some((ms, most)) = sampling() {
            tracing::info!(ms, most, "stall: every thread's stack printed for stalls of this long (DARNER_STALL_SAMPLE_MS)");
        }
        let _ = std::thread::Builder::new().name("darner-stall".into()).spawn(|| {
            let mut frame = crate::frame::current();
            let mut since = std::time::Instant::now();
            // Said at the time, and once more at three times it (what
            // moved between the two tells a slow wait from a stuck one).
            let mut said = 0;
            // This stall's stacks printed ([`sampling`]).
            let mut sampled = false;
            loop {
                std::thread::sleep(std::time::Duration::from_millis(100));
                COARSE.store(now_ms(), Relaxed);
                crate::host::tick();
                let now = crate::frame::current();
                if now != frame {
                    (frame, since, said, sampled) = (now, std::time::Instant::now(), 0, false);
                    continue;
                }
                if let Some((ms, most)) = sampling()
                    && !sampled
                    && since.elapsed().as_millis() as u64 >= ms
                {
                    sampled = true;
                    if take_sample(&SAMPLES, most)
                        && let Some(dump) = STACKS.get()
                    {
                        tracing::warn!(ms, frame, "stall sample: no frame begun yet; every thread's stack follows");
                        dump();
                    }
                }
                // (With only the samples asked for, `after_s` is 0: nothing is said.)
                if after_s() == 0 {
                    continue;
                }
                let s = since.elapsed().as_secs();
                if (said == 0 && s >= after_s()) || (said == 1 && s >= 3 * after_s()) {
                    said += 1;
                    say(&format!("no frame begun for {s} s (frame {frame})"));
                    if said == 2 {
                        stacks("still no frame");
                    }
                }
            }
        });
    });
}

/// `DARNER_STALL_SAMPLE_MS=<ms>[,<most>]` (unset: off): a stall of `ms`
/// without a new frame has every thread's stack printed once ([`STACKS`]),
/// for stalls too short for `DARNER_PORTED_STALL_S`; at most `most` times a
/// run (30 by default). The watcher looks every 100 ms, so shorter values
/// act as 100.
fn sampling() -> Option<(u64, u64)> {
    static S: std::sync::OnceLock<Option<(u64, u64)>> = std::sync::OnceLock::new();
    *S.get_or_init(|| parse_sampling(std::env::var("DARNER_STALL_SAMPLE_MS").ok().as_deref()))
}

/// [`sampling`]'s value: `None` when unset, not a number above 0, or empty.
fn parse_sampling(value: Option<&str>) -> Option<(u64, u64)> {
    let mut parts = value?.split(',');
    let ms = parts.next()?.trim().parse::<u64>().ok().filter(|ms| *ms > 0)?;
    Some((ms, parts.next().and_then(|most| most.trim().parse::<u64>().ok()).unwrap_or(30)))
}

/// Stall samples printed this run ([`sampling`]).
static SAMPLES: AtomicU64 = AtomicU64::new(0);

/// Takes one of `most` samples from `taken`: false once they are all taken.
fn take_sample(taken: &AtomicU64, most: u64) -> bool {
    taken.fetch_update(Relaxed, Relaxed, |n| (n < most).then_some(n + 1)).is_ok()
}

/// What prints every thread's stack (`darner_loader::dump_stacks`,
/// [`stacks_with`]).
static STACKS: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Keeps `dump` for [`stacks`].
pub(crate) fn stacks_with(dump: fn()) {
    let _ = STACKS.set(dump);
}

/// Every thread's stack, once per run: where each thread waits during a
/// stall (at a lock of ours, the title's, or in the system). At the second
/// report of a stall, three times `DARNER_PORTED_STALL_S` without a frame: a
/// title that has stopped for good says nothing else, and no debugger
/// attaches from outside under Proton. `DARNER_STACKS` (diagnostics
/// builds) prints them at set times instead.
fn stacks(why: &str) {
    static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Some(dump) = STACKS.get() else { return };
    if DONE.swap(true, Relaxed) {
        return;
    }
    tracing::warn!("stall: {why}; every thread's stack follows (said once)");
    dump();
}

/// The name a thread was given (`SetThreadDescription`), if any.
fn name_of(thread: u32) -> String {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{GetThreadDescription, OpenThread, THREAD_QUERY_LIMITED_INFORMATION};
    // SAFETY: a handle opened and closed here; the description is the
    // system's string, freed with `LocalFree`.
    unsafe {
        let handle = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, thread);
        if handle.is_null() {
            return String::new();
        }
        let mut text: *mut u16 = std::ptr::null_mut();
        let ok = GetThreadDescription(handle, &mut text) >= 0 && !text.is_null();
        let mut name = String::new();
        if ok {
            let mut n = 0;
            while *text.add(n) != 0 && n < 256 {
                n += 1;
            }
            name = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
            windows_sys::Win32::Foundation::LocalFree(text.cast());
        }
        CloseHandle(handle);
        name
    }
}

/// Says what every thread with a slot is waiting for, and the locks'
/// state, under `why`.
pub(crate) fn say(why: &str) {
    let now = now_ms();
    let taken = (TAKEN.load(Relaxed) as usize).min(SLOTS);
    let mut lines = Vec::new();
    let mut idle = 0;
    for s in &SLOT[..taken] {
        let what = Doing::from(s.what.load(Relaxed));
        match what {
            Doing::Nothing => continue,
            Doing::Idle => {
                idle += 1;
                continue;
            }
            _ => {}
        }
        let thread = s.thread.load(Relaxed);
        let arg = s.arg.load(Relaxed);
        let at = format!("at {arg:#x}");
        lines.push(format!(
            "thread {thread} \"{}\": {what:?} {at} for {} ms",
            name_of(thread),
            now.saturating_sub(s.since.load(Relaxed))
        ));
    }
    // What waiting queues hold: a title thread may wait for a fence whose
    // signal a queue holds behind a wait (`crate::queue::held_report`).
    let queues = crate::queue::held_report();
    let locks = crate::watch::locks_state();
    let taker = |w: usize| {
        let (t, at) = (TAKER[w][0].load(Relaxed), TAKER[w][1].load(Relaxed));
        format!("last taken by thread {t} \"{}\" {} ms ago", name_of(t as u32), now.saturating_sub(at))
    };
    let head = format!(
        "stall: {why}; {}; {} threads of ours noted a wait ({idle} more idle); guards' lock {} ({}), journal's {} ({}); {}",
        crate::host::submitting_now(),
        lines.len(),
        if locks.0 { "held" } else { "free" },
        taker(0),
        if locks.1 { "held" } else { "free" },
        taker(1),
        locks.2
    );
    // Into a file of its own first (`stalls.log` in `DARNER_DATA_DIR`):
    // if what stopped the title is the log itself (a writer that no
    // longer reads the output), the lines below never come out.
    if let Some(dir) = std::env::var_os("DARNER_DATA_DIR") {
        use std::io::Write;
        if let Ok(mut file) =
            std::fs::OpenOptions::new().create(true).append(true).open(std::path::Path::new(&dir).join("stalls.log"))
        {
            let _ = writeln!(file, "{head}");
            for line in lines.iter().chain(&queues) {
                let _ = writeln!(file, "  {line}");
            }
        }
    }
    tracing::warn!("{head}");
    for line in lines.iter().chain(&queues) {
        tracing::warn!("  stall: {line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stall_needs_a_frame_before_it() {
        assert!(!stalled(0, 60_000));
        assert!(!stalled(10_000, 24_999));
        assert!(stalled(10_000, 25_000));
    }

    #[test]
    fn the_busiest_thread_comes_first() {
        let t = |id, cpu| Thread { id, name: format!("t{id}"), cpu };
        let before = [t(1, 0), t(2, 10_000_000), t(3, 5)];
        let after = [t(1, 30_000_000), t(2, 10_000_000), t(3, 5), t(4, 20_000)];
        let b = busy(&before, &after);
        assert_eq!(b.iter().map(|x| (x.0, x.2)).collect::<Vec<_>>(), [(1, 3000), (4, 2)]);
    }

    #[test]
    fn stall_samples_are_off_unless_a_time_is_given_and_capped() {
        assert_eq!(parse_sampling(None), None);
        assert_eq!(parse_sampling(Some("")), None);
        assert_eq!(parse_sampling(Some("0")), None);
        assert_eq!(parse_sampling(Some("soon")), None);
        assert_eq!(parse_sampling(Some(" 250 ")), Some((250, 30)));
        assert_eq!(parse_sampling(Some("500, 5")), Some((500, 5)));
        let taken = AtomicU64::new(0);
        assert!(take_sample(&taken, 2));
        assert!(take_sample(&taken, 2));
        assert!(!take_sample(&taken, 2));
        assert_eq!(taken.load(Relaxed), 2);
    }

    #[test]
    fn parse_stall_s_reads_a_padded_number_and_is_off_when_unset() {
        assert_eq!(parse_stall_s(None), 0);
        assert_eq!(parse_stall_s(Some("30")), 30);
        assert_eq!(parse_stall_s(Some(" 30 ")), 30);
        assert_eq!(parse_stall_s(Some("0 ")), 0); // padded 0 still disables: start() checks == 0
        assert_eq!(parse_stall_s(Some("soon")), 20);
        assert_eq!(parse_stall_s(Some("-1")), 20);
    }
}
