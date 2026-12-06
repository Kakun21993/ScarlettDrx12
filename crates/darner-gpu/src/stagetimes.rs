//! Which stage makes streamed textures arrive late (`DARNER_STREAM_STAGES=1`;
//! off by default, read once; a measurement, it changes nothing).
//!
//! Why: textures load late while driving (the user's drive of 2026-12-06),
//! and the stages from the title's streaming request to the texture's first
//! use on the card were measured in part only: the streaming log has each
//! request's queue wait and run, the benchmark record the texture queue's
//! state. Three stages had nothing:
//!
//! 1. In the streaming workers (`darner-hle`'s `dstorage`), the decode apart
//!    from the landing (the write into the title's memory, with the guards'
//!    opening and the notices after it), by kind: BCPack (zlib first or
//!    not), zlib, raw. Decode is the time inside the destination's fill
//!    (and the inflate ahead of a zlib+BCPack unpack); for a raw request
//!    the fill is the read into the destination, so its "decode" is that
//!    read. Landing is the rest of the destination's time. Plus the longest
//!    wait from the title's enqueue to a worker's start.
//! 2. The title's own time (and the texture pass's): when a slot of a
//!    texture picked by index is served the first time (not looked at
//!    before, nothing of it uploaded in part before), the time since a
//!    streaming request last wrote its memory. Marks: one time stamp (ms,
//!    32 bits) per 64 KiB of memory a request wrote (`watch::stream_written`,
//!    every view of the bytes), in a table of 2^20 entries (8 MiB, made at
//!    the first mark; [`MARK_PROBES`] places a mark may take, else it
//!    takes the first, so an old mark can be lost and the slot counted as
//!    "no stream write on record"). A slot's time is that of the newest
//!    mark over its memory.
//! 3. The upload: from the pass's hand-off of a texture's upload to the
//!    copy having run on the card (the submission that carried the list
//!    finished: `host`'s `FINISHED`; an upload ahead, `DARNER_UPLOAD_AHEAD`:
//!    its copy queue's fence), and the bytes handed off and not run yet,
//!    sampled once a frame (the title's Present).
//!
//! Every 5 s (at the title's Present) one line, `stream stages
//! (DARNER_STREAM_STAGES):`, and the same figures as the last columns of
//! the benchmark record (`crate::bench`, `stage_*`; filled on the row after
//! each line, empty on the others). After it, how long texture slots showed
//! a stand-in and for what ([`standwait`]: two lines).
//!
//! Cost: with the switch off a relaxed load of a `OnceLock` and a branch at
//! each place; nothing is timed or kept. With it on: atomics only on the
//! workers' and the pass's paths (no lock is taken on a per-draw path); the
//! time samples go into fixed arrays ([`Samples`]: 16 shards of 1,024, a
//! thread writing to its own shard), read at the 5-second line. The upload
//! times wait in a list under a lock taken once per upload at the
//! submission that carries it and once per finished submission.

// The callers are the host's, which other platforms lack.
#![cfg_attr(not(windows), allow(dead_code))]

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

pub(crate) mod standwait;

/// Whether it is on (`DARNER_STREAM_STAGES=1`; read once).
#[inline]
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_STREAM_STAGES").is_some_and(|v| v == "1"))
}

/// The clock of the marks and the line: from the first use.
fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

fn now_ms() -> u32 {
    epoch().elapsed().as_millis() as u32
}

// --- 1: the streaming workers -------------------------------------------

/// A request's kind: BCPack (with zlib first or not), zlib, raw.
pub const BCPACK: usize = 0;
pub const ZLIB: usize = 1;
pub const RAW: usize = 2;
const KINDS: usize = 3;
const KIND_NAMES: [&str; KINDS] = ["bcpack", "zlib", "raw"];

/// The kind of a request with these options.
pub fn kind(bcpack: bool, zlib: bool) -> usize {
    match (bcpack, zlib) {
        (true, _) => BCPACK,
        (false, true) => ZLIB,
        (false, false) => RAW,
    }
}

