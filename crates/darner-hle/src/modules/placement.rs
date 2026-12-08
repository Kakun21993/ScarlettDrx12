//! Which of the host's processors the title's threads run on
//! (`DARNER_CORES`); ported from the port source's `*-hle/src/modules/placement.rs`.
//!
//! The console is uniform: eight cores of one kind with two hardware threads
//! each, seven of them the title's, which are the fourteen processors its
//! masks count. The title places its threads by those numbers with
//! `SetThreadGroupAffinity`. On the console that only keeps groups of threads
//! apart; it says nothing about which of a host's cores are the better ones
//! (a faster class, or a larger shared cache), and on a host that numbers a
//! core's two hardware threads next to each other it puts busy threads on the
//! two halves of one core.
//!
//! `DARNER_CORES` says what is done; unset, nothing of this module runs and
//! `DARNER_TITLE_AFFINITY` applies as before (`kernel::SetThreadGroupAffinity`):
//! - `fast`: the threads that run title code are bound to the host's better
//!   cores ([`better`]: the fast class of a hybrid processor; the half under
//!   the larger cache of a processor with 3D V-Cache on one half), with our
//!   threads that do a frame's work beside them (those that ask
//!   `darner_gpu`'s cores module for the fast cores), and the title's masks
//!   are not passed on: the host's scheduler spreads those threads over those
//!   cores. Every other thread runs on all the processors the process was
//!   started with: pipeline makers, storage, audio, our writers and watchers,
//!   the host runtime's and the card driver's threads. The process itself is
//!   not bound. A new thread starts with its process's mask, so each is bound
//!   by itself:
//!   - the title's main thread before any title code runs ([`title_thread`]);
//!   - each thread a title image creates: its `CreateThread` is this module's,
//!     which creates it suspended and binds it ([`CreateThread`]);
//!   - our threads that run title code (the task queues' workers, delayed
//!     deliveries, asynchronous work, suspend routines) as each starts
//!     ([`title_thread`]);
//!   - our frame threads as each starts (`darner_gpu::on_frame_thread`).
//!
//!   A mask a title image gives a thread with `SetThreadAffinityMask` (the
//!   video library's, one console processor) is not passed on either. A host
//!   whose cores are all alike to the process binds nothing (the title's
//!   masks are still not passed on).
//! - `title`: nothing is bound, and a mask of console processors is
//!   translated: each console processor is one host core of the fastest kind,
//!   in the host's order, and the thread may run on every hardware thread of
//!   the cores its mask names. A host with fewer than fourteen such cores gets
//!   no placement (the masks are not passed on).
//! - `free`: nothing is bound and the title's group masks are not passed on.
//!
//! From the port source, off by default:
//! - `DARNER_PORTED_CORES_DEFAULT=1`: the port source's default, `fast` where
//!   `DARNER_CORES` is unset or not understood.
//!
//! The port source's choice among third-level caches of one size
//! ([`largest_cache_mask`], once `DARNER_PORTED_CORES_ONE_L3=1`) is always
//! taken now: on a processor with several caches of the same size (a
//! symmetric multi-CCD one) the lowest-numbered one that holds all fourteen
//! console processors; the switch no longer changes anything.
//!
//! `DARNER_TITLE_THREADS_LOG=1` (off by default) logs the title's threads as
//! they are made and placed, one line each with the thread's id, so that a
//! run's lines join a table of per-thread counters by id: each thread a title
//! image creates (its number in creation order, start routine, stack size,
//! flags, creator and the first words its parameter points at), each mask it
//! asks for (`SetThreadGroupAffinity`, `SetThreadAffinityMask`), each priority
//! (`SetThreadPriority`), name and ideal processor, and the main thread. Which
//! of the title's threads asks for which of its masks was not known: one old
//! log shows none, 0-13, 8-12 (the five recording threads), 0-7, 13 and 8-13.
//! With it on and `DARNER_CORES` unset this module is listed for the logging
//! alone: `CreateThread` and `SetThreadAffinityMask` then do exactly what the
//! host's do.
//!
//! `DARNER_DENORMALS=flush` (off by default; from the port source) sets
//! flush-to-zero and denormals-are-zero on the title's threads as the console
//! runs them ([`console_float_mode`]): the main thread and our threads that
//! run title code ([`title_thread`]), and each thread a title image creates
//! (its start routine behind ours, [`CreateThread`]). With it on and the other
//! switches unset this module is listed for that alone.
#![allow(non_snake_case)]
// Title code calls this through its import table, passing pointers the real
// API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY;
use windows_sys::Win32::System::Threading::LPTHREAD_START_ROUTINE;

use crate::{HleModule, hle_export};

/// Processors the console gives a title, numbered from 0.
const CONSOLE_PROCESSORS: usize = 14;

/// What `DARNER_CORES` asks for (the module's text).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Fast,
    Title,
    Free,
}

/// `DARNER_CORES` as text: `None` where it is unset (or not understood),
/// and Darner's own placement applies.
fn parse(value: Option<&str>) -> Option<Mode> {
    match value.map(str::trim)? {
        "fast" => Some(Mode::Fast),
        "title" => Some(Mode::Title),
        "free" => Some(Mode::Free),
        "" => None,
        other => {
            tracing::warn!("thread placement: DARNER_CORES={other} is none of fast, title and free; not used");
            None
        }
    }
}

/// [`parse`], or the port source's default where it gives none and `ported_default`
/// (`DARNER_PORTED_CORES_DEFAULT=1`): `fast`.
fn parse_with_default(value: Option<&str>, ported_default: bool) -> Option<Mode> {
    parse(value).or(ported_default.then_some(Mode::Fast))
}

/// Whether a ported switch of this module is `1`.
fn ported_switch(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| v == "1")
}

/// The mode, read once.
pub(crate) fn mode() -> Option<Mode> {
    static MODE: OnceLock<Option<Mode>> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = parse_with_default(
            std::env::var("DARNER_CORES").ok().as_deref(),
            ported_switch("DARNER_PORTED_CORES_DEFAULT"),
        );
        if let Some(mode) = mode {
            tracing::info!(?mode, "thread placement: DARNER_CORES (DARNER_TITLE_AFFINITY is not used)");
        }
        mode
    })
}

