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
//! From the port source, each off by default:
//! - `DARNER_PORTED_CORES_DEFAULT=1`: the port source's default, `fast` where
//!   `DARNER_CORES` is unset or not understood.
//! - `DARNER_PORTED_CORES_ONE_L3=1`: the port source's choice among third-level caches of
//!   one size ([`largest_cache_mask`]): on a processor with several caches of
//!   the same size (a symmetric multi-CCD one) the lowest-numbered one that
//!   holds all fourteen console processors, where Darner takes all of them
//!   (and so binds nothing, all cores being alike).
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

/// The better cores of `cores` (class, processors), as a mask of their
/// processors: of the cores of the fastest class, those under the largest of
/// `caches` (size, processors) where the sizes of those over them differ,
/// else all of that class.
fn better_of(cores: &[(u8, u64)], caches: &[(u64, u64)]) -> Option<u64> {
    let fastest = cores.iter().map(|core| core.0).max()?;
    let fast = cores.iter().filter(|core| core.0 == fastest).fold(0, |all, core| all | core.1);
    let under = if one_l3() {
        largest_cache_mask(caches, fast)
    } else {
        let over: Vec<&(u64, u64)> = caches.iter().filter(|cache| cache.1 & fast != 0).collect();
        let largest = over.iter().map(|cache| cache.0).max();
        over.iter().filter(|cache| Some(cache.0) == largest).fold(0, |all, cache| all | cache.1)
    };
    Some(if under & fast != 0 { under & fast } else { fast })
}

/// `DARNER_PORTED_CORES_ONE_L3=1`, read once.
fn one_l3() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| ported_switch("DARNER_PORTED_CORES_ONE_L3"))
}

/// The port source's processors under the largest L3 cache(s), restricted to the
/// fastest core class (`DARNER_PORTED_CORES_ONE_L3=1`).
///
/// On symmetric multi-CCD CPUs, equally sized L3 domains would otherwise be
/// unioned and disable `fast` placement. Pick the lowest-numbered domain only
/// when it can provide all console processors; otherwise preserve the union.
fn largest_cache_mask(caches: &[(u64, u64)], fast: u64) -> u64 {
    let largest = caches
        .iter()
        .filter(|(_, mask)| *mask & fast != 0)
        .map(|(size, _)| *size)
        .max();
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
        && let Some(mask) = masks
            .iter()
            .copied()
            .find(|mask| mask.count_ones() >= CONSOLE_PROCESSORS as u32)
    {
        return mask;
    }
    masks.into_iter().fold(0, |all, mask| all | mask)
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
/// title's threads run (the module's text). Called before the thread runs title code.
pub fn title_thread() {
    bind(current_thread(), Side::Title);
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
    if bound_to().is_none() {
        // SAFETY: the title's arguments, as given.
        return unsafe { host_create(attributes.cast(), stack, start, parameter, flags, id) };
    }
    // SAFETY: as above, suspended.
    let thread = unsafe { host_create(attributes.cast(), stack, start, parameter, flags | CREATE_SUSPENDED, id) };
    if thread.is_null() {
        return thread;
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

/// The module, where `DARNER_CORES` is set: the title's `CreateThread` and
/// `SetThreadAffinityMask` are ours. Unset, there is none and those calls go
/// to the host as before.
pub(crate) fn module() -> Option<HleModule> {
    mode()?;
    start();
    Some(HleModule {
        name: "placement",
        dlls: &[
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-processtopology-*",
            "api-ms-win-core-processthreads-*",
        ],
        exports: vec![hle_export!(SetThreadAffinityMask), hle_export!(CreateThread)],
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

    // The port source's tests of `largest_cache_mask` (DARNER_PORTED_CORES_ONE_L3).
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
        assert_eq!(
            largest_cache_mask(&[(32, second_fourteen), (32, fourteen)], fourteen | second_fourteen),
            fourteen
        );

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
        assert_eq!(
            largest_cache_mask(&[(96, larger_cache), (32, smaller_cache)], larger_cache | smaller_cache),
            larger_cache
        );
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
}
