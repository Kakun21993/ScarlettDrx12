//! Buffers of 64 KiB made ahead of the title's need for them.
//!
//! Every title buffer gets a copy of the host's, rounded up to 64 KiB, and with
//! `DARNER_CARD_BUFFERS` a second one in the card's memory. Making one pair takes about
//! 0.8 ms (two committed resources, each waited for until its memory is there), and the title
//! asks for thousands in the frame a scene starts in: the first frame with a 3D scene of a new
//! game made 3,450 of them and stood for 2.8 s of its 4 s over them alone (run full1,
//! 2026-11-27, RTX 4070 SUPER + Ryzen 7 7800X3D), and while a scene streams in about a
//! thousand a second are made by the threads a frame waits for.
//!
//! A thread of low priority makes them while the title shows its logos and keeps some in
//! store afterwards (`DARNER_BUFFERS_AHEAD=<n>`: that many at first, at most 1024 kept
//! afterwards; default 4096; `0`: none, every buffer is made when it is asked for, as before).
//! A buffer taken from here is what [`crate::host::Host::shared_buffer`] or
//! [`crate::host::Host::uav_buffer`] would have made then: new, zeroed, its memory there.
//!
//! Size classes (`DARNER_AHEAD_CLASSES=1`; off by default). Only a card copy of exactly 64 KiB
//! got a buffer from the store: every larger one was a committed buffer made on the asking
//! thread, with the copy table's write lock held (`crate::shadow` `card_room_for`; how often and
//! how long: `DARNER_MAKE_STALLS=report`). With the switch the card's store has five classes,
//! 64, 128, 256, 512 and 960 KiB ([`CLASSES`]: so many at first, a quarter of that kept), and a
//! card copy of up to 960 KiB takes a buffer of the first class it fits in ([`card_class`]): the
//! buffer can be larger than the copy (192 KiB in a buffer of 256), as one of `uav_buffer_now`
//! would be new, zeroed, in the common state, with its memory there. The refill keeps its
//! thread, with other rules: under seven tenths of the card's budget each class is filled to
//! what it keeps; above that, up to the card's whole budget, only what was taken from it since
//! (the store does not grow there, it only gives back what the frame took); under the PC's
//! memory pressure too (these buffers lie in the card's memory), but never with the system's
//! commit critical (`crate::residency::critical_commit`); and all classes together hold at
//! most `DARNER_AHEAD_MB` (256 by default). Once the first lot is made (or the cap is reached)
//! the classes above 64 KiB are trimmed to what they keep. The idea of standing card buffers by
//! size is Gimzzy-Larp 3.0.0's (`copyslab.rs`, `heaps.rs`, GPL-3.0-or-later); written anew here
//! on our store.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

/// The size of the buffers made ahead: what a title buffer of up to 64 KiB is rounded to.
pub(crate) const SIZE: u64 = 1 << 16;

/// Kept in store once the first lot is made (`DARNER_BUFFERS_KEPT=<n>`;
/// 1024 by default, at most 16384).
fn kept() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("DARNER_BUFFERS_KEPT").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1024).min(16384))
}

/// The share of the card's budget (hundredths) under which the store goes on
/// making buffers on the card (`DARNER_AHEAD_CARD_PCT`; 70 by default).
/// With the texture queue filling the card to 95% the store was never
/// filled again once a world had loaded at 70: every title buffer of 64 KiB
/// asked for while driving was made when asked for, in the frame (an RTX
/// 5090 run: the frames over 100 ms came with 35 such buffers a second
/// against 6 in the others). The title's own copies are let up to 97%.
fn card_pct() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("DARNER_AHEAD_CARD_PCT").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(70).clamp(10, 97))
}

/// A buffer the CPU maps, and where.
struct Shared(ID3D12Resource, usize);

// SAFETY: D3D12 objects are free-threaded; the address is of the buffer's own mapping, which
// lives as long as it does.
unsafe impl Send for Shared {}

struct Card(ID3D12Resource);

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Card {}

static SHARED: Mutex<Vec<Shared>> = Mutex::new(Vec::new());
static CARD: Mutex<Vec<Card>> = Mutex::new(Vec::new());
/// Whether the title's buffers get a side in the card's memory (seen by `crate::shadow`).
static CARD_WANTED: AtomicBool = AtomicBool::new(false);
/// Taken from the store: buffers the CPU maps, buffers on the card.
static TAKEN: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];