/// Why the host has no core for each console processor.
#[derive(Clone, Copy, Debug)]
enum NoCores {
    /// The host would not describe its cores.
    NotTold,
    /// Its processors are in more than one group.
    Groups,
    /// It has this many cores of its fastest kind (said through `Debug`).
    Few(#[allow(dead_code)] usize),
}

/// `RelationProcessorCore`.
const CORE: u32 = 0;
/// `RelationCache`.
const CACHE: u32 = 2;

/// The host's description of itself by `relation`
/// (`GetLogicalProcessorInformationEx`): of each entry, its bytes.
fn described(relation: u32) -> Option<Vec<Vec<u8>>> {
    use windows_sys::Win32::System::SystemInformation::GetLogicalProcessorInformationEx;
    let mut len = 0u32;
    // SAFETY: a size query.
    unsafe { GetLogicalProcessorInformationEx(relation as _, std::ptr::null_mut(), &mut len) };
    // (In 8-byte words: the entries hold 8-byte masks.)
    let mut words = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: the buffer holds `len` bytes.
    if len == 0 || unsafe { GetLogicalProcessorInformationEx(relation as _, words.as_mut_ptr().cast(), &mut len) } == 0 {
        return None;
    }
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).take(len as usize).collect();
    entries(&bytes, relation)
}

/// The entries of `relation` in a buffer of `SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX`.
fn entries(bytes: &[u8], relation: u32) -> Option<Vec<Vec<u8>>> {
    let mut found = Vec::new();
    let mut at = 0;
    while at + 8 <= bytes.len() {
        let size = word(bytes, at + 4, 4) as usize;
        if size < 8 || at + size > bytes.len() {
            return None;
        }
        if word(bytes, at, 4) as u32 == relation {
            found.push(bytes[at..at + size].to_vec());
        }
        at += size;
    }
    Some(found)
}

/// The `n` bytes of `bytes` at `at` as a number.
fn word(bytes: &[u8], at: usize, n: usize) -> u64 {
    bytes[at..at + n].iter().rev().fold(0u64, |v, &b| v << 8 | u64::from(b))
}

/// Of each core entry, its efficiency class and its processors.
fn classed(entries: &[Vec<u8>]) -> Result<Vec<(u8, u64)>, NoCores> {
    /// A core's entry with one group: relationship and size, flags,
    /// efficiency class, 20 reserved bytes, the group count at 30, the
    /// group's mask at 32 and its number at 40.
    const ENTRY: usize = 48;
    let mut found = Vec::new();
    for entry in entries {
        if entry.len() < ENTRY {
            return Err(NoCores::NotTold);
        }
        if word(entry, 30, 2) != 1 || word(entry, 40, 2) != 0 {
            return Err(NoCores::Groups);
        }
        found.push((entry[9], word(entry, 32, 8)));
    }
    Ok(found)
}

/// Of each third-level cache entry of group 0: its size and its processors.
fn third_level(entries: &[Vec<u8>]) -> Vec<(u64, u64)> {
    /// A cache's entry: its level at 8, its size at 12, its processors'
    /// mask at 40 and their group at 48.
    const ENTRY: usize = 56;
    entries
        .iter()
        .filter(|entry| entry.len() >= ENTRY && entry[8] == 3 && word(entry, 48, 2) == 0)
        .map(|entry| (word(entry, 12, 4), word(entry, 40, 8)))
        .collect()
}

/// The processors of `fast` under the largest of `caches` (size,
/// processors). Where several third-level caches of that size share the
/// largest (two alike CCDs), the lowest-numbered one that holds all the
/// console's processors, so the fast placement is not lost to their union;
/// the union where none does. From the port source.
fn largest_cache_mask(caches: &[(u64, u64)], fast: u64) -> u64 {
    let largest = caches.iter().filter(|(_, mask)| *mask & fast != 0).map(|(size, _)| *size).max();
    let Some(largest) = largest else {
        return 0;
    };
    let mut masks: Vec<u64> = caches
        .iter()
        .filter(|(size, mask)| *size == largest && *mask & fast != 0)
        .map(|(_, mask)| *mask & fast)
        .collect();
    masks.sort_unstable();
    masks.dedup();
    masks.sort_unstable_by_key(|mask| mask.trailing_zeros());
    if masks.len() > 1
        && let Some(mask) = masks.iter().copied().find(|mask| mask.count_ones() >= CONSOLE_PROCESSORS as u32)
    {
        return mask;
    }
    masks.into_iter().fold(0, |all, mask| all | mask)
}

/// The better cores of `cores` (class, processors), as a mask of their
/// processors: of the cores of the fastest class, those under the largest of
/// `caches` (size, processors) where the sizes of those over them differ, or
/// one such cache large enough where alike caches span several CCDs
/// ([`largest_cache_mask`]), else all of that class.
fn better_of(cores: &[(u8, u64)], caches: &[(u64, u64)]) -> Option<u64> {
    let fastest = cores.iter().map(|core| core.0).max()?;
    let fast = cores.iter().filter(|core| core.0 == fastest).fold(0, |all, core| all | core.1);
    let under = largest_cache_mask(caches, fast);
    Some(if under & fast != 0 { under & fast } else { fast })
}

/// The host's better cores ([`better_of`]); `None` where the host does not
/// describe its cores or has several processor groups.
fn better() -> Option<u64> {
    let cores = classed(&described(CORE)?).ok()?;
    better_of(&cores, &third_level(&described(CACHE).unwrap_or_default()))
}

/// The processors to bind to: the better ones within the process's, where
/// they are fewer than those.
fn wanted(better: u64, allowed: u64) -> Option<u64> {
    let wanted = better & allowed;
    (wanted != 0 && wanted != allowed).then_some(wanted)
}

/// The processors the title's threads and our frame threads are bound to in
/// [`Mode::Fast`]; `None` in the other modes, or where nothing is bound.
fn bound_to() -> Option<usize> {
    static BOUND: OnceLock<Option<usize>> = OnceLock::new();
    *BOUND.get_or_init(|| if mode() == Some(Mode::Fast) { chosen() } else { None })
}