/// Per kind: requests, bytes out, decode ns, landing ns.
struct KindSums([[AtomicU64; 4]; KINDS]);

impl KindSums {
    const fn new() -> KindSums {
        KindSums([const { [const { AtomicU64::new(0) }; 4] }; KINDS])
    }

    fn add(&self, kind: usize, bytes: u64, decode_ns: u64, land_ns: u64) {
        let s = &self.0[kind.min(KINDS - 1)];
        s[0].fetch_add(1, Relaxed);
        s[1].fetch_add(bytes, Relaxed);
        s[2].fetch_add(decode_ns, Relaxed);
        s[3].fetch_add(land_ns, Relaxed);
    }

    fn take(&self) -> [[u64; 4]; KINDS] {
        self.0.each_ref().map(|s| s.each_ref().map(|a| a.swap(0, Relaxed)))
    }
}

static BY_KIND: KindSums = KindSums::new();
/// The longest wait from enqueue to a worker's start in the period, µs.
static WAIT_MOST_US: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// This worker's request so far: decode ns, landing ns.
    static WORKER: [Cell<u64>; 2] = const { [Cell::new(0), Cell::new(0)] };
}

fn worker_add(which: usize, ns: u64) {
    WORKER.with(|w| w[which].set(w[which].get() + ns));
}

fn worker_get(which: usize) -> u64 {
    WORKER.with(|w| w[which].get())
}

/// A request a worker runs ([`request`]).
pub struct Request(());

/// A worker starts a request enqueued at `enqueued` (`None`: not known) at
/// `started`; `None` with the switch off.
pub fn request(enqueued: Option<Instant>, started: Instant) -> Option<Request> {
    if !on() {
        return None;
    }
    WORKER.with(|w| w.iter().for_each(|c| c.set(0)));
    if let Some(enqueued) = enqueued {
        let us = started.saturating_duration_since(enqueued).as_micros() as u64;
        WAIT_MOST_US.fetch_max(us, Relaxed);
    }
    Some(Request(()))
}

impl Request {
    /// The request ended; counted if it went through (`bytes` out).
    pub fn end(self, kind: usize, bytes: u64, ok: bool) {
        if ok {
            BY_KIND.add(kind, bytes, worker_get(0), worker_get(1));
        }
    }
}

/// Times what it lives for as decode (`None` with the switch off).
pub struct Decoding(Instant);

pub fn decoding() -> Option<Decoding> {
    on().then(|| Decoding(Instant::now()))
}

impl Drop for Decoding {
    fn drop(&mut self) {
        worker_add(0, self.0.elapsed().as_nanos() as u64);
    }
}

/// `fill`, each call timed as decode with the switch on.
pub fn timed_fill<E>(
    mut fill: impl FnMut(&mut [u8]) -> Result<usize, E>,
) -> impl FnMut(&mut [u8]) -> Result<usize, E> {
    move |out| {
        let _decoding = decoding();
        fill(out)
    }
}

/// Times what it lives for, less the decode inside it, as landing (`None`
/// with the switch off).
pub struct Landing(Instant, u64);

pub fn landing() -> Option<Landing> {
    on().then(|| Landing(Instant::now(), worker_get(0)))
}

impl Drop for Landing {
    fn drop(&mut self) {
        let all = self.0.elapsed().as_nanos() as u64;
        let decoded = worker_get(0).saturating_sub(self.1);
        worker_add(1, all.saturating_sub(decoded));
    }
}

// --- time samples ---------------------------------------------------------

const SHARDS: usize = 16;
const PER_SHARD: usize = 1024;

struct Shard {
    n: AtomicU32,
    at: [AtomicU32; PER_SHARD],
}

/// Time samples (µs), a fixed array per shard; a thread writes to its own
/// shard ([`shard`]). Past [`PER_SHARD`] in a period a sample is counted
/// (and its time in the longest) but not kept. A sample written while the
/// line reads its shard may be lost.
struct Samples {
    shards: OnceLock<Box<[Shard]>>,
    most: AtomicU64,
}

