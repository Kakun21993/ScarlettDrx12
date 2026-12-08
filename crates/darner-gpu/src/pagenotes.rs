//! Whether what Darner is told of writes to physical pages is complete
//! (`DARNER_PAGE_NOTES=check`; off by default, and anything else is off: a
//! hook then reads one cached switch and returns). Measurement only: nothing
//! is copied, skipped or ordered differently.
//!
//! A copy of title memory in a window the guards cannot watch is refreshed
//! whole at every look ([`crate::shadow`], `update_free`). Copying only the
//! pages that were written would be right if every write were noted. The
//! notes come from the places that learn of writes: guard faults, our own
//! copies into title memory, kernel writes, DirectStorage, new mappings and
//! landings from the card. Each notes the physical page (the section's
//! generation and the page's offset in it), so a write through any view
//! counts for all of them.
//!
//! The check: at each such refresh, the source bytes of every 64 KiB page are
//! hashed (read as the copy that follows reads them) and compared with what
//! the same copy saw of that page last time. A page whose bytes changed with
//! no note since is a miss: the notes were not complete. Counted in bytes,
//! once a second in the log.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::{Acquire, Relaxed, Release}};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const PAGE: usize = 64 << 10;

/// A physical page: its section's generation and its byte offset there.
pub(crate) type Page = (u64, u64);

/// Whether `DARNER_PAGE_NOTES=check`, read once.
#[inline]
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("DARNER_PAGE_NOTES").is_ok_and(|v| v.trim() == "check"))
}

/// Who told of a write.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Source {
    /// A write fault of the title's code opened a guarded block.
    Guard,
    /// Our own copy into title memory ([`crate::watch::wrote`]).
    Ours,
    /// The kernel is writing, or wrote, into title memory (file reads; also
    /// our copies, which announce themselves the same way).
    Kernel,
    /// DirectStorage finished a write.
    DirectStorage,
    /// A view was mapped: the pages it shows are new to its addresses.
    Remap,
    /// Dwords the card wrote were put back into title memory.
    Landed,
}

const SOURCES: [&str; 6] = ["guard", "ours", "kernel", "directstorage", "remap", "landed"];

/// What a look at one page of a refresh found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Class {
    /// This copy had not seen the page (or not the same part of it).
    First,
    /// Same bytes, no note since: skipping it would be right.
    Quiet,
    /// New bytes, noted since: copying it would be right.
    ChangedNoted,
    /// Same bytes, noted since: copying it would be wasted.
    NotedUnchanged,
    /// New bytes, no note since, though the page was noted before.
    MissBefore,
    /// New bytes, no note since, and the page never was noted.
    MissNever,
}

const CLASSES: usize = 6;
/// Bytes of the refreshes counted (`COUNTS`) beyond the classes: pages no
/// view shows.
const NOT_PHYSICAL: usize = CLASSES;

/// What a copy saw of a page last: its hash over the part it copies, that
/// part, and the note epoch before the bytes were read.
#[derive(Clone, Copy)]
struct Record {
    hash: u64,
    epoch: u64,
    window: (u32, u32),
}

#[derive(Default)]
struct State {
    epoch: u64,
    /// The epoch of the last note of each page.
    noted: HashMap<Page, u64>,
    /// The epoch of each source's last note of each page.
    by_source: HashMap<Page, [u64; 6]>,
    /// The sources that noted the page of the last look since its copy's look before (bits).
    mask: u8,
    /// The copy whose card writes were last landed on each page.
    landed_by: HashMap<Page, u64>,
    /// [`State::landed_by`] of the page of the last look.
    lander: Option<u64>,
    /// The address the last landing on each page was made at, and that of the last look's page.
    landed_at: HashMap<Page, usize>,
    lander_at: Option<usize>,
    /// By copy and page.
    seen: HashMap<(u64, Page), Record>,
    /// By the copy's address of the page: bytes missed, and the page.
    misses: HashMap<usize, (u64, Page)>,
    /// Bytes by (1 GiB range landed at, 1 GiB range refreshed at), for aliases.
    alias_pairs: HashMap<(usize, usize), u64>,
    /// Bytes looked at by 1 GiB range of the copy's address: all, changed with a note of the
    /// CPU's, changed with landings alone, noted and unchanged, quiet, missed.
    by_range: HashMap<usize, [u64; 6]>,
}