fn chosen() -> Option<usize> {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessAffinityMask};
    let (mut allowed, mut system) = (0usize, 0usize);
    // SAFETY: our own process's masks, into locals.
    if unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut allowed, &mut system) } == 0 {
        tracing::warn!("thread placement: the host would not say the process's processors; nothing is bound");
        return None;
    }
    let Some(better) = better() else {
        tracing::info!("thread placement: the host does not describe its cores in one group; nothing is bound");
        return None;
    };
    let Some(wanted) = wanted(better, allowed as u64) else {
        tracing::info!(
            processors = listed(allowed as u64),
            "thread placement: the host's cores are all alike to the process; nothing is bound (the title's masks \
             are still not passed on)"
        );
        return None;
    };
    tracing::info!(
        bound = listed(wanted),
        free = listed(allowed as u64),
        "thread placement: the title's threads and our frame threads are bound to the host's better cores as each \
         starts; every other thread (pipeline makers, storage, audio, the host runtime's and driver's threads) runs \
         on all of the process's processors (DARNER_CORES=fast)"
    );
    Some(wanted as usize)
}

/// Reads the mode and, in [`Mode::Fast`], which processors threads are bound
/// to, and has our frame threads bound as they start. Called once, before
/// any title code runs (when the modules are listed).
/// Public (and once only) for the port source's start, which calls it before the
/// modules are listed.
pub fn start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    let mut first = false;
    ONCE.call_once(|| first = true);
    if first && bound_to().is_some() {
        darner_gpu::on_frame_thread(frame_thread);
    }
}

/// Whose a bound thread is.
#[derive(Clone, Copy)]
enum Side {
    Title,
    Ours,
}

/// Threads bound so far: the title's, our frame threads; and binds the host
/// refused.
static BOUND_THREADS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Binds `thread` to [`bound_to`]'s processors, if any.
fn bind(thread: *mut c_void, side: Side) {
    use windows_sys::Win32::System::Threading::SetThreadAffinityMask;
    let Some(mask) = bound_to() else { return };
    // SAFETY: a thread handle of ours or the title's, and a mask inside the process's.
    if unsafe { SetThreadAffinityMask(thread, mask) } == 0 {
        if BOUND_THREADS[2].fetch_add(1, Relaxed) == 0 {
            tracing::warn!(
                error = %std::io::Error::last_os_error(),
                "thread placement: the host refused to bind a thread; it runs on all of the process's processors"
            );
        }
        return;
    }
    let n = BOUND_THREADS[side as usize].fetch_add(1, Relaxed) + 1;
    if n.is_power_of_two() && n >= 8 {
        tracing::debug!(
            title = BOUND_THREADS[0].load(Relaxed),
            ours = BOUND_THREADS[1].load(Relaxed),
            refused = BOUND_THREADS[2].load(Relaxed),
            "thread placement: threads bound to the better cores so far"
        );
    }
}

fn current_thread() -> *mut c_void {
    // SAFETY: no arguments.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThread() }
}

/// Binds the calling thread, one of ours that runs title code, where the
/// title's threads run (the module's text), and gives it the console's
/// floating point mode ([`console_float_mode`]). Called before the thread
/// runs title code.
pub fn title_thread() {
    console_float_mode();
    bind(current_thread(), Side::Title);
}

/// MXCSR's flush-to-zero (results) and denormals-are-zero (inputs) bits.
const FTZ_DAZ: u32 = 0x8000 | 0x0040;

/// `DARNER_DENORMALS=flush` (off by default; from the port source): title
/// threads get [`FTZ_DAZ`]. Read once.
fn flush_denormals() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("DARNER_DENORMALS").is_ok_and(|v| v.trim() == "flush");
        if on {
            tracing::info!("title threads: denormal floats flushed to zero as on the console (DARNER_DENORMALS=flush)");
        }
        on
    })
}

/// Under [`flush_denormals`], flush-to-zero and denormals-are-zero on the
/// calling thread, as the console runs title code. A Windows thread starts
/// with both off, and audio tails decaying into denormal floats then cost
/// the mixer many times the CPU.
fn console_float_mode() {
    if flush_denormals() {
        set_ftz_daz();
    }
}

/// [`FTZ_DAZ`] on for the calling thread.
fn set_ftz_daz() {
    #[cfg(target_arch = "x86_64")]
    {
        let mut csr = 0u32;
        // SAFETY: reads and writes this thread's SSE control word; only the
        // two denormal bits change.
        unsafe {
            std::arch::asm!("stmxcsr [{}]", in(reg) &raw mut csr, options(nostack));
            csr |= FTZ_DAZ;
            std::arch::asm!("ldmxcsr [{}]", in(reg) &raw const csr, options(nostack));
        }
    }
}

/// A title thread's start routine and its parameter, for [`title_start`].
struct Start {
    start: unsafe extern "system" fn(*mut c_void) -> u32,
    parameter: *mut c_void,
}

/// Where a title image's new thread starts under [`flush_denormals`]: the
/// console's floating point mode first, then the title's own start routine.
unsafe extern "system" fn title_start(start: *mut c_void) -> u32 {
    // SAFETY: made by `CreateThread` with `Box::into_raw`, for this thread alone.
    let Start { start, parameter } = *unsafe { Box::from_raw(start.cast::<Start>()) };
    console_float_mode();
    // SAFETY: the title's start routine and parameter, as it gave them.
    unsafe { start(parameter) }
}

/// [`title_thread`] for the title's main thread (`spawn_main`'s, before any
/// title code runs), with its `DARNER_TITLE_THREADS_LOG` line.
pub fn title_main_thread() {
    if threads_log() {
        tracing::info!(
            tid = caller_id(),
            bound = bound_to().map(|m| listed(m as u64)).unwrap_or_default(),
            "title threads: the main thread"
        );
    }
    title_thread();
}