fn first() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        // A fraction on a small host: these are L0 buffers, and with under
        // 24 GiB of RAM the L0 caches of ours add up past the 8 GiB Windows
        // gives the card (issue #1520). A switch decides as before.
        crate::residency::scaled_default(
            std::env::var("DARNER_BUFFERS_AHEAD").ok().and_then(|v| v.trim().parse::<u64>().ok()),
            512,
            4096,
        )
        .min(16384) as usize
    })
}

/// Starts the thread that makes the buffers, once. Called when the first title buffer of any
/// size gets a copy in the card's memory ([`want_card`]), which is in a run's first second:
/// the store is full long before the first frame with a scene (started at the first buffer of
/// [`SIZE`], as until run v1q of 2026-11-27, it was 46 s into the run and 2 s before that
/// frame: 1,806 of its 3,674 buffers were still made when asked for).
///
/// Not at the first buffer of ours of any kind: the tools make such buffers too, and `darner
/// warm` starts a process for every 40 pipelines. With 4,096 buffers made in each of them it
/// compiled 18 pipelines a second in place of 350 (2026-11-27, 88,604 pipelines).
pub(crate) fn start() {
    if first() == 0 {
        return;
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        if std::thread::Builder::new().name("darner-ahead".into()).spawn(fill).is_err() {
            tracing::warn!("no thread for the buffers made ahead: each is made when it is asked for");
        }
    });
}

/// Says that the title's buffers get a side in the card's memory, so such buffers are made
/// ahead from now on.
pub(crate) fn want_card() {
    CARD_WANTED.store(true, Ordering::Relaxed);
    start();
}

/// A buffer of [`SIZE`] the CPU maps, if one is in store.
pub(crate) fn shared() -> Option<(ID3D12Resource, *mut u8)> {
    if first() == 0 {
        return None;
    }
    let made = SHARED.lock().unwrap_or_else(|e| e.into_inner()).pop()?;
    TAKEN[0].fetch_add(1, Ordering::Relaxed);
    Some((made.0, made.1 as *mut u8))
}

/// A buffer of [`SIZE`] in the card's memory, if one is in store. Asking says that the
/// title's buffers get such a side, so they are made ahead from now on.
pub(crate) fn card() -> Option<ID3D12Resource> {
    if first() == 0 {
        return None;
    }
    CARD_WANTED.store(true, Ordering::Relaxed);
    let made = CARD.lock().unwrap_or_else(|e| e.into_inner()).pop()?;
    TAKEN[1].fetch_add(1, Ordering::Relaxed);
    CLASS_TAKEN[0].fetch_add(1, Ordering::Relaxed);
    Some(made.0)
}

// Opt-in: only idle, never-issued buffers are affected. The original path is unchanged.
fn adaptive() -> bool {
    std::env::var_os("DARNER_LOWSPEC_ADAPTIVE").is_some_and(|v| v == "1")
}

const GIB: u64 = 1 << 30;

fn ram_pressure(was: bool, physical: u64, commit_free: u64) -> bool {
    if was {
        physical < 3 * GIB || commit_free < 2 * GIB
    } else {
        physical < 2 * GIB || commit_free < GIB
    }
}

fn card_pressure(was: bool, budget: u64, used: u64) -> bool {
    budget == 0 || used >= budget / 100 * if was { 65 } else { 80 }
}

fn system_commit_free() -> Option<u64> {
    use crate::memcalls::ps::{K32GetPerformanceInfo, PERFORMANCE_INFORMATION};
    let mut info = PERFORMANCE_INFORMATION {
        cb: std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32,
        ..Default::default()
    };
    // SAFETY: the structure and length describe writable storage.
    if unsafe { K32GetPerformanceInfo(&mut info, info.cb) } == 0 {
        return None;
    }
    Some((info.CommitLimit.saturating_sub(info.CommitTotal) as u64).saturating_mul(info.PageSize as u64))
}