/// What [`Samples::take`] gives: count, median, 90th percentile, longest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Spread {
    n: u64,
    p50: u64,
    p90: u64,
    most: u64,
}

/// The spread of `count` samples of which `kept` were kept (sorted here),
/// the longest `most`: percentiles by nearest rank of the kept ones.
fn spread(count: u64, kept: &mut [u32], most: u64) -> Spread {
    kept.sort_unstable();
    let rank = |q: u64| {
        if kept.is_empty() {
            return 0;
        }
        let i = (kept.len() as u64 * q).div_ceil(100).max(1) - 1;
        u64::from(kept[i as usize])
    };
    Spread { n: count, p50: rank(50), p90: rank(90), most: most.max(kept.last().map_or(0, |&v| u64::from(v))) }
}

fn shard() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static SHARD: Cell<usize> = const { Cell::new(usize::MAX) };
    }
    SHARD.with(|s| {
        if s.get() == usize::MAX {
            s.set(NEXT.fetch_add(1, Relaxed) % SHARDS);
        }
        s.get()
    })
}

impl Samples {
    const fn new() -> Samples {
        Samples { shards: OnceLock::new(), most: AtomicU64::new(0) }
    }

    fn shards(&self) -> &[Shard] {
        self.shards.get_or_init(|| {
            (0..SHARDS)
                .map(|_| Shard { n: AtomicU32::new(0), at: [const { AtomicU32::new(0) }; PER_SHARD] })
                .collect()
        })
    }

    fn put(&self, us: u64) {
        let shard = &self.shards()[shard()];
        let i = shard.n.fetch_add(1, Relaxed) as usize;
        if i < PER_SHARD {
            shard.at[i].store(us.min(u64::from(u32::MAX)) as u32, Relaxed);
        }
        self.most.fetch_max(us, Relaxed);
    }

    fn take(&self) -> Spread {
        let mut kept = Vec::new();
        let mut count = 0;
        for shard in self.shards() {
            let n = shard.n.swap(0, Relaxed) as usize;
            count += n as u64;
            kept.extend(shard.at[..n.min(PER_SHARD)].iter().map(|a| a.load(Relaxed)));
        }
        spread(count, &mut kept, self.most.swap(0, Relaxed))
    }
}

// --- 2: the title's time to the first serve -------------------------------

/// Bytes a mark stands for.
const GRANULE_SHIFT: u32 = 16;
const MARK_BITS: u32 = 20;
/// Places a mark may take before it takes its first.
const MARK_PROBES: usize = 16;

/// Per 64 KiB written: (granule + 1) << 32 | ms ([`epoch`]); 0 empty.
static MARKS: OnceLock<Box<[AtomicU64]>> = OnceLock::new();
static GAME: Samples = Samples::new();
/// Slots served the first time with no streaming write on record.
static UNMARKED: AtomicU64 = AtomicU64::new(0);

fn marks() -> &'static [AtomicU64] {
    MARKS.get_or_init(|| (0..1usize << MARK_BITS).map(|_| AtomicU64::new(0)).collect())
}

fn home(key: u64) -> usize {
    (key.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - MARK_BITS)) as usize
}

fn granules(at: usize, len: usize) -> std::ops::Range<u64> {
    let first = (at >> GRANULE_SHIFT) as u64;
    let end = (at.saturating_add(len.max(1)).div_ceil(1 << GRANULE_SHIFT)) as u64;
    first..end
}