/// [`title_thread`] for one of our threads that does a frame's work
/// (`darner_gpu::on_frame_thread`); once a thread.
fn frame_thread() {
    thread_local!(static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    if !DONE.replace(true) {
        bind(current_thread(), Side::Ours);
    }
}

/// `CREATE_SUSPENDED`.
const CREATE_SUSPENDED: u32 = 4;

/// A title image's new thread, bound where the title's threads run (the
/// module's text) before it runs: created suspended, bound, then let go
/// unless the title asked for it suspended.
pub extern "system" fn CreateThread(
    attributes: *const c_void,
    stack: usize,
    start: LPTHREAD_START_ROUTINE,
    parameter: *const c_void,
    flags: u32,
    id: *mut u32,
) -> *mut c_void {
    use windows_sys::Win32::System::Threading::{CreateThread as host_create, ResumeThread};
    let log = threads_log();
    // `DARNER_DENORMALS=flush`: the title's start routine behind ours, which
    // sets the console's floating point mode first ([`title_start`]).
    let wrapped: Option<*mut Start> = match start {
        Some(routine) if flush_denormals() => {
            Some(Box::into_raw(Box::new(Start { start: routine, parameter: parameter.cast_mut() })))
        }
        _ => None,
    };
    let (run, argument): (LPTHREAD_START_ROUTINE, *const c_void) = match wrapped {
        Some(wrapped) => (Some(title_start as unsafe extern "system" fn(*mut c_void) -> u32), wrapped as *const c_void),
        None => (start, parameter),
    };
    let free_if_not_made = |thread: *mut c_void| {
        if thread.is_null()
            && let Some(wrapped) = wrapped
        {
            // SAFETY: no thread was made to take it.
            drop(unsafe { Box::from_raw(wrapped) });
        }
        thread
    };
    if bound_to().is_none() && !log {
        // SAFETY: the title's arguments, as given (its start routine behind ours under `DARNER_DENORMALS`).
        return free_if_not_made(unsafe { host_create(attributes.cast(), stack, run, argument, flags, id) });
    }
    // (Read before the thread runs and may free it.)
    let words = if log { parameter_words(parameter as usize) } else { String::new() };
    // The id is wanted for the log where the title does not ask for it.
    let mut own_id = 0u32;
    let id_out = if log && id.is_null() { &raw mut own_id } else { id };
    if bound_to().is_none() {
        // SAFETY: the title's arguments, as given (the id into ours where it gave none).
        let thread = free_if_not_made(unsafe { host_create(attributes.cast(), stack, run, argument, flags, id_out) });
        if !thread.is_null() {
            // SAFETY: written by the call that made the thread.
            created(start, stack, flags, unsafe { *id_out }, &words);
        }
        return thread;
    }
    // SAFETY: as above, suspended.
    let thread =
        free_if_not_made(unsafe { host_create(attributes.cast(), stack, run, argument, flags | CREATE_SUSPENDED, id_out) });
    if thread.is_null() {
        return thread;
    }
    if log {
        // SAFETY: written by the call that made the thread.
        created(start, stack, flags, unsafe { *id_out }, &words);
    }
    bind(thread, Side::Title);
    if flags & CREATE_SUSPENDED == 0 {
        // SAFETY: the thread just made, suspended by us once.
        unsafe { ResumeThread(thread) };
    }
    thread
}

/// A title image's mask for a thread: in [`Mode::Fast`] with cores bound,
/// not passed on (the answer is the mask the thread is taken to have, the
/// better cores); otherwise the host's call as it is.
pub extern "system" fn SetThreadAffinityMask(thread: *mut c_void, mask: usize) -> usize {
    static SAID: std::sync::Once = std::sync::Once::new();
    if threads_log() {
        tracing::info!(
            tid = thread_id(thread),
            mask = listed(mask as u64),
            by = caller_id(),
            "title threads: SetThreadAffinityMask"
        );
    }
    match bound_to() {
        Some(bound) => {
            SAID.call_once(|| {
                tracing::info!(
                    asked = listed(mask as u64),
                    "thread placement: a title image places a thread with SetThreadAffinityMask; not passed on \
                     (logged once)"
                )
            });
            bound
        }
        // SAFETY: the title's arguments, as given.
        None => unsafe { windows_sys::Win32::System::Threading::SetThreadAffinityMask(thread, mask) },
    }
}

/// The processors of `mask` as text: "8-12", "0-7, 13".
fn listed(mask: u64) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut n = 0;
    while n < 64 {
        if mask >> n & 1 == 0 {
            n += 1;
            continue;
        }
        let first = n;
        while n < 64 && mask >> n & 1 == 1 {
            n += 1;
        }
        out.push(if n - 1 == first { format!("{first}") } else { format!("{first}-{}", n - 1) });
    }
    out.join(", ")
}

/// Of `cores` (class, processors), the first [`CONSOLE_PROCESSORS`] of the
/// fastest kind in the host's order, one for each console processor.
fn console_cores(cores: &[(u8, u64)]) -> Result<[u64; CONSOLE_PROCESSORS], NoCores> {
    let fastest = cores.iter().map(|core| core.0).max().ok_or(NoCores::NotTold)?;
    let mut masks: Vec<u64> = cores.iter().filter(|core| core.0 == fastest && core.1 != 0).map(|core| core.1).collect();
    masks.sort_unstable_by_key(|mask| mask.trailing_zeros());
    if masks.len() < CONSOLE_PROCESSORS {
        return Err(NoCores::Few(masks.len()));
    }
    Ok(std::array::from_fn(|k| masks[k]))
}

/// This host's [`console_cores`], said once.
fn cores() -> &'static Result<[u64; CONSOLE_PROCESSORS], NoCores> {
    static CORES: OnceLock<Result<[u64; CONSOLE_PROCESSORS], NoCores>> = OnceLock::new();
    CORES.get_or_init(|| {
        let cores = described(CORE).ok_or(NoCores::NotTold).and_then(|e| classed(&e)).and_then(|c| console_cores(&c));
        match &cores {
            Ok(cores) => tracing::info!(
                "thread placement: a console processor is a host core; console processors 0 to {} are the host's \
                 processors {} (DARNER_CORES=title)",
                CONSOLE_PROCESSORS - 1,
                cores.iter().map(|&core| listed(core)).collect::<Vec<_>>().join(", ")
            ),
            Err(why) => tracing::info!(
                ?why,
                "thread placement: the host has no core for each of the console's {CONSOLE_PROCESSORS} processors; \
                 the title's placement of its threads is not passed on (DARNER_CORES=title)"
            ),
        }
        cores
    })
}

/// What is done with a mask the title places a thread with.
#[derive(Debug, PartialEq, Eq)]
enum Placed {
    /// A mask of console processors: these host processors.
    Host(u64),
    /// Not passed on.
    Dropped,
    /// Not console processors (none, or one past the console's: the title's
    /// mask of "all", made from the host's own count): to the host as it is.
    AsItIs,
}

/// [`Mode::Title`]'s translation of `mask` by `cores`.
fn translated(mask: u64, cores: &Result<[u64; CONSOLE_PROCESSORS], NoCores>) -> Placed {
    if mask == 0 || mask >> CONSOLE_PROCESSORS != 0 {
        return Placed::AsItIs;
    }
    match cores {
        Ok(cores) => Placed::Host((0..CONSOLE_PROCESSORS).filter(|k| mask >> k & 1 == 1).fold(0, |host, k| host | cores[k])),
        Err(_) => Placed::Dropped,
    }
}