/// With `DARNER_AHEAD_CARD_KEEP=<n>` (unset: as before, the store refills
/// to [`kept`] and keeps what it has), once the first lot is made the store
/// on the card is kept to what is taken: twice the most taken in one second
/// of the last [`RATE_SECONDS`], at least `n`, at most [`kept`]; what is
/// past that goes once a second. The card ledger's "ahead-store" held
/// 57-256 MB of them, 900-4,000 buffers of 64 KiB, with the card over its
/// budget (2026-11-30, RTX 5070, Series X 1440p). They were never handed
/// out: nothing reads them.
fn card_keep_floor() -> Option<usize> {
    static N: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        let n = std::env::var("DARNER_AHEAD_CARD_KEEP").ok().and_then(|v| v.trim().parse::<usize>().ok());
        if let Some(n) = n {
            tracing::info!(floor = n, "buffers made ahead on the card are kept to what is taken (DARNER_AHEAD_CARD_KEEP)");
        }
        n
    })
}

/// The seconds [`card_keep`] looks back over.
const RATE_SECONDS: usize = 8;

/// How many buffers the card's store keeps: twice the most of `taken` (one
/// count a second), at least `floor`, at most `most`.
fn card_keep(floor: usize, taken: &[usize], most: usize) -> usize {
    let busiest = taken.iter().copied().max().unwrap_or(0);
    busiest.saturating_mul(2).max(floor).min(most.max(floor))
}

fn trim_idle<T>(pool: &Mutex<Vec<T>>, keep: usize) {
    let gone = {
        let mut pool = pool.lock().unwrap_or_else(|e| e.into_inner());
        let keep = keep.min(pool.len());
        pool.split_off(keep)
    };
    // Release COM resources outside the lock. These have never been handed to a title list.
    drop(gone);
}

/// A buffer of [`SIZE`] in the card's memory, if [`CARD_WANTED`] is already set and one is
/// in store. Never starts [`fill`], so tools like `darner warm` do not spawn it.
pub(crate) fn card_if_ready() -> Option<ID3D12Resource> {
    if first() == 0 || !CARD_WANTED.load(Ordering::Relaxed) {
        return None;
    }
    let made = CARD.lock().unwrap_or_else(|e| e.into_inner()).pop()?;
    TAKEN[1].fetch_add(1, Ordering::Relaxed);
    CLASS_TAKEN[0].fetch_add(1, Ordering::Relaxed);
    Some(made.0)
}

/// Whether the card's store has size classes (`DARNER_AHEAD_CLASSES=1`; off by default).
pub(crate) fn classes_on() -> bool {
    crate::asked_for!("DARNER_AHEAD_CLASSES")
}

/// The card store's classes: KiB, and how many are made at first (a quarter of that kept).
/// The first is [`CARD`], which keeps its own counts ([`first`], [`kept`]).
const CLASSES: [(u64, usize); 5] = [(64, 4096), (128, 512), (256, 256), (512, 128), (960, 64)];

/// The stores of the classes past the first.
static CLASS_CARD: [Mutex<Vec<Card>>; 4] = [const { Mutex::new(Vec::new()) }; 4];
/// Taken from each class's store, and asked of it when it was empty, since the start.
static CLASS_TAKEN: [AtomicUsize; 5] = [const { AtomicUsize::new(0) }; 5];
static CLASS_MISSED: [AtomicUsize; 5] = [const { AtomicUsize::new(0) }; 5];
/// The same, as last said ([`classes_said`]).
static CLASS_SAID: Mutex<[[usize; 2]; 5]> = Mutex::new([[0; 2]; 5]);

fn class_store(class: usize) -> &'static Mutex<Vec<Card>> {
    if class == 0 { &CARD } else { &CLASS_CARD[class - 1] }
}

fn class_bytes(class: usize) -> u64 {
    CLASSES[class].0 << 10
}

/// The class a card copy of `size` bytes takes its buffer from: the first it fits in; `None`
/// past the last.
fn class_of(size: u64) -> Option<usize> {
    (0..CLASSES.len()).find(|&c| size <= class_bytes(c))
}

/// The most bytes the classes hold together (`DARNER_AHEAD_MB`; 256 by default).
fn cap_bytes() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("DARNER_AHEAD_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(256) << 20)
}

fn held_bytes() -> u64 {
    (0..CLASSES.len()).map(|c| class_store(c).lock().unwrap_or_else(|e| e.into_inner()).len() as u64 * class_bytes(c)).sum()
}