/// A streaming request wrote `[at, at + len)` (a view of it).
pub(crate) fn stream_written(at: usize, len: usize) {
    if !on() || len == 0 {
        return;
    }
    let (marks, ms) = (marks(), u64::from(now_ms()));
    for g in granules(at, len) {
        let key = (g + 1) & 0xffff_ffff;
        if key == 0 {
            continue;
        }
        let mark = key << 32 | ms;
        let first = home(key);
        let mut put = false;
        for p in 0..MARK_PROBES {
            let slot = &marks[(first + p) & ((1 << MARK_BITS) - 1)];
            let held = slot.load(Relaxed);
            let ours = held >> 32 == key
                || held == 0
                    && match slot.compare_exchange(0, mark, Relaxed, Relaxed) {
                        Ok(_) => true,
                        // Taken meanwhile: by this granule's mark, or another's.
                        Err(now) => now >> 32 == key,
                    };
            if ours {
                slot.store(mark, Relaxed);
                put = true;
                break;
            }
        }
        if !put {
            marks[first].store(mark, Relaxed);
        }
    }
}

/// The newest mark over `[at, at + len)`, ms.
fn newest_mark(at: u64, len: u64) -> Option<u32> {
    let marks = MARKS.get()?;
    let mut newest = None;
    for g in granules(at as usize, len as usize) {
        let key = (g + 1) & 0xffff_ffff;
        let first = home(key);
        for p in 0..MARK_PROBES {
            let held = marks[(first + p) & ((1 << MARK_BITS) - 1)].load(Relaxed);
            if held == 0 {
                break;
            }
            if held >> 32 == key {
                newest = newest.max(Some(held as u32));
                break;
            }
        }
    }
    newest
}

/// A slot of a texture picked by index is served the first time; its
/// memory `memory` (address, bytes; `None`: not known).
pub(crate) fn served(memory: Option<(u64, u64)>) {
    match memory.and_then(|(at, len)| newest_mark(at, len)) {
        Some(ms) => GAME.put(u64::from(now_ms().saturating_sub(ms)) * 1000),
        None => {
            UNMARKED.fetch_add(1, Relaxed);
        }
    }
}

// --- 3: the upload ----------------------------------------------------------

static UPLOAD: Samples = Samples::new();
/// Bytes handed off and not run yet; the most a frame saw in the period.
static BACKLOG: AtomicU64 = AtomicU64::new(0);
static BACKLOG_MOST: AtomicU64 = AtomicU64::new(0);
/// Uploads carried by a submission: hand-off, bytes, the submission.
static CARRIED: Mutex<Vec<(Instant, u64, u64)>> = Mutex::new(Vec::new());

/// An upload the pass recorded into a list ([`handed`]): carried by the
/// submission that runs the list's host steps ([`Handed::carry`]). Dropped
/// uncarried (the list never sent), its bytes leave the backlog.
pub(crate) struct Handed {
    at: Instant,
    bytes: u64,
    carried: AtomicBool,
}

/// The pass hands off an upload of `bytes`; `None` with the switch off.
pub(crate) fn handed(bytes: u64) -> Option<Handed> {
    if !on() {
        return None;
    }
    BACKLOG.fetch_add(bytes, Relaxed);
    Some(Handed { at: Instant::now(), bytes, carried: AtomicBool::new(false) })
}

impl Handed {
    /// Submission `submission` carries it (once; a list's steps run again
    /// add nothing).
    pub(crate) fn carry(&self, submission: u64) {
        if !self.carried.swap(true, Relaxed) {
            CARRIED.lock().unwrap_or_else(|e| e.into_inner()).push((self.at, self.bytes, submission));
        }
    }
}

impl Drop for Handed {
    fn drop(&mut self) {
        if !*self.carried.get_mut() {
            BACKLOG.fetch_sub(self.bytes, Relaxed);
        }
    }
}

/// Every submission up to `last` has finished on the card.
pub(crate) fn finished(last: u64) {
    if !on() {
        return;
    }
    let mut carried = CARRIED.lock().unwrap_or_else(|e| e.into_inner());
    carried.retain(|&(at, bytes, submission)| {
        if submission > last {
            return true;
        }
        UPLOAD.put(at.elapsed().as_micros() as u64);
        BACKLOG.fetch_sub(bytes, Relaxed);
        false
    });
}