/// Says each mask the title places threads with once, with what became of it.
fn said(mask: u64, host: Option<u64>, done: bool) {
    static SAID: Mutex<Vec<u64>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.len() >= 64 || said.contains(&mask) {
        return;
    }
    said.push(mask);
    match host {
        Some(host) => tracing::info!(
            console = listed(mask),
            host = listed(host),
            accepted = done,
            "thread placement: the title places a thread on console processors; it runs on the host's (logged once per mask)"
        ),
        None => tracing::info!(
            console = listed(mask),
            "thread placement: the title places a thread on console processors; not passed on (logged once per mask)"
        ),
    }
}

/// The title's `SetThreadGroupAffinity` under `DARNER_CORES`: `None` where
/// the switch is unset (Darner's own placement applies); else the call's
/// result, the mask not passed on or translated by the mode.
pub(crate) fn set_thread_group_affinity(
    thread: *mut c_void,
    affinity: *const GROUP_AFFINITY,
    previous: *mut GROUP_AFFINITY,
) -> Option<i32> {
    use windows_sys::Win32::System::Threading::{GetThreadGroupAffinity, SetThreadGroupAffinity as host_set};
    let mode = mode()?;
    if affinity.is_null() {
        // SAFETY: the title's arguments, as given.
        return Some(unsafe { host_set(thread, affinity, previous) });
    }
    // SAFETY: the title passes a `GROUP_AFFINITY`.
    let asked = unsafe { affinity.read_unaligned() };
    let placed = if mode == Mode::Title { translated(asked.Mask as u64, cores()) } else { Placed::Dropped };
    Some(match placed {
        // SAFETY: the title's arguments, as given.
        Placed::AsItIs => unsafe { host_set(thread, affinity, previous) },
        Placed::Host(mask) => {
            // (The group as the title has it: the cores are all of group 0.)
            let host = GROUP_AFFINITY { Mask: mask as usize, ..asked };
            // SAFETY: the title's thread handle and out pointer, our affinity.
            let done = unsafe { host_set(thread, &host, previous) };
            said(asked.Mask as u64, Some(mask), done != 0);
            done
        }
        Placed::Dropped => {
            said(asked.Mask as u64, None, true);
            if previous.is_null() {
                1
            } else {
                // What the thread has, as the call would have told it.
                // SAFETY: the title's thread handle and out pointer.
                unsafe { GetThreadGroupAffinity(thread, previous) }
            }
        }
    })
}

/// `DARNER_TITLE_THREADS_LOG=1` (off by default): the title's threads logged
/// as they are made and placed (the module's text). Read once.
pub(crate) fn threads_log() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_TITLE_THREADS_LOG").is_some_and(|v| v == "1"))
}

/// The id of the thread `thread` is a handle of (also the current thread's
/// pseudo handle); 0 where the host does not say.
pub(crate) fn thread_id(thread: *mut c_void) -> u32 {
    // SAFETY: a thread handle of ours or the title's; a bad one gives 0.
    unsafe { windows_sys::Win32::System::Threading::GetThreadId(thread) }
}

/// The calling thread's id.
pub(crate) fn caller_id() -> u32 {
    // SAFETY: no arguments.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

/// Threads the title's images have created, for their number in creation order.
static CREATED: AtomicU64 = AtomicU64::new(0);

/// Logs a thread a title image created.
fn created(start: LPTHREAD_START_ROUTINE, stack: usize, flags: u32, tid: u32, words: &str) {
    let n = CREATED.fetch_add(1, Relaxed);
    let start = start.map_or_else(|| "none".to_owned(), |f| darner_loader::locate(f as usize));
    tracing::info!(
        n,
        tid,
        start = %start,
        stack = format_args!("{stack:#x}"),
        flags = format_args!("{flags:#x}"),
        by = caller_id(),
        parameter = %words,
        "title threads: created"
    );
}

/// How many of the `len` bytes from `at` may be read: those inside a committed
/// region the host says is readable (`VirtualQuery`), else none.
fn readable(at: usize, len: usize) -> usize {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY,
        PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY, VirtualQuery,
    };
    if at < 0x10000 {
        return 0;
    }
    let mut info = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: a query of our own process's memory into a local.
    if unsafe { VirtualQuery(at as *const c_void, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
        return 0;
    }
    let read = PAGE_READONLY | PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY;
    if info.State != MEM_COMMIT || info.Protect & read == 0 || info.Protect & (PAGE_GUARD | PAGE_NOACCESS) != 0 {
        return 0;
    }
    len.min((info.BaseAddress as usize + info.RegionSize).saturating_sub(at))
}

/// Up to `len` bytes from `at`, as many as [`readable`] allows.
fn read_bytes(at: usize, len: usize) -> Vec<u8> {
    let n = readable(at, len);
    // SAFETY: `n` bytes the host says are committed and readable.
    (0..n).map(|i| unsafe { ((at + i) as *const u8).read_volatile() }).collect()
}

/// Printable text at the start of `bytes`, quoted: four characters or more of
/// narrow or wide (UTF-16, ASCII only) text, ended by a zero or by the bytes.
fn text_of(bytes: &[u8]) -> Option<String> {
    let printable = |c: u16| (0x20..0x7f).contains(&c);
    let narrow = bytes.iter().take_while(|&&b| printable(u16::from(b))).count();
    if narrow >= 4 && (narrow == bytes.len() || bytes[narrow] == 0) {
        return Some(format!("{:?}", String::from_utf8_lossy(&bytes[..narrow])));
    }
    let wide: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    let n = wide.iter().take_while(|&&c| printable(c)).count();
    (n >= 4 && (n == wide.len() || wide[n] == 0)).then(|| format!("{:?}", String::from_utf16_lossy(&wide[..n])))
}

/// A word of a thread's parameter: image + offset where it points into a
/// title image, quoted text where it points at some, else the number.
fn word_of(word: u64) -> String {
    let at = word as usize;
    if crate::runtime::image_containing(at).is_some() {
        return darner_loader::locate(at);
    }
    text_of(&read_bytes(at, 64)).unwrap_or_else(|| format!("{word:#x}"))
}

/// The first four words `parameter` points at, each by [`word_of`]; those
/// not readable left out ("none" for a parameter of none).
fn parameter_words(parameter: usize) -> String {
    if parameter == 0 {
        return "none".to_owned();
    }
    let bytes = read_bytes(parameter, 32);
    let words: Vec<String> =
        bytes.chunks_exact(8).map(|c| word_of(u64::from_le_bytes(c.try_into().expect("eight bytes")))).collect();
    let at = word_of(parameter as u64);
    format!("{at} -> [{}]", words.join(", "))
}

/// Logs a mask the title asks for with `SetThreadGroupAffinity` (its own
/// numbers, as asked), under [`threads_log`].
pub(crate) fn log_group_affinity(thread: *mut c_void, affinity: *const GROUP_AFFINITY) {
    if !threads_log() {
        return;
    }
    if affinity.is_null() {
        tracing::info!(tid = thread_id(thread), by = caller_id(), "title threads: SetThreadGroupAffinity of none");
        return;
    }
    // SAFETY: the title passes a `GROUP_AFFINITY`.
    let asked = unsafe { affinity.read_unaligned() };
    tracing::info!(
        tid = thread_id(thread),
        mask = listed(asked.Mask as u64),
        group = asked.Group,
        by = caller_id(),
        "title threads: SetThreadGroupAffinity"
    );
}

/// Logs a priority the title asks for and the one given, under [`threads_log`].
pub(crate) fn log_priority(thread: *mut c_void, asked: i32, given: i32) {
    if threads_log() {
        tracing::info!(tid = thread_id(thread), asked, given, by = caller_id(), "title threads: SetThreadPriority");
    }
}

/// A title image names a thread: logged, then the host's call.
pub extern "system" fn SetThreadDescription(thread: *mut c_void, name: *const u16) -> i32 {
    let text = if name.is_null() {
        String::new()
    } else {
        // SAFETY: the title passes a string ended by a zero; at most 256 characters read.
        let len = (0..256).take_while(|&i| unsafe { *name.add(i) } != 0).count();
        // SAFETY: `len` characters just read.
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(name, len) })
    };
    tracing::info!(tid = thread_id(thread), name = %text, by = caller_id(), "title threads: SetThreadDescription");
    // SAFETY: the title's arguments, as given.
    unsafe { windows_sys::Win32::System::Threading::SetThreadDescription(thread, name) }
}