/// Records kept before the table is dropped and started again.
const SEEN_CAP: usize = 1 << 21;

impl State {
    /// As [`State::note`], remembering which source noted each page, and for a landing which
    /// copy `by` the card wrote.
    fn note_from(&mut self, source: Source, pages: impl IntoIterator<Item = Page>, by: Option<u64>) -> usize {
        let pages: Vec<Page> = pages.into_iter().collect();
        let n = self.note(pages.iter().copied());
        for page in pages {
            self.by_source.entry(page).or_default()[source as usize] = self.epoch;
            if let Some(by) = by {
                self.landed_by.insert(page, by);
            }
        }
        n
    }

    /// Notes `pages` written: one epoch for all.
    fn note(&mut self, pages: impl IntoIterator<Item = Page>) -> usize {
        self.epoch += 1;
        let epoch = self.epoch;
        let mut n = 0;
        for page in pages {
            self.noted.insert(page, epoch);
            n += 1;
        }
        EPOCH.store(epoch, Release);
        n
    }

    /// Classifies a look at `page` by `copy` that found `hash` over `window`
    /// of it, after the notes up to `before` had been made, and keeps it.
    fn observe(&mut self, copy: u64, page: Page, window: (u32, u32), before: u64, hash: u64) -> Class {
        if self.seen.len() >= SEEN_CAP {
            self.seen.clear();
        }
        let noted = self.noted.get(&page).copied();
        let was = self.seen.insert((copy, page), Record { hash, epoch: before, window });
        let since = was.map_or(u64::MAX, |w| w.epoch);
        self.mask = self.by_source.get(&page).map_or(0, |e| (0..6).filter(|&s| e[s] > since).fold(0, |m, s| m | 1 << s));
        self.lander = self.landed_by.get(&page).copied();
        self.lander_at = self.landed_at.get(&page).copied();
        classify(was, hash, window, noted)
    }
}

/// The class of a look: `was` what the copy saw before, `noted` the epoch of
/// the page's last note.
fn classify(was: Option<Record>, hash: u64, window: (u32, u32), noted: Option<u64>) -> Class {
    let Some(was) = was.filter(|w| w.window == window) else {
        return Class::First;
    };
    let changed = was.hash != hash;
    let since = noted.is_some_and(|e| e > was.epoch);
    match (changed, since) {
        (false, false) => Class::Quiet,
        (true, true) => Class::ChangedNoted,
        (false, true) => Class::NotedUnchanged,
        (true, false) if noted.is_some() => Class::MissBefore,
        (true, false) => Class::MissNever,
    }
}

/// A hash of `bytes`, fast and not for anything but comparing.
fn hash(bytes: &[u8]) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut lanes = [bytes.len() as u64, 1, 2, 3];
    let mut blocks = bytes.chunks_exact(32);
    for block in &mut blocks {
        for (lane, word) in lanes.iter_mut().zip(block.chunks_exact(8)) {
            let w = u64::from_le_bytes(word.try_into().unwrap_or([0; 8]));
            *lane = (lane.rotate_left(27) ^ w).wrapping_mul(K);
        }
    }
    let mut h = 0u64;
    for lane in lanes {
        h = (h.rotate_left(13) ^ lane).wrapping_mul(K);
    }
    for &b in blocks.remainder() {
        h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
    }
    h ^ (h >> 29)
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// The epoch of the last note: read before the bytes it is compared with.
static EPOCH: AtomicU64 = AtomicU64::new(0);