/// An upload ahead of the lists of `bytes` was handed to its copy queue.
pub(crate) fn ahead_handed(bytes: u64) {
    if on() {
        BACKLOG.fetch_add(bytes, Relaxed);
    }
}

/// That upload's copy has run, handed off at `at`.
pub(crate) fn ahead_ran(at: Instant, bytes: u64) {
    if on() {
        UPLOAD.put(at.elapsed().as_micros() as u64);
        BACKLOG.fetch_sub(bytes, Relaxed);
    }
}

// --- the line and the columns -----------------------------------------------

/// The figures of a period.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Summary {
    /// Per kind: requests, bytes, decode ns, landing ns.
    kinds: [[u64; 4]; KINDS],
    wait_most_us: u64,
    game: Spread,
    unmarked: u64,
    upload: Spread,
    backlog_most: u64,
}

/// Columns of the benchmark record ([`taken`]), in this order.
pub(crate) const COLUMNS: usize = 23;

impl Summary {
    /// As the record's columns: counts, bytes, µs.
    fn columns(&self) -> [u64; COLUMNS] {
        let mut out = [0; COLUMNS];
        for (k, s) in self.kinds.iter().enumerate() {
            out[k * 4..k * 4 + 4].copy_from_slice(&[s[0], s[1], s[2] / 1000, s[3] / 1000]);
        }
        out[12] = self.wait_most_us;
        let g = &self.game;
        out[13..18].copy_from_slice(&[g.n, g.p50, g.p90, g.most, self.unmarked]);
        let u = &self.upload;
        out[18..23].copy_from_slice(&[u.n, u.p50, u.p90, u.most, self.backlog_most]);
        out
    }

    fn line(&self, secs: f64) -> String {
        use std::fmt::Write as _;
        let ms = |us: u64| us as f64 / 1e3;
        let mut s = format!("stream stages (DARNER_STREAM_STAGES): last {secs:.1} s; requests");
        for (k, v) in self.kinds.iter().enumerate() {
            let (mb, decode_ms) = (v[1] as f64 / 1e6, v[2] as f64 / 1e6);
            let rate = if decode_ms > 0.0 { mb / (decode_ms / 1e3) } else { 0.0 };
            let _ = write!(
                s,
                " {} {}, {mb:.1} MB, decode {decode_ms:.1} ms, landing {:.1} ms, {rate:.1} MB/s a worker;",
                KIND_NAMES[k],
                v[0],
                v[3] as f64 / 1e6
            );
        }
        let (g, u) = (&self.game, &self.upload);
        let _ = write!(
            s,
            " longest queue wait {:.1} ms; first served textures {}, since their last stream write median {:.1} ms, \
             p90 {:.1}, longest {:.1}, {} with no stream write on record; uploads run {}, from hand-off median {:.1} ms, \
             p90 {:.1}, longest {:.1}, largest backlog {:.1} MB",
            ms(self.wait_most_us),
            g.n,
            ms(g.p50),
            ms(g.p90),
            ms(g.most),
            self.unmarked,
            u.n,
            ms(u.p50),
            ms(u.p90),
            ms(u.most),
            self.backlog_most as f64 / 1e6
        );
        s
    }
}

/// The last period's columns, until the record takes them.
static FRESH: Mutex<Option<[u64; COLUMNS]>> = Mutex::new(None);
/// When the period began, µs of [`epoch`] plus one (0: not yet).
static SINCE_US: AtomicU64 = AtomicU64::new(0);