/// A title image gives a thread an ideal processor: logged, then the host's call.
pub extern "system" fn SetThreadIdealProcessorEx(
    thread: *mut c_void,
    ideal: *const windows_sys::Win32::System::Kernel::PROCESSOR_NUMBER,
    previous: *mut windows_sys::Win32::System::Kernel::PROCESSOR_NUMBER,
) -> i32 {
    if ideal.is_null() {
        tracing::info!(tid = thread_id(thread), by = caller_id(), "title threads: SetThreadIdealProcessorEx of none");
    } else {
        // SAFETY: the title passes a `PROCESSOR_NUMBER`.
        let asked = unsafe { ideal.read_unaligned() };
        tracing::info!(
            tid = thread_id(thread),
            group = asked.Group,
            processor = asked.Number,
            by = caller_id(),
            "title threads: SetThreadIdealProcessorEx"
        );
    }
    // SAFETY: the title's arguments, as given.
    unsafe { windows_sys::Win32::System::Threading::SetThreadIdealProcessorEx(thread, ideal, previous) }
}

/// `DARNER_TITLE_CORES` as text: `Some(true)` for `workers`, `Some(false)` for `free` (the
/// default), `None` for another value.
fn parse_title_cores(value: Option<&str>) -> Option<bool> {
    match value.map(str::trim) {
        None | Some("") | Some("free") => Some(false),
        Some("workers") => Some(true),
        Some(_) => None,
    }
}

/// A mask of console processors as text: a list ("0-7", "8-12, 13") or a
/// number ("0xff"); `None` for none or past the console's processors.
fn parse_mask(text: &str) -> Option<u64> {
    let text = text.trim();
    let mask = if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()?
    } else {
        let mut mask = 0u64;
        for part in text.split(',').map(str::trim) {
            let (first, last) = part.split_once('-').unwrap_or((part, part));
            let (first, last): (u32, u32) = (first.trim().parse().ok()?, last.trim().parse().ok()?);
            if first > last || last >= 64 {
                return None;
            }
            mask |= (first..=last).fold(0u64, |m, n| m | 1 << n);
        }
        mask
    };
    (mask != 0 && mask >> CONSOLE_PROCESSORS == 0).then_some(mask)
}

/// The console processors a worker thread asks for (`DARNER_TITLE_WORKER_MASK`,
/// default 0-7, where the old log saw a mask the five recording threads' 8-12
/// left; to be confirmed by `DARNER_TITLE_THREADS_LOG=1`). Read once.
fn worker_mask() -> u64 {
    static MASK: OnceLock<u64> = OnceLock::new();
    *MASK.get_or_init(|| match std::env::var("DARNER_TITLE_WORKER_MASK") {
        Err(_) => 0xff,
        Ok(text) => parse_mask(&text).unwrap_or_else(|| {
            tracing::warn!("title workers: DARNER_TITLE_WORKER_MASK={text} is no mask of console processors; 0-7");
            0xff
        }),
    })
}

/// Whether a thread asking for `asked` is a worker: its mask is the workers'.
fn is_worker(asked: &GROUP_AFFINITY, worker: u64) -> bool {
    asked.Mask as u64 == worker
}

/// `DARNER_TITLE_CORES=workers` (default `free`: nothing done): each thread
/// that asks for the workers' console processors ([`worker_mask`]) is given
/// an efficiency core of its own as it asks, by CPU sets
/// (`darner_gpu::place_title_worker`; the mask itself is dealt with as
/// before). Refused, said once, beside `DARNER_CORES=fast|title` and
/// `DARNER_TITLE_AFFINITY=fast|keep` (unset is `fast`): a hard mask would
/// void the selection. Read once, at the latest when the modules are listed.
pub(crate) fn workers() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let value = std::env::var("DARNER_TITLE_CORES").ok();
        let Some(on) = parse_title_cores(value.as_deref()) else {
            tracing::warn!("title workers: DARNER_TITLE_CORES={} is neither free nor workers; free", value.unwrap_or_default());
            return false;
        };
        if !on {
            return false;
        }
        if let Some(cores @ (Mode::Fast | Mode::Title)) = mode() {
            tracing::warn!(?cores, "title workers: DARNER_TITLE_CORES=workers refused beside DARNER_CORES=fast|title (its masks would void the selection)");
            return false;
        }
        let affinity = super::kernel::title_affinity();
        if mode().is_none() && affinity != super::kernel::TitleAffinity::Free {
            tracing::warn!(
                ?affinity,
                "title workers: DARNER_TITLE_CORES=workers refused beside DARNER_TITLE_AFFINITY=fast|keep (unset is fast; the masks passed on would void the selection)"
            );
            return false;
        }
        darner_gpu::title_workers_start(&listed(worker_mask()))
    })
}