/// Bytes by [`Class`], then not physical.
static COUNTS: [AtomicU64; CLASSES + 1] = [const { AtomicU64::new(0) }; CLASSES + 1];
/// Pages noted, by [`Source`]; notes that could not be placed (the views
/// were being changed).
static NOTES: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
static UNPLACED: AtomicU64 = AtomicU64::new(0);
/// Bytes changed-and-noted [0] and noted-unchanged [1] by the sources that noted them since
/// the look before (a page counts under each), and [6] by the card's landings alone.
static BY_SOURCE: [[AtomicU64; 7]; 2] = [const { [const { AtomicU64::new(0) }; 7] }; 2];
/// Bytes changed-and-noted [0] and noted-unchanged [1] by a landing since the look before, by
/// whose card writes the last landing on the page was: the looking copy's own, another copy's,
/// not known.
static LANDED_FROM: [[AtomicU64; 4]; 2] = [const { [const { AtomicU64::new(0) }; 4] }; 2];

/// Bytes by caller of the refreshes (`check`), in the order unchanged-not-noted, first sight,
/// changed-noted, noted-unchanged.
type PerClass = [u64; 4];
static CALLERS: Mutex<Option<HashMap<&'static std::panic::Location<'static>, PerClass>>> = Mutex::new(None);

/// Title memory `[at, at + len)` was written by `source`. `wait` false: from
/// a fault handler, which does not wait for the views.
pub(crate) fn note(source: Source, at: usize, len: usize, wait: bool) {
    note_by(source, at, len, wait, None);
}

/// [`note`] of a landing: the card's writes of the copy `by` were put there.
pub(crate) fn note_landed(at: usize, len: usize, by: Option<u64>) {
    note_by(Source::Landed, at, len, false, by);
}

/// Whether writes are noted at all (the check is on). The hooks return at once when not.
#[inline]
pub(crate) fn taking() -> bool {
    on()
}

/// Passes the notes of `pages` on to the check's books (`DARNER_PAGE_NOTES=check`).
fn record(source: Source, pages: Vec<Page>, by: Option<u64>) {
    if on() {
        let n = state().note_from(source, pages.iter().copied(), by);
        NOTES[source as usize].fetch_add(n as u64, Relaxed);
    }
}

fn note_by(source: Source, at: usize, len: usize, wait: bool, by: Option<u64>) {
    if !taking() || len == 0 {
        return;
    }
    let Some(pages) = crate::inplace::physical_pages(at, len, wait) else {
        UNPLACED.fetch_add(1, Relaxed);
        return;
    };
    if by.is_some() && on() {
        // Where the landing was made: two copies of one address, or two addresses of one page.
        let first = at & !(PAGE - 1);
        let mut s = state();
        for (i, page) in pages.iter().enumerate() {
            if let Some(page) = page {
                s.landed_at.insert(*page, first + i * PAGE);
            }
        }
    }
    record(source, pages.into_iter().flatten().collect(), by);
}

/// As [`note`] for the blocks (of `size` bytes) numbered `blocks`, those in
/// one 64 KiB page noted once.
pub(crate) fn note_blocks(source: Source, blocks: &[usize], size: usize, wait: bool) {
    if !taking() || blocks.is_empty() {
        return;
    }
    let mut pages: Vec<usize> = blocks.iter().map(|b| (b * size) & !(PAGE - 1)).collect();
    pages.sort_unstable();
    pages.dedup();
    let mut placed = Vec::with_capacity(pages.len());
    for at in pages {
        match crate::inplace::physical_pages(at, PAGE, wait) {
            Some(found) => placed.extend(found.into_iter().flatten()),
            None => {
                UNPLACED.fetch_add(1, Relaxed);
            }
        }
    }
    record(source, placed, None);
}

/// `len` bytes of the physical pages of one section from `offset` on were
/// written.
pub(crate) fn note_section(source: Source, generation: u64, offset: u64, len: usize) {
    if !taking() || len == 0 {
        return;
    }
    record(source, (0..len.div_ceil(PAGE)).map(|k| (generation, offset + (k * PAGE) as u64)).collect(), None);
}