/// Once a frame (the title's Present): samples the backlog; every 5 s the line.
pub(crate) fn frame() {
    if !on() {
        return;
    }
    BACKLOG_MOST.fetch_max(BACKLOG.load(Relaxed), Relaxed);
    let now = epoch().elapsed().as_micros() as u64 + 1;
    let since = SINCE_US.load(Relaxed);
    if since == 0 {
        SINCE_US.store(now, Relaxed);
        return;
    }
    if now - since < 5_000_000 || SINCE_US.compare_exchange(since, now, Relaxed, Relaxed).is_err() {
        return;
    }
    let summary = Summary {
        kinds: BY_KIND.take(),
        wait_most_us: WAIT_MOST_US.swap(0, Relaxed),
        game: GAME.take(),
        unmarked: UNMARKED.swap(0, Relaxed),
        upload: UPLOAD.take(),
        backlog_most: BACKLOG_MOST.swap(0, Relaxed),
    };
    tracing::info!("{}", summary.line((now - since) as f64 / 1e6));
    standwait::line((now - since) as f64 / 1e6);
    *FRESH.lock().unwrap_or_else(|e| e.into_inner()) = Some(summary.columns());
}

/// The columns of the line printed since the last call, once.
pub(crate) fn taken() -> Option<[u64; COLUMNS]> {
    if !on() {
        return None;
    }
    FRESH.lock().unwrap_or_else(|e| e.into_inner()).take()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spread_of_a_fixed_sample_is_by_nearest_rank() {
        let mut kept: Vec<u32> = (1..=10).rev().map(|v| v * 100).collect();
        let s = spread(10, &mut kept, 1000);
        assert_eq!(s, Spread { n: 10, p50: 500, p90: 900, most: 1000 });
        // Counted past what was kept: the count and the longest stay.
        let mut kept = vec![30, 10, 20];
        assert_eq!(spread(5, &mut kept, 70), Spread { n: 5, p50: 20, p90: 30, most: 70 });
        // One sample; none.
        assert_eq!(spread(1, &mut [7], 7), Spread { n: 1, p50: 7, p90: 7, most: 7 });
        assert_eq!(spread(0, &mut [], 0), Spread::default());
    }

    #[test]
    fn samples_kept_in_shards_give_their_spread_and_start_again() {
        let samples = Samples::new();
        for us in [5, 1, 4, 2, 3] {
            samples.put(us);
        }
        assert_eq!(samples.take(), Spread { n: 5, p50: 3, p90: 5, most: 5 });
        assert_eq!(samples.take(), Spread::default());
    }

    #[test]
    fn sums_are_kept_by_kind_and_taken_once() {
        assert_eq!(kind(true, true), BCPACK);
        assert_eq!(kind(true, false), BCPACK);
        assert_eq!(kind(false, true), ZLIB);
        assert_eq!(kind(false, false), RAW);
        let sums = KindSums::new();
        sums.add(BCPACK, 1000, 50, 5);
        sums.add(BCPACK, 3000, 150, 15);
        sums.add(RAW, 64, 7, 1);
        let taken = sums.take();
        assert_eq!(taken[BCPACK], [2, 4000, 200, 20]);
        assert_eq!(taken[ZLIB], [0; 4]);
        assert_eq!(taken[RAW], [1, 64, 7, 1]);
        assert_eq!(sums.take(), [[0; 4]; KINDS]);
    }

    #[test]
    fn the_columns_follow_the_line_order() {
        let summary = Summary {
            kinds: [[2, 4000, 2_000_000, 3_000], [1, 10, 5_000, 0], [0; 4]],
            wait_most_us: 9,
            game: Spread { n: 3, p50: 10, p90: 20, most: 30 },
            unmarked: 4,
            upload: Spread { n: 5, p50: 1, p90: 2, most: 3 },
            backlog_most: 77,
        };
        assert_eq!(
            summary.columns(),
            [2, 4000, 2000, 3, 1, 10, 5, 0, 0, 0, 0, 0, 9, 3, 10, 20, 30, 4, 5, 1, 2, 3, 77]
        );
        let line = summary.line(5.0);
        assert!(line.starts_with("stream stages (DARNER_STREAM_STAGES): last 5.0 s; requests bcpack 2, 0.0 MB, decode 2.0 ms"), "{line}");
        assert!(line.ends_with("largest backlog 0.0 MB"), "{line}");
    }
}