/// [`workers`]: places `thread` where the mask it asks for is the workers'.
pub(crate) fn place_worker(thread: *mut c_void, affinity: *const GROUP_AFFINITY) {
    use darner_gpu::TitleWorker;
    if affinity.is_null() || !workers() {
        return;
    }
    // SAFETY: the title passes a `GROUP_AFFINITY`.
    let asked = unsafe { affinity.read_unaligned() };
    if !is_worker(&asked, worker_mask()) {
        return;
    }
    let tid = thread_id(thread);
    match darner_gpu::place_title_worker(thread, tid) {
        TitleWorker::Placed { k, group, number, set, process } => {
            tracing::info!(
                tid,
                k,
                console = listed(asked.Mask as u64),
                group,
                processor = number,
                set,
                process_logical = process,
                "title workers: a worker alone on an efficiency core (the process's default sets now hold process_logical logical processors)"
            );
            if threads_log() {
                let name: Vec<u16> = format!("title-w{k}").encode_utf16().chain([0]).collect();
                // SAFETY: the title's thread handle and a string of ours ended by a zero.
                unsafe { windows_sys::Win32::System::Threading::SetThreadDescription(thread, name.as_ptr()) };
            }
        }
        TitleWorker::Again(_) => {}
        TitleWorker::Full => {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                tracing::info!(tid, "title workers: every worker core is held; this worker and later ones are left as before (logged once)")
            });
        }
        TitleWorker::Refused(why) => {
            tracing::warn!(tid, why = %why, "title workers: a worker not placed; left as before, its core kept free");
        }
    }
}