/// A buffer in the card's memory for a card copy of `size` bytes, from the first class it fits
/// in, if one is in store (`DARNER_AHEAD_CLASSES`): of the class's size, which can be more than
/// `size`. Asking says that the title's buffers get such a side, as [`card`] does.
pub(crate) fn card_class(size: u64) -> Option<ID3D12Resource> {
    if first() == 0 {
        return None;
    }
    CARD_WANTED.store(true, Ordering::Relaxed);
    let class = class_of(size)?;
    let Some(made) = class_store(class).lock().unwrap_or_else(|e| e.into_inner()).pop() else {
        CLASS_MISSED[class].fetch_add(1, Ordering::Relaxed);
        return None;
    };
    if class == 0 {
        TAKEN[1].fetch_add(1, Ordering::Relaxed);
    }
    CLASS_TAKEN[class].fetch_add(1, Ordering::Relaxed);
    Some(made.0)
}

/// Where the card's use stands for a buffer of a class: under the store's line
/// ([`card_pct`]), over it but within the budget, or past the budget.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Room {
    Under,
    Over,
    Full,
}

/// How many buffers of `size` bytes a class with `have` that keeps `want` is to get: all it
/// lacks under the line, no more than the `owed` taken since its last refill over it, none past
/// the budget, and never past the `left` bytes of the cap.
fn refill_amount(have: usize, want: usize, room: Room, owed: usize, left: u64, size: u64) -> usize {
    let short = want.saturating_sub(have);
    let short = match room {
        Room::Under => short,
        Room::Over => short.min(owed),
        Room::Full => 0,
    };
    short.min(usize::try_from(left / size.max(1)).unwrap_or(usize::MAX))
}

/// The classes' figures for the `DARNER_MAKE_STALLS` summary: in store, taken and missed since
/// the last summary, by class; and the bytes held. Empty with the switch off.
pub(crate) fn classes_said() -> String {
    if !classes_on() {
        return String::new();
    }
    let mut said = CLASS_SAID.lock().unwrap_or_else(|e| e.into_inner());
    let mut text = String::from("; ready-made card buffers (DARNER_AHEAD_CLASSES) by KiB, in store/taken/missed:");
    for (c, &(kib, _)) in CLASSES.iter().enumerate() {
        let now = [CLASS_TAKEN[c].load(Ordering::Relaxed), CLASS_MISSED[c].load(Ordering::Relaxed)];
        let have = class_store(c).lock().unwrap_or_else(|e| e.into_inner()).len();
        text.push_str(&format!(
            " {kib} {have}/{}/{}",
            now[0].saturating_sub(said[c][0]),
            now[1].saturating_sub(said[c][1])
        ));
        said[c] = now;
    }
    text.push_str(&format!(", {} MB held of at most {} MB", held_bytes() >> 20, cap_bytes() >> 20));
    text
}

/// One round of the classes' refill: at most one buffer for each class that is to get some
/// ([`refill_amount`]). `firsts`: the first lot is not made yet; `card_want`: what the first
/// class keeps; `owed_base`: each class's takes counted at its last refill. Whether anything was
/// made, and whether the cap held something back.
fn class_round(host: &crate::host::Host, firsts: bool, card_want: usize, owed_base: &mut [usize; 5]) -> (bool, bool) {
    if crate::residency::critical_commit() {
        return (false, false);
    }
    let memory = host.video_memory();
    let cap = cap_bytes();
    let mut held = held_bytes();
    let (mut made, mut capped) = (false, false);
    for (c, &(_, firsts_of)) in CLASSES.iter().enumerate() {
        let size = class_bytes(c);
        let want = if c == 0 {
            card_want
        } else if firsts {
            firsts_of
        } else {
            firsts_of / 4
        };
        let have = class_store(c).lock().unwrap_or_else(|e| e.into_inner()).len();
        let room = match memory {
            None => Room::Under,
            Some([budget, used, ..]) if used + size <= budget / 100 * card_pct() => Room::Under,
            Some([budget, used, ..]) if used + size <= budget => Room::Over,
            Some(_) => Room::Full,
        };
        let taken = CLASS_TAKEN[c].load(Ordering::Relaxed);
        if room == Room::Under {
            owed_base[c] = taken;
        }
        let owed = taken.saturating_sub(owed_base[c]);
        let left = cap.saturating_sub(held);
        if refill_amount(have, want, room, owed, left, size) == 0 {
            capped |= have < want && left < size;
            continue;
        }
        let Some(buffer) = host.uav_buffer_now(size) else {
            continue;
        };
        crate::cardledger::retag(&buffer, crate::cardledger::Kind::AheadStore);
        class_store(c).lock().unwrap_or_else(|e| e.into_inner()).push(Card(buffer));
        held += size;
        if room != Room::Under {
            owed_base[c] += 1;
        }
        made = true;
    }
    (made, capped)
}