thread_local! {
    static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// One page of a look.
struct Look {
    page: Page,
    /// The copy's address of the page.
    at: usize,
    window: (u32, u32),
    hash: u64,
}

/// Before a whole refresh of title memory `[from, to)` by copy `copy`, in
/// a window the guards cannot watch: counts what a copy of the written pages
/// alone would have got wrong. Reads the bytes as the copy does
/// (`host::copy_mapped_now`: a source that is not there reads as that does),
/// into a buffer of the thread's, so nothing of the copy's is touched. `caller` is where the
/// refresh was asked for.
pub(crate) fn check(copy: u64, from: usize, to: usize, caller: &'static std::panic::Location<'static>) {
    if !on() || from >= to {
        return;
    }
    let before = EPOCH.load(Acquire);
    let Some(pages) = crate::inplace::physical_pages(from, to - from, true) else {
        return;
    };
    let first = from & !(PAGE - 1);
    let mut looks = Vec::with_capacity(pages.len());
    let mut not_physical = 0;
    SCRATCH.with(|scratch| {
        let mut scratch = scratch.borrow_mut();
        if scratch.len() < PAGE {
            scratch.resize(PAGE, 0);
        }
        for (i, page) in pages.into_iter().enumerate() {
            let at = first + i * PAGE;
            let (lo, hi) = (from.max(at), to.min(at + PAGE));
            let Some(page) = page else {
                not_physical += (hi - lo) as u64;
                continue;
            };
            crate::host::copy_mapped_now(scratch.as_mut_ptr(), lo as *const u8, hi - lo, false);
            looks.push(Look { page, at, window: ((lo - at) as u32, (hi - at) as u32), hash: hash(&scratch[..hi - lo]) });
        }
    });
    COUNTS[NOT_PHYSICAL].fetch_add(not_physical, Relaxed);
    let mut per: PerClass = [0; 4];
    let mut state = state();
    for look in looks {
        let bytes = u64::from(look.window.1 - look.window.0);
        let class = state.observe(copy, look.page, look.window, before, look.hash);
        COUNTS[class as usize].fetch_add(bytes, Relaxed);
        {
            let landed_only = state.mask == 1 << Source::Landed as u8;
            let kind = match class {
                Class::ChangedNoted if landed_only => Some(2),
                Class::ChangedNoted => Some(1),
                Class::NotedUnchanged => Some(3),
                Class::Quiet => Some(4),
                Class::MissBefore | Class::MissNever => Some(5),
                Class::First => None,
            };
            let range = state.by_range.entry(look.at >> 30 << 30).or_default();
            range[0] += bytes;
            if let Some(kind) = kind {
                range[kind] += bytes;
            }
        }
        match class {
            Class::Quiet => per[0] += bytes,
            Class::First => per[1] += bytes,
            Class::ChangedNoted => per[2] += bytes,
            Class::NotedUnchanged => per[3] += bytes,
            _ => {}
        }
        let row = match class { Class::ChangedNoted => Some(0), Class::NotedUnchanged => Some(1), _ => None };
        if let Some(row) = row {
            let mask = state.mask;
            (0..6).filter(|s| mask & (1 << s) != 0).for_each(|s| { BY_SOURCE[row][s].fetch_add(bytes, Relaxed); });
            if mask == 1 << Source::Landed as u8 {
                BY_SOURCE[row][6].fetch_add(bytes, Relaxed);
            }
            if mask & (1 << Source::Landed as u8) != 0 {
                let whose = match state.lander {
                    Some(by) if by == copy => 0,
                    Some(_) if state.lander_at == Some(look.at) => 1,
                    Some(_) => 3,
                    None => 2,
                };
                if let (3, Some(landed)) = (whose, state.lander_at) {
                    *state.alias_pairs.entry((landed >> 30 << 30, look.at >> 30 << 30)).or_default() += bytes;
                }
                LANDED_FROM[row][whose].fetch_add(bytes, Relaxed);
            }
        }
        if matches!(class, Class::MissBefore | Class::MissNever) {
            state.misses.entry(look.at).or_insert((0, look.page)).0 += bytes;
        }
    }
    drop(state);
    let mut callers = CALLERS.lock().unwrap_or_else(|e| e.into_inner());
    let total = callers.get_or_insert_with(HashMap::new).entry(caller).or_default();
    total.iter_mut().zip(per).for_each(|(t, p)| *t += p);
}

/// One row of [`BY_SOURCE`] in MB per frame, named.
fn by_source(row: usize, frames: f64) -> String {
    let names = SOURCES.iter().copied().chain(["landed alone"]);
    names.zip(&BY_SOURCE[row]).map(|(n, c)| format!("{n} {:.2}", c.swap(0, Relaxed) as f64 / frames / f64::from(1 << 20))).collect::<Vec<_>>().join(", ")
}

/// One row of [`LANDED_FROM`] in MB per frame.
fn landed_from(row: usize, frames: f64) -> String {
    let mb = |c: &AtomicU64| c.swap(0, Relaxed) as f64 / frames / f64::from(1 << 20);
    let [same, other, unknown, alias] = &LANDED_FROM[row];
    format!(
        "same {:.2}, other at the same address {:.2}, other at another address of the page {:.2}, unknown {:.2}",
        mb(same),
        mb(other),
        mb(alias),
        mb(unknown)
    )
}

/// Called once a second: the log line, and every 10 s the addresses that
/// missed most and the callers of the refreshes that found most unchanged.
pub(crate) fn tick() {
    // The frame and the time of the last list of misses, and the frame of that list.
    static LAST: Mutex<Option<(u64, Instant, u64)>> = Mutex::new(None);
    if !on() {
        return;
    }
    let frame = crate::frame::current();
    if crate::world_since().is_none() {
        // (Loading is not what is measured.)
        COUNTS.iter().chain(&NOTES).chain(BY_SOURCE.iter().flatten()).chain(LANDED_FROM.iter().flatten()).for_each(|c| c.store(0, Relaxed));
        UNPLACED.store(0, Relaxed);
        state().misses.clear();
        CALLERS.lock().unwrap_or_else(|e| e.into_inner()).take();
        return;
    }
    let now = Instant::now();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let (since, top, listed) = last.get_or_insert((frame, now, frame));
    let frames = frame.saturating_sub(*since).max(1) as f64;
    *since = frame;
    let mb = |class: usize| COUNTS[class].swap(0, Relaxed) as f64 / frames / f64::from(1 << 20);
    let bytes: Vec<f64> = (0..=CLASSES).map(mb).collect();
    let &[first, quiet, changed, over, before, never, physical] = bytes.as_slice() else { return };
    let notes: Vec<String> = NOTES.iter().map(|n| format!("{:.0}", n.swap(0, Relaxed) as f64 / frames)).collect();
    tracing::info!(
        copied = format_args!("{:.2}", first + quiet + changed + over + before + never + physical),
        unchanged_not_noted = format_args!("{quiet:.2}"),
        changed_noted = format_args!("{changed:.2}"),
        noted_unchanged = format_args!("{over:.2}"),
        first_sight = format_args!("{first:.2}"),
        not_physical = format_args!("{physical:.2}"),
        misses = format_args!("{:.3} ({before:.3} noted before, {never:.3} never noted)", before + never),
        notes_per_frame = format_args!("{} [{}]", notes.join(", "), SOURCES.join(", ")),
        unplaced = UNPLACED.swap(0, Relaxed),
        changed_noted_by = format_args!("{}", by_source(0, frames)),
        noted_unchanged_by = format_args!("{}", by_source(1, frames)),
        landed_from = format_args!("{}", landed_from(0, frames)),
        landed_from_unchanged = format_args!("{}", landed_from(1, frames)),
        "page notes (DARNER_PAGE_NOTES=check), MB per frame of unwatched shadow refreshes"
    );
    if now.duration_since(*top) >= Duration::from_secs(10) {
        *top = now;
        let listed_frames = frame.saturating_sub(*listed).max(1) as f64;
        *listed = frame;
        let mut callers: Vec<_> = CALLERS.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default().into_iter().collect();
        callers.sort_unstable_by_key(|&(at, bytes)| (std::cmp::Reverse(bytes[0]), at.line()));
        for (at, bytes) in callers.into_iter().take(6) {
            let mb = |class: usize| format!("{:.2}", bytes[class] as f64 / listed_frames / f64::from(1 << 20));
            tracing::info!(
                caller = format_args!("{}:{}", at.file(), at.line()),
                unchanged_not_noted = mb(0),
                first_sight = mb(1),
                changed_noted = mb(2),
                noted_unchanged = mb(3),
                "page notes: callers of refreshes with most unchanged-not-noted (MB per frame, since the last list)"
            );
        }
        let mut misses: Vec<(usize, (u64, Page))> = std::mem::take(&mut state().misses).into_iter().collect();
        misses.sort_unstable_by_key(|&(at, (bytes, _))| (std::cmp::Reverse(bytes), at));
        for (at, (bytes, (generation, offset))) in misses.into_iter().take(8) {
            tracing::info!(
                at = format_args!("{at:#x}"),
                physical = format_args!("section generation {generation} page {}", offset / PAGE as u64),
                missed_kb = bytes / 1024,
                "page notes: most missed (since the last list)"
            );
        }
        // The address ranges (1 GiB) of landings refreshed again at another address of the page.
        let mut ranges: Vec<(usize, [u64; 6])> = std::mem::take(&mut state().by_range).into_iter().collect();
        ranges.sort_unstable_by_key(|&(at, b)| (std::cmp::Reverse(b[0]), at));
        for (at, b) in ranges.into_iter().take(8) {
            tracing::info!(
                range_gib = format_args!("{at:#x}"),
                looked_kb = b[0] / 1024,
                changed_cpu_kb = b[1] / 1024,
                changed_landed_kb = b[2] / 1024,
                noted_unchanged_kb = b[3] / 1024,
                quiet_kb = b[4] / 1024,
                missed_kb = b[5] / 1024,
                "page notes: refreshes by address range (since the last list)"
            );
        }
        let mut pairs: Vec<((usize, usize), u64)> = std::mem::take(&mut state().alias_pairs).into_iter().collect();
        pairs.sort_unstable_by_key(|&(pair, bytes)| (std::cmp::Reverse(bytes), pair));
        for ((landed, refreshed), bytes) in pairs.into_iter().take(6) {
            tracing::info!(
                landed_at_gib = format_args!("{landed:#x}"),
                refreshed_at_gib = format_args!("{refreshed:#x}"),
                kb = bytes / 1024,
                "page notes: landings refreshed again through another address (since the last list)"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: (u32, u32) = (0, 4096);

    fn rec(hash: u64, epoch: u64) -> Option<Record> {
        Some(Record { hash, epoch, window: W })
    }

    #[test]
    fn a_look_is_classified_by_bytes_and_notes() {
        // No record, or another part of the page: first sight.
        assert_eq!(classify(None, 1, W, None), Class::First);
        assert_eq!(classify(rec(1, 5), 1, (0, 8192), Some(9)), Class::First);
        // Same bytes: quiet unless a note came after the record's epoch.
        assert_eq!(classify(rec(1, 5), 1, W, None), Class::Quiet);
        assert_eq!(classify(rec(1, 5), 1, W, Some(5)), Class::Quiet);
        assert_eq!(classify(rec(1, 5), 1, W, Some(6)), Class::NotedUnchanged);
        // New bytes: right with a note since, a miss without.
        assert_eq!(classify(rec(1, 5), 2, W, Some(6)), Class::ChangedNoted);
        assert_eq!(classify(rec(1, 5), 2, W, Some(3)), Class::MissBefore);
        assert_eq!(classify(rec(1, 5), 2, W, Some(5)), Class::MissBefore);
        assert_eq!(classify(rec(1, 5), 2, W, None), Class::MissNever);
    }

    #[test]
    fn notes_advance_one_epoch_each_and_name_the_page() {
        let mut s = State::default();
        assert_eq!(s.note([(1, 0), (1, PAGE as u64)]), 2);
        assert_eq!(s.epoch, 1);
        assert_eq!(s.note([(1, 0)]), 1);
        assert_eq!(s.noted[&(1, 0)], 2);
        assert_eq!(s.noted[&(1, PAGE as u64)], 1);
        assert_eq!(s.note([]), 0);
        assert_eq!(s.epoch, 3);
    }

    #[test]
    fn a_page_is_followed_across_looks() {
        let mut s = State::default();
        let page = (7, 0);
        // First sight, then quiet.
        assert_eq!(s.observe(1, page, W, s.epoch, 10), Class::First);
        assert_eq!(s.observe(1, page, W, s.epoch, 10), Class::Quiet);
        // Another copy of the same page has its own record.
        assert_eq!(s.observe(2, page, W, s.epoch, 99), Class::First);
        // A note, then new bytes: noted; the next look is quiet again.
        s.note([page]);
        assert_eq!(s.observe(1, page, W, s.epoch, 11), Class::ChangedNoted);
        assert_eq!(s.observe(1, page, W, s.epoch, 11), Class::Quiet);
        // New bytes with no note since: a miss, noted before.
        assert_eq!(s.observe(1, page, W, s.epoch, 12), Class::MissBefore);
        // A page never noted.
        let other = (7, PAGE as u64);
        assert_eq!(s.observe(1, other, W, s.epoch, 1), Class::First);
        assert_eq!(s.observe(1, other, W, s.epoch, 2), Class::MissNever);
        // A note that came between the epoch read and the bytes counts as since.
        let before = s.epoch;
        s.note([other]);
        assert_eq!(s.observe(1, other, W, before, 2), Class::NotedUnchanged);
        assert_eq!(s.observe(1, other, W, s.epoch, 2), Class::NotedUnchanged);
        assert_eq!(s.observe(1, other, W, s.epoch, 2), Class::Quiet);
    }

    #[test]
    fn a_landing_names_the_copy_whose_writes_it_was() {
        let mut s = State::default();
        let page = (3, 0);
        s.observe(1, page, W, s.epoch, 1);
        assert_eq!(s.lander, None);
        s.note_from(Source::Landed, [page], Some(9));
        s.observe(1, page, W, s.epoch, 2);
        assert_eq!(s.lander, Some(9));
        assert_eq!(s.mask, 1 << Source::Landed as u8);
        // The last landing wins; other sources leave it.
        s.note_from(Source::Landed, [page], Some(1));
        s.note_from(Source::Guard, [page], None);
        s.observe(1, page, W, s.epoch, 3);
        assert_eq!(s.lander, Some(1));
    }

    #[test]
    fn the_hash_sees_every_byte_and_the_length() {
        let a = vec![0u8; PAGE];
        let base = hash(&a);
        assert_eq!(base, hash(&vec![0u8; PAGE]));
        for at in [0, 7, 8, 31, 32, 4095, PAGE - 33, PAGE - 1] {
            let mut b = a.clone();
            b[at] = 1;
            assert_ne!(hash(&b), base, "byte {at}");
        }
        assert_ne!(hash(&a[..PAGE - 1]), base);
        assert_ne!(hash(&[]), hash(&[0]));
        // A swap of two words changes it.
        let mut c = a.clone();
        c[0] = 1;
        let mut d = a;
        d[8] = 1;
        assert_ne!(hash(&c), hash(&d));
    }
}