/// The module, where `DARNER_CORES` is set: the title's `CreateThread` and
/// `SetThreadAffinityMask` are ours; with `DARNER_TITLE_THREADS_LOG=1` also
/// (logging alone where `DARNER_CORES` is unset) its `SetThreadDescription`
/// and `SetThreadIdealProcessorEx`; with `DARNER_DENORMALS=flush` the
/// `CreateThread` that starts the title's threads in the console's floating
/// point mode. All unset, there is none and those calls go to the host as
/// before.
pub(crate) fn module() -> Option<HleModule> {
    // (`DARNER_TITLE_CORES` read and its line said at start; it needs no module.)
    workers();
    if mode().is_none() && !threads_log() && !flush_denormals() {
        return None;
    }
    start();
    let mut exports = vec![hle_export!(SetThreadAffinityMask), hle_export!(CreateThread)];
    if threads_log() {
        tracing::info!("title threads: logged as they are made and placed (DARNER_TITLE_THREADS_LOG=1)");
        exports.extend([hle_export!(SetThreadDescription), hle_export!(SetThreadIdealProcessorEx)]);
    }
    Some(HleModule {
        name: "placement",
        dlls: &[
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-processtopology-*",
            "api-ms-win-core-processthreads-*",
        ],
        exports,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_values() {
        assert_eq!(parse(None), None);
        assert_eq!(parse(Some("")), None);
        assert_eq!(parse(Some(" fast ")), Some(Mode::Fast));
        assert_eq!(parse(Some("title")), Some(Mode::Title));
        assert_eq!(parse(Some("free")), Some(Mode::Free));
        assert_eq!(parse(Some("keep")), None);
    }

    /// Intel hybrid without SMT (Core Ultra 7 265K-like): P-cores class 1.
    #[test]
    fn hybrid_binds_the_fast_class() {
        let p = [0u64, 1, 6, 7, 8, 9, 18, 19];
        let cores: Vec<(u8, u64)> =
            (0..20u64).map(|n| (u8::from(p.contains(&n)), 1 << n)).collect();
        let fast = p.iter().fold(0, |m, n| m | 1 << n);
        // One L3 over all.
        let better = better_of(&cores, &[(36 << 20, (1 << 20) - 1)]).unwrap();
        assert_eq!(better, fast);
        assert_eq!(wanted(better, (1 << 20) - 1), Some(fast));
    }

    /// Dual-CCD with 3D V-Cache on CCD0 (9950X3D-like): SMT siblings adjacent.
    #[test]
    fn x3d_binds_the_larger_cache() {
        let cores: Vec<(u8, u64)> = (0..16u64).map(|c| (0, 0b11 << (2 * c))).collect();
        let caches = [(96 << 20, 0xffff), (32 << 20, 0xffff_0000)];
        let better = better_of(&cores, &caches).unwrap();
        assert_eq!(better, 0xffff);
        assert_eq!(wanted(better, 0xffff_ffff), Some(0xffff));
    }

    // The `largest_cache_mask` tests, from the port source.
    #[test]
    fn symmetric_l3_domains_choose_one_console_sized_domain() {
        let first = 0xffff;
        let second = 0xffff_0000;
        assert_eq!(largest_cache_mask(&[(32, second), (32, first)], first | second), first);
    }

    #[test]
    fn symmetric_l3_domains_smaller_than_console_keep_the_union() {
        let first = 0x0fff;
        let second = 0x0fff_0000;
        assert_eq!(largest_cache_mask(&[(32, first), (32, second)], first | second), first | second);
    }

    #[test]
    fn symmetric_l3_tie_uses_the_exact_console_processor_threshold() {
        let fourteen = (1u64 << CONSOLE_PROCESSORS) - 1;
        let second_fourteen = fourteen << 16;
        assert_eq!(largest_cache_mask(&[(32, second_fourteen), (32, fourteen)], fourteen | second_fourteen), fourteen);

        let thirteen = (1u64 << (CONSOLE_PROCESSORS - 1)) - 1;
        let second_thirteen = thirteen << 16;
        assert_eq!(
            largest_cache_mask(&[(32, second_thirteen), (32, thirteen)], thirteen | second_thirteen),
            thirteen | second_thirteen
        );
    }

    #[test]
    fn unequal_l3_sizes_keep_the_largest_domain() {
        let first = 0xffff;
        let second = 0xffff_0000;
        assert_eq!(largest_cache_mask(&[(32, first), (96, second)], first | second), second);
    }

    #[test]
    fn a_single_largest_l3_domain_keeps_existing_selection() {
        let larger_cache = 0x0fff;
        let smaller_cache = 0xffff_0000;
        assert_eq!(largest_cache_mask(&[(96, larger_cache), (32, smaller_cache)], larger_cache | smaller_cache), larger_cache);
    }

    #[test]
    fn selected_l3_mask_is_limited_to_the_fastest_class() {
        let first = 0xffff;
        let fastest = 0x00ff;
        assert_eq!(largest_cache_mask(&[(96, first)], fastest), fastest);
    }

    #[test]
    fn no_l3_cache_data_returns_an_empty_mask() {
        assert_eq!(largest_cache_mask(&[], u64::MAX), 0);
    }

    #[test]
    fn alike_cores_bind_nothing() {
        let cores: Vec<(u8, u64)> = (0..8u64).map(|c| (0, 0b11 << (2 * c))).collect();
        let better = better_of(&cores, &[(32 << 20, 0xffff)]).unwrap();
        assert_eq!(wanted(better, 0xffff), None);
        // A process started on part of them: inside it, all alike.
        assert_eq!(wanted(better, 0xff), None);
    }

    #[test]
    fn title_mode_translates_console_processors_to_cores() {
        let cores: Vec<(u8, u64)> = (0..16u64).map(|c| (0, 0b11 << (2 * c))).collect();
        let console = console_cores(&cores);
        // The five recording threads' pool, 8-12: cores 8 to 12, both halves.
        assert_eq!(translated(0x1f00, &console), Placed::Host(0x3ff_0000));
        assert_eq!(translated(1 << 13, &console), Placed::Host(0b11 << 26));
        // "All", made from the host's count, and none: as they are.
        assert_eq!(translated(0xffff_ffff, &console), Placed::AsItIs);
        assert_eq!(translated(0, &console), Placed::AsItIs);
        // Eight cores: fewer than the console's fourteen processors.
        let few: Vec<(u8, u64)> = (0..8u64).map(|c| (0, 0b11 << (2 * c))).collect();
        assert_eq!(translated(0x1f00, &console_cores(&few)), Placed::Dropped);
    }

    /// This host describes its cores and caches in a form the parse reads.
    #[test]
    fn host_described() {
        let cores = classed(&described(CORE).expect("cores described")).expect("one group");
        assert!(!cores.is_empty());
        let caches = third_level(&described(CACHE).expect("caches described"));
        let better = better_of(&cores, &caches).expect("a better set");
        let all = cores.iter().fold(0, |m, c| m | c.1);
        assert_eq!(better & !all, 0);
        eprintln!("host cores {}, better {}, L3s {caches:?}", listed(all), listed(better));
    }

    #[test]
    fn processor_lists() {
        assert_eq!(listed(0x1f00), "8-12");
        assert_eq!(listed(0x20ff), "0-7, 13");
        assert_eq!(listed(0), "");
    }

    #[test]
    fn placement_of_title_workers_by_their_mask() {
        assert_eq!(parse_title_cores(None), Some(false));
        assert_eq!(parse_title_cores(Some("free")), Some(false));
        assert_eq!(parse_title_cores(Some(" workers ")), Some(true));
        assert_eq!(parse_title_cores(Some("fast")), None);
        assert_eq!(parse_mask("0-7"), Some(0xff));
        assert_eq!(parse_mask(" 8-12, 13 "), Some(0x3f00));
        assert_eq!(parse_mask("0xFF"), Some(0xff));
        assert_eq!(parse_mask("13"), Some(1 << 13));
        assert_eq!((parse_mask("0-14"), parse_mask("7-3"), parse_mask(""), parse_mask("0x0")), (None, None, None, None));
        // The console's 0-7 as the game passes it, in group 0; the others are no workers.
        let asked = |mask: usize| GROUP_AFFINITY { Mask: mask, Group: 0, Reserved: [0; 3] };
        assert!(is_worker(&asked(0xff), 0xff));
        for other in [0x3fff, 0x1f00, 0x3f00, 1 << 13, 0x7f, 0] {
            assert!(!is_worker(&asked(other), 0xff));
        }
    }

    #[test]
    fn placement_log_reads_text_and_words() {
        assert_eq!(text_of(b"Worker\0junk").as_deref(), Some("\"Worker\""));
        assert_eq!(text_of(b"Job1").as_deref(), Some("\"Job1\""));
        assert_eq!(text_of(b"abc\0"), None);
        assert_eq!(text_of(&[0x10, 0x20, 0x30, 0x40, 0, 0, 0, 0]), None);
        let wide: Vec<u8> = "Audio\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(text_of(&wide).as_deref(), Some("\"Audio\""));
        // Memory of ours: a parameter pointing at text, and at nothing readable.
        let name = b"title-job\0".to_vec();
        let words = [name.as_ptr() as u64, 7, 0, 0];
        let shown = parameter_words(words.as_ptr() as usize);
        assert!(shown.ends_with("[\"title-job\", 0x7, 0x0, 0x0]"), "{shown}");
        assert_eq!(parameter_words(0), "none");
        assert_eq!(read_bytes(8, 32), Vec::<u8>::new());
    }

    #[test]
    fn entries_walk() {
        // Two entries: one core (relation 0, size 48), one cache (2, 56).
        let mut bytes = vec![0u8; 48 + 56];
        bytes[4] = 48;
        bytes[48] = 2;
        bytes[52] = 56;
        assert_eq!(entries(&bytes, CORE).unwrap().len(), 1);
        assert_eq!(entries(&bytes, CACHE).unwrap().len(), 1);
        // A size past the end is not trusted.
        bytes[52] = 60;
        assert!(entries(&bytes, CACHE).is_none());
    }

    #[test]
    fn ported_switch_default_is_fast_only_when_asked() {
        assert_eq!(parse_with_default(None, false), None);
        assert_eq!(parse_with_default(None, true), Some(Mode::Fast));
        assert_eq!(parse_with_default(Some(""), true), Some(Mode::Fast));
        assert_eq!(parse_with_default(Some("keep"), true), Some(Mode::Fast));
        assert_eq!(parse_with_default(Some("free"), true), Some(Mode::Free));
        assert_eq!(parse_with_default(Some("title"), false), Some(Mode::Title));
    }
}