// A failing speculative allocation must not turn the refill worker into a
// tight retry loop. Keep the CPU-visible and card-local lanes independent.
const RETRY_DELAY: Duration = Duration::from_millis(50);

#[derive(Default)]
struct RetryGate(Option<Instant>);

impl RetryGate {
    fn ready(&self, needed: bool, now: Instant) -> bool {
        needed && self.0.is_none_or(|at| now >= at)
    }

    fn completed(&mut self, now: Instant, success: bool) {
        self.0 = if success { None } else { Some(now + RETRY_DELAY) };
    }
}

fn fill() {
    crate::cores::keep_off_the_frames_cores("darner-ahead");
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_NORMAL};
        // Below normal by default; `DARNER_AHEAD_NORMAL=1`: normal, so a
        // busy frame's threads do not starve the refill while a scene streams.
        let priority = if std::env::var_os("DARNER_AHEAD_NORMAL").is_some_and(|v| v == "1") {
            THREAD_PRIORITY_NORMAL
        } else {
            THREAD_PRIORITY_BELOW_NORMAL
        };
        // SAFETY: this thread's own priority.
        unsafe { SetThreadPriority(GetCurrentThread(), priority) };
    }
    // (The first buffer may be asked for while the host is still being set up.)
    let mut waited = 0;
    let host = loop {
        if let Some(host) = crate::host::host() {
            break host;
        }
        waited += 1;
        if waited > 1200 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let began = std::time::Instant::now();
    let mut want = first();
    let mut said = false;
    let adaptive = adaptive();
    let mut ram_high = false;
    let mut card_high = false;
    let mut sampled = None::<std::time::Instant>;
    let mut shared_retry = RetryGate::default();
    let mut card_retry = RetryGate::default();
    // (`DARNER_AHEAD_CARD_KEEP`: what the card's store keeps, once the first
    // lot is made; the takes of the last seconds; when they were last looked at.)
    let mut card_want = want;
    let mut taken_ring = std::collections::VecDeque::<usize>::with_capacity(RATE_SECONDS);
    let mut taken_before = 0usize;
    let mut looked = Instant::now();
    // (`DARNER_AHEAD_CLASSES`: each class's takes counted at its last refill)
    let mut class_owed = [0usize; CLASSES.len()];
    loop {
        if said
            && let Some(floor) = card_keep_floor()
            && looked.elapsed() >= Duration::from_secs(1)
        {
            looked = Instant::now();
            let taken = TAKEN[1].load(Ordering::Relaxed);
            if taken_ring.len() == RATE_SECONDS {
                taken_ring.pop_front();
            }
            taken_ring.push_back(taken.saturating_sub(taken_before));
            taken_before = taken;
            card_want = card_keep(floor, taken_ring.make_contiguous(), want);
            trim_idle(&CARD, card_want);
        } else if !said {
            card_want = want;
            taken_before = TAKEN[1].load(Ordering::Relaxed);
        }
        if adaptive && sampled.is_none_or(|t| t.elapsed().as_secs() >= 1) {
            let physical = crate::host::available_physical_ram();
            let commit = system_commit_free();
            let memory = host.video_memory();
            let next_ram = match (physical, commit) {
                (Some(p), Some(c)) => ram_pressure(ram_high, p, c),
                _ => true,
            };
            let next_card = memory.is_none_or(|[budget, used, ..]| card_pressure(card_high, budget, used));
            if sampled.is_none() || next_ram != ram_high || next_card != card_high {
                tracing::info!(?physical, ?commit, ?memory, ram_pressure = next_ram, card_pressure = next_card,
                    "lowspec ahead pool pressure (bytes)");
            }
            ram_high = next_ram;
            card_high = next_card;
            if ram_high {
                trim_idle(&SHARED, 0);
            }
            if ram_high || card_high {
                trim_idle(&CARD, 0);
            }
            sampled = Some(std::time::Instant::now());
        }
        let shared = SHARED.lock().unwrap_or_else(|e| e.into_inner()).len();
        let card = CARD.lock().unwrap_or_else(|e| e.into_inner()).len();
        let card_wanted = CARD_WANTED.load(Ordering::Relaxed);
        // On the card only while it has room to spare: a store there must not take what
        // textures need (seven tenths of the budget; the title's own copies stop at eight).
        let card_room = card_wanted
            && host.video_memory().is_none_or(|[budget, used, ..]| used + SIZE <= budget / 100 * card_pct());
        let (more_shared, more_card) = (
            shared < want && !ram_high,
            card < card_want && card_room && !ram_high && !card_high,
        );
        // `DARNER_AHEAD_CLASSES`: the card's store, the first class too, is filled by its own
        // rules ([`class_round`]), and the 64 KiB lane on the card above makes none.
        let classes = classes_on() && card_wanted;
        let more_card = more_card && !classes;
        let (class_made, class_capped) = if !classes {
            (false, false)
        } else if adaptive && (ram_high || card_high) {
            for store in &CLASS_CARD {
                trim_idle(store, 0);
            }
            (false, false)
        } else {
            if said {
                for (store, &(_, firsts_of)) in CLASS_CARD.iter().zip(&CLASSES[1..]) {
                    trim_idle(store, firsts_of / 4);
                }
            }
            class_round(host, !said, card_want, &mut class_owed)
        };
        if !more_shared && !more_card {
            if !said && shared >= want && (card >= want || !card_room || class_capped) && card_wanted {
                said = true;
                tracing::info!(
                    "buffers of 64 KiB made ahead (DARNER_BUFFERS_AHEAD={}): {} the CPU maps, {} on the card, in store {:.1} s after \
                     the first title buffer got its copy on the card; taken meanwhile {} and {}; from now on {} are kept",
                    first(),
                    shared,
                    card,
                    began.elapsed().as_secs_f64(),
                    TAKEN[0].load(Ordering::Relaxed),
                    TAKEN[1].load(Ordering::Relaxed),
                    first().min(kept())
                );
                want = first().min(kept());
                card_want = want;
            }
            if !class_made {
                std::thread::sleep(std::time::Duration::from_millis(if said { 20 } else { 50 }));
            }
            continue;
        }
        // Under host memory pressure the store fills no further: what is made
        // sits in L0 whole, and filling it under pressure helped a 16 GB PC's
        // commit reach its cap in ~95 s of world load (issue #1520). What is
        // there keeps being served; the loop comes back once the pressure is
        // gone.
        if crate::residency::pressured() || crate::residency::critical_commit() {
            std::thread::sleep(std::time::Duration::from_millis(200));
            continue;
        }
        let try_shared = shared_retry.ready(more_shared, Instant::now());
        if try_shared {
            let made = host.shared_buffer_now(SIZE);
            shared_retry.completed(Instant::now(), made.is_some());
            if let Some((buffer, data)) = made {
                SHARED.lock().unwrap_or_else(|e| e.into_inner()).push(Shared(buffer, data as usize));
            }
        }
        let try_card = card_retry.ready(more_card, Instant::now());
        if try_card {
            let made = host.uav_buffer_now(SIZE);
            card_retry.completed(Instant::now(), made.is_some());
            if let Some(buffer) = made {
                crate::cardledger::retag(&buffer, crate::cardledger::Kind::AheadStore);
                CARD.lock().unwrap_or_else(|e| e.into_inner()).push(Card(buffer));
            }
        }
        if !try_shared && !try_card {
            // Work is wanted, but every eligible lane is cooling down.
            // Sleep instead of polling memory budgets and locks in a spin.
            std::thread::sleep(Duration::from_millis(10));
        }
        if adaptive {
            // Back off if allocation fails rather than repeatedly hammering the driver.
            let shared_now = SHARED.lock().unwrap_or_else(|e| e.into_inner()).len();
            let card_now = CARD.lock().unwrap_or_else(|e| e.into_inner()).len();
            if shared_now <= shared && card_now <= card {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ram_pressure_has_hysteresis() {
        assert!(ram_pressure(false, GIB, 4 * GIB));
        assert!(ram_pressure(false, 4 * GIB, GIB - 1));
        assert!(ram_pressure(true, 2 * GIB, 3 * GIB));
        assert!(!ram_pressure(true, 3 * GIB, 2 * GIB));
        assert!(!ram_pressure(false, 2 * GIB, GIB));
    }

    #[test]
    fn card_pressure_has_hysteresis() {
        assert!(card_pressure(false, 1000, 800));
        assert!(card_pressure(true, 1000, 700));
        assert!(!card_pressure(true, 1000, 649));
        assert!(card_pressure(false, 0, 0));
    }

    #[test]
    fn the_card_store_keeps_twice_the_busiest_second_between_its_floor_and_its_most() {
        // Nothing taken: the floor.
        assert_eq!(card_keep(64, &[], 1024), 64);
        assert_eq!(card_keep(64, &[0, 0, 0], 1024), 64);
        // Twice the busiest of the seconds looked at.
        assert_eq!(card_keep(64, &[10, 200, 35], 1024), 400);
        // Never past the most kept, unless the floor asks for more.
        assert_eq!(card_keep(64, &[900], 1024), 1024);
        assert_eq!(card_keep(2048, &[900], 1024), 2048);
        assert_eq!(card_keep(0, &[usize::MAX], 1024), 1024);
    }

    #[test]
    fn a_copy_takes_the_first_class_it_fits_in() {
        assert_eq!(class_of(1), Some(0));
        assert_eq!(class_of(64 << 10), Some(0));
        assert_eq!(class_of((64 << 10) + 1), Some(1));
        assert_eq!(class_of(192 << 10), Some(2));
        assert_eq!(class_of(512 << 10), Some(3));
        assert_eq!(class_of(960 << 10), Some(4));
        assert_eq!(class_of(1 << 20), None);
    }

    #[test]
    fn the_refill_gives_back_only_what_was_taken_over_the_line() {
        const K: u64 = 1 << 10;
        // Under the line: all that is lacking.
        assert_eq!(refill_amount(10, 128, Room::Under, 0, u64::MAX, 128 * K), 118);
        assert_eq!(refill_amount(200, 128, Room::Under, 0, u64::MAX, 128 * K), 0);
        // Over it: what was taken since the last refill, no more than is lacking.
        assert_eq!(refill_amount(10, 128, Room::Over, 5, u64::MAX, 128 * K), 5);
        assert_eq!(refill_amount(10, 128, Room::Over, 0, u64::MAX, 128 * K), 0);
        assert_eq!(refill_amount(120, 128, Room::Over, 50, u64::MAX, 128 * K), 8);
        // Past the budget: none.
        assert_eq!(refill_amount(0, 128, Room::Full, 50, u64::MAX, 128 * K), 0);
        // Never past the cap.
        assert_eq!(refill_amount(0, 128, Room::Under, 0, 1024 * K, 256 * K), 4);
        assert_eq!(refill_amount(0, 128, Room::Under, 0, 100 * K, 256 * K), 0);
    }

    #[test]
    fn only_idle_pool_is_trimmed() {
        let pool = Mutex::new(vec![1, 2, 3]);
        trim_idle(&pool, 1);
        assert_eq!(*pool.lock().unwrap(), vec![1]);
        trim_idle(&pool, 0);
        assert!(pool.lock().unwrap().is_empty());
    }
}

#[cfg(test)]
mod card_tests {
    use super::*;

    #[test]
    fn card_if_ready_stays_inert_without_starting_ahead_thread() {
        if !CARD_WANTED.load(Ordering::Relaxed) {
            assert!(card_if_ready().is_none());
            assert!(!CARD_WANTED.load(Ordering::Relaxed));
        }
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn failed_refills_are_rate_limited_and_success_clears_the_gate() {
        let start = Instant::now();
        let mut gate = RetryGate::default();
        let mut calls = 0;
        // Deterministic virtual time; no sleeps or GPU needed.
        for ms in 0..1000 {
            let now = start + Duration::from_millis(ms);
            if gate.ready(true, now) {
                calls += 1;
                gate.completed(now, false);
            }
        }
        assert_eq!(calls, 20);
        let now = start + Duration::from_secs(1);
        assert!(gate.ready(true, now));
        gate.completed(now, true);
        assert!(gate.ready(true, now));
        assert!(!gate.ready(false, now));
    }

    #[test]
    fn failing_one_refill_lane_does_not_throttle_the_other() {
        let start = Instant::now();
        let mut shared = RetryGate::default();
        let mut card = RetryGate::default();
        shared.completed(start, false);
        let before = start + RETRY_DELAY - Duration::from_millis(1);
        assert!(!shared.ready(true, before));
        for _ in 0..400 {
            assert!(card.ready(true, before));
            card.completed(before, true);
        }
        assert!(shared.ready(true, start + RETRY_DELAY));
        card.completed(start + RETRY_DELAY, false);
        assert!(!card.ready(true, start + RETRY_DELAY));
        assert!(shared.ready(true, start + RETRY_DELAY));
    }
}
