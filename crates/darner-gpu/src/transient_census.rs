//! `DARNER_TRANSIENT_CENSUS=1` (off by default): a census of the title's
//! transient pool, one line every 5 s ([`line`]). Logging only: nothing it
//! counts changes what is translated, bound or submitted.
//!
//! Why: the title's view heap has 1,245,184 slots and a host view heap on
//! NVIDIA at most 1,000,000, so the host heap copies the title's first
//! 606,783 slots and the tables past them are made anew every frame
//! (`crate::viewpages`). The pool's page count is an immediate of the title;
//! patched down, the whole heap would fit one to one. How far down depends
//! on the pool's real peak use, which is what this counts.
//!
//! The pool (R2 of `darner_game::hooks::TransientPages`): `transient_pool_init`
//! writes its base, size, page count and page size into globals of the image
//! once; `apps/darner` gives their addresses ([`globals`]) and they are read
//! when first needed. A context takes a page, fills it top-down with
//! constants and descriptor tables (records of 32 bytes: a page is a run of
//! slots of the title's view heap), and the page goes back with a batch.
//!
//! Where each figure comes from:
//! - the title's table binds (`crate::draw`'s `set_table`): binds into the
//!   pool, and with `DARNER_TABLEFILL=1` which of them were just filled;
//! - the tables a draw reads (`crate::draw`'s `tables`): each transient table
//!   once a frame (frames the title had presented when the list was
//!   translated, as `crate::viewpages`): its page, its extent, its entries by
//!   kind, whether an earlier table of the frame held the same records; the
//!   lowest address bound in a page (table or constant buffer) gives the
//!   page's fill, as the cursor runs top-down; also the slots shaders pick by
//!   index (anywhere in the heap) and the host heap's dynamic slots;
//! - the heap events' detours (`apps/darner`'s `heap_events`, placed only
//!   with `DARNER_HEAP_ANNOUNCE` and `DARNER_HEAP_TWIN=1`): the pages each
//!   enqueue names as taken and as released ([`page_taken`],
//!   [`page_released`]), sampled at each flip ([`flipped`]). A page counts as
//!   held from the enqueue that first names it (its take itself is not
//!   hooked) to the enqueue or discard that releases it.
//!
//! Not seen anywhere (no hook exists for them): pages released and waiting
//! for their fence against pages free (the title's free list and its fence
//! test), and the title's waits for a free page.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{LazyLock, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// Whether the census is asked for (`DARNER_TRANSIENT_CENSUS=1`).
pub fn on() -> bool {
    crate::asked_for!("DARNER_TRANSIENT_CENSUS")
}

/// Bytes of a record of the title's view heap.
const RECORD: u64 = 32;
const LINE_EVERY: Duration = Duration::from_secs(5);

/// The addresses of the pool's globals: base (u64), size (u64), page count
/// (u32), page size (u32).
static GLOBALS: OnceLock<[usize; 4]> = OnceLock::new();

#[derive(Clone, Copy)]
struct Pool {
    base: u64,
    end: u64,
    page: u64,
    pages: usize,
}

impl Pool {
    /// The page `address` lies in and its offset there.
    fn page_of(&self, address: u64) -> Option<(usize, u64)> {
        (self.base..self.end).contains(&address).then(|| {
            let at = address - self.base;
            (((at / self.page) as usize).min(self.pages - 1), at % self.page)
        })
    }

    fn slots(&self) -> u64 {
        self.page / RECORD
    }
}

static POOL: OnceLock<Pool> = OnceLock::new();

/// The addresses of the title's globals the pool is described by (see
/// [`Pool`]); read when first needed, once the title has made the pool.
pub fn globals(base_at: usize, size_at: usize, count_at: usize, page_at: usize) {
    let _ = GLOBALS.set([base_at, size_at, count_at, page_at]);
}

fn pool() -> Option<Pool> {
    if let Some(p) = POOL.get() {
        return Some(*p);
    }
    let g = GLOBALS.get()?;
    // SAFETY: the title's globals (`globals`), aligned, in its mapped image;
    // written once by `transient_pool_init` before any page is handed out.
    let (base, size, count, page) = unsafe {
        (
            (g[0] as *const u64).read_volatile(),
            (g[1] as *const u64).read_volatile(),
            (g[2] as *const u32).read_volatile(),
            (g[3] as *const u32).read_volatile(),
        )
    };
    if base == 0 || size == 0 || count == 0 || page == 0 {
        return None;
    }
    let _ = POOL.set(Pool { base, end: base + size, page: u64::from(page), pages: count as usize });
    POOL.get().copied()
}

/// The pool's address range, once known.
pub(crate) fn pool_range() -> Option<(u64, u64)> {
    pool().map(|p| (p.base, p.end))
}

// ---- The heap events' side: pages taken and released by the enqueues.

const UNSEEN: u8 = 0;
const HELD: u8 = 1;
const RELEASED: u8 = 2;

static STATES: OnceLock<Box<[AtomicU8]>> = OnceLock::new();
static HEARD: AtomicBool = AtomicBool::new(false);
/// (Signed: a release on one thread can count before the take it follows
/// on another.)
static HELD_NOW: AtomicI64 = AtomicI64::new(0);
static HELD_PEAK: AtomicI64 = AtomicI64::new(0);
static TAKEN: AtomicU64 = AtomicU64::new(0);
static RELEASES: AtomicU64 = AtomicU64::new(0);
/// Per flip since the last line: pages held, taken, released.
static FLIPS: Mutex<Vec<[u64; 3]>> = Mutex::new(Vec::new());

fn state_of(memory: usize) -> Option<&'static AtomicU8> {
    let pool = pool()?;
    let (page, offset) = pool.page_of(memory as u64)?;
    if offset != 0 {
        return None;
    }
    STATES.get_or_init(|| (0..pool.pages).map(|_| AtomicU8::new(UNSEEN)).collect()).get(page)
}

/// An enqueue named the page at `memory` as taken since its context's
/// enqueue before.
pub fn page_taken(memory: usize) {
    if !on() {
        return;
    }
    HEARD.store(true, Relaxed);
    let Some(state) = state_of(memory) else {
        return;
    };
    TAKEN.fetch_add(1, Relaxed);
    if state.swap(HELD, Relaxed) != HELD {
        let held = HELD_NOW.fetch_add(1, Relaxed) + 1;
        HELD_PEAK.fetch_max(held, Relaxed);
    }
}

/// An enqueue or a discard released the page at `memory`.
pub fn page_released(memory: usize) {
    if !on() {
        return;
    }
    HEARD.store(true, Relaxed);
    let Some(state) = state_of(memory) else {
        return;
    };
    RELEASES.fetch_add(1, Relaxed);
    if state.swap(RELEASED, Relaxed) == HELD {
        HELD_NOW.fetch_sub(1, Relaxed);
    }
}

/// The title flipped its frame heaps: the frame's pages, taken and released.
pub fn flipped() {
    if !on() {
        return;
    }
    let row = [HELD_NOW.load(Relaxed).max(0) as u64, TAKEN.swap(0, Relaxed), RELEASES.swap(0, Relaxed)];
    FLIPS.lock().unwrap_or_else(PoisonError::into_inner).push(row);
}

// ---- The draws' side.

/// Binds into the pool, and of them binds just filled (`DARNER_TABLEFILL`).
static BINDS: AtomicU64 = AtomicU64::new(0);
static FILLS: AtomicU64 = AtomicU64::new(0);
/// Tables not made for want of dynamic host slots.
static REFUSED: AtomicU64 = AtomicU64::new(0);

/// The title bound the table at `table`; `filled`: just filled on its
/// thread (only known with `DARNER_TABLEFILL=1`).
pub(crate) fn table_bound(table: u64, filled: bool) {
    if pool().is_some_and(|p| (p.base..p.end).contains(&table)) {
        BINDS.fetch_add(1, Relaxed);
        if filled {
            FILLS.fetch_add(1, Relaxed);
        }
    }
}

/// The host heap had no dynamic slots for a table.
pub(crate) fn dynamic_refused() {
    if on() {
        REFUSED.fetch_add(1, Relaxed);
    }
}

/// What a table entry holds.
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Texture = 0,
    Buffer = 1,
    Constant = 2,
    Unordered = 3,
    Null = 4,
}
const KINDS: usize = 5;

/// One table a draw reads ([`table_used`]).
pub(crate) struct Use {
    /// The table's address and whether it lies in the pool.
    pub table: u64,
    pub in_pool: bool,
    /// Its slots through the last entry declared or picked.
    pub slots: u32,
    /// A hash of its entries' offsets and records.
    pub records: u64,
    /// Per entry: its address, its kind and a constant buffer's address.
    pub entries: Vec<(u64, Kind, Option<u64>)>,
    /// The highest title slot a shader picked in it by index.
    pub pick: Option<u32>,
    /// The host heap's dynamic slots taken and its count.
    pub dynamic: Option<(u32, u32)>,
    /// The title slots of the pool's first and last record in this heap.
    pub pool_slots: Option<(u32, u32)>,
}

/// One frame as the draws saw it.
#[derive(Default)]
struct Frame {
    tables: HashSet<u64>,
    entries: HashSet<u64>,
    kinds: [u64; KINDS],
    records: HashMap<u64, u64>,
    same: u64,
    /// Per page: the lowest offset bound in it, and its tables' slots.
    pages: HashMap<usize, (u64, u64)>,
    dynamic: u64,
}

/// Columns of a frame's row ([`Census::rows`]).
const R_BINDS: usize = 0;
const R_FILLS: usize = 1;
const R_TABLES: usize = 2;
const R_SAME: usize = 3;
const R_PAGES: usize = 4;
const R_KINDS: usize = 5;
const R_DYNAMIC: usize = R_KINDS + KINDS;
const COLUMNS: usize = R_DYNAMIC + 1;

struct Census {
    /// The frame gathered (`u64::MAX` none yet) and what it holds.
    tag: u64,
    frame: Frame,
    rows: Vec<[u64; COLUMNS]>,
    /// Per page bound in a frame since the line: pages by band of slots
    /// used, the sums of slots used and of slots in bound tables.
    bands: [u64; 4],
    used: u64,
    tabled: u64,
    pick: Option<u32>,
    pick_ever: Option<u32>,
    dynamic_peak: u64,
    dynamic_count: u32,
    pool_slots: Option<(u32, u32)>,
    since: Option<Instant>,
}

static CENSUS: LazyLock<Mutex<Census>> = LazyLock::new(|| {
    Mutex::new(Census {
        tag: u64::MAX,
        frame: Frame::default(),
        rows: Vec::new(),
        bands: [0; 4],
        used: 0,
        tabled: 0,
        pick: None,
        pick_ever: None,
        dynamic_peak: 0,
        dynamic_count: 0,
        pool_slots: None,
        since: None,
    })
});

/// The band of a page with `used` of its `slots` slots used: quarters.
fn band(used: u64, slots: u64) -> usize {
    ((used * 4) / slots.max(1)).min(3) as usize
}

/// Mean, 99th percentile (nearest rank) and maximum; zeros when empty.
fn spread(values: &mut [u64]) -> (f64, u64, u64) {
    if values.is_empty() {
        return (0.0, 0, 0);
    }
    values.sort_unstable();
    let n = values.len();
    let mean = values.iter().sum::<u64>() as f64 / n as f64;
    let rank = (n * 99).div_ceil(100).max(1);
    (mean, values[rank - 1], values[n - 1])
}

/// A table a draw reads, from `crate::draw`'s `tables` (census on).
pub(crate) fn table_used(u: Use) {
    let frame = crate::queue::presented();
    let pool = pool();
    let mut c = CENSUS.lock().unwrap_or_else(PoisonError::into_inner);
    if c.tag != frame {
        if c.tag != u64::MAX && frame > c.tag {
            c.fold(pool);
        }
        if c.tag == u64::MAX || frame > c.tag {
            c.tag = frame;
        }
    }
    if c.pool_slots.is_none() {
        c.pool_slots = u.pool_slots;
    }
    if let Some(pick) = u.pick {
        c.pick = c.pick.max(Some(pick));
        c.pick_ever = c.pick_ever.max(Some(pick));
    }
    if let Some((taken, count)) = u.dynamic {
        c.frame.dynamic = c.frame.dynamic.max(u64::from(taken));
        c.dynamic_peak = c.dynamic_peak.max(u64::from(taken));
        c.dynamic_count = count;
    }
    let (Some(pool), true) = (pool, u.in_pool) else {
        return;
    };
    let f = &mut c.frame;
    if !f.tables.insert(u.table) {
        return;
    }
    if let Some((page, offset)) = pool.page_of(u.table) {
        let p = f.pages.entry(page).or_insert((u64::MAX, 0));
        p.0 = p.0.min(offset);
        p.1 += u64::from(u.slots);
    }
    match f.records.get(&u.records) {
        Some(&first) if first != u.table => f.same += 1,
        Some(_) => {}
        None => {
            f.records.insert(u.records, u.table);
        }
    }
    for (at, kind, constant) in u.entries {
        if f.entries.insert(at) {
            f.kinds[kind as usize] += 1;
        }
        if let Some((page, offset)) = constant.and_then(|a| pool.page_of(a)) {
            let p = f.pages.entry(page).or_insert((u64::MAX, 0));
            p.0 = p.0.min(offset);
        }
    }
}

impl Census {
    /// The frame gathered ends: its row, its pages, and the line when due.
    fn fold(&mut self, pool: Option<Pool>) {
        let f = std::mem::take(&mut self.frame);
        let mut row = [0u64; COLUMNS];
        row[R_BINDS] = BINDS.swap(0, Relaxed);
        row[R_FILLS] = FILLS.swap(0, Relaxed);
        row[R_TABLES] = f.tables.len() as u64;
        row[R_SAME] = f.same;
        row[R_PAGES] = f.pages.len() as u64;
        row[R_KINDS..R_KINDS + KINDS].copy_from_slice(&f.kinds);
        row[R_DYNAMIC] = f.dynamic;
        self.rows.push(row);
        if let Some(pool) = pool {
            let slots = pool.slots();
            for &(lowest, tabled) in f.pages.values() {
                // Top-down: from the lowest address bound to the page's end.
                let used = (pool.page - lowest.min(pool.page)).div_ceil(RECORD).min(slots);
                self.bands[band(used, slots)] += 1;
                self.used += used;
                self.tabled += tabled.min(used);
            }
        }
        let now = Instant::now();
        let since = *self.since.get_or_insert(now);
        if now.duration_since(since) >= LINE_EVERY {
            self.line(pool);
            self.since = Some(now);
        }
    }

    /// The line of the period, and the period's counts reset.
    fn line(&mut self, pool: Option<Pool>) {
        let rows = std::mem::take(&mut self.rows);
        let column = |i: usize| {
            let mut v: Vec<u64> = rows.iter().map(|r| r[i]).collect();
            let (mean, p99, max) = spread(&mut v);
            format!("{mean:.1}/{p99}/{max}")
        };
        let flips = std::mem::take(&mut *FLIPS.lock().unwrap_or_else(PoisonError::into_inner));
        let flip = |i: usize| {
            let mut v: Vec<u64> = flips.iter().map(|r| r[i]).collect();
            let (mean, p99, max) = spread(&mut v);
            format!("{mean:.1}/{p99}/{max}")
        };
        let pages = match pool {
            Some(p) => format!(
                "{} pages of {} slots at title view slots {}",
                p.pages,
                p.slots(),
                self.pool_slots.map_or_else(|| "not seen".to_owned(), |(a, b)| format!("{a}..={b}"))
            ),
            None => "not known yet".to_owned(),
        };
        let held = if HEARD.load(Relaxed) {
            format!(
                "pages held by contexts {} (peak since the start {}), taken {}, released {} ({} flips)",
                flip(0),
                HELD_PEAK.load(Relaxed),
                flip(1),
                flip(2),
                flips.len()
            )
        } else {
            "pages held, taken, released not seen (needs DARNER_HEAP_ANNOUNCE with DARNER_HEAP_TWIN=1)".to_owned()
        };
        let sum = |i: usize| rows.iter().map(|r| r[i]).sum::<u64>() as f64;
        let fills = if crate::tablefill::active() {
            format!("{}, binds per fill {:.2}", column(R_FILLS), sum(R_BINDS) / sum(R_FILLS).max(1.0))
        } else {
            "not seen (DARNER_TABLEFILL=1)".to_owned()
        };
        let pages_seen = self.bands.iter().sum::<u64>().max(1) as f64;
        let b = self.bands;
        tracing::info!(
            "transient pool census (DARNER_TRANSIENT_CENSUS): {} frames; pool {pages}; per frame mean/p99/max: {held}; \
             released awaiting their fence, free, waits for a free page: not seen; pages bound {}; table binds into \
             the pool {}, of them just filled {fills}; binds per distinct table {:.2}; distinct tables {}, with the \
             records of an earlier table of the frame {}; entries texture {}, buffer {}, constant {}, unordered {}, \
             null {}; per page bound in a frame: slots used (top-down) mean {:.0} of {}, by quarter {}/{}/{}/{}, in \
             bound tables mean {:.0}, the rest (constants or not bound) mean {:.0}; highest slot picked by index {} \
             (since the start {}); dynamic host slots taken {} of {} (peak {}), tables refused {}",
            rows.len(),
            column(R_PAGES),
            column(R_BINDS),
            sum(R_BINDS) / sum(R_TABLES).max(1.0),
            column(R_TABLES),
            column(R_SAME),
            column(R_KINDS + Kind::Texture as usize),
            column(R_KINDS + Kind::Buffer as usize),
            column(R_KINDS + Kind::Constant as usize),
            column(R_KINDS + Kind::Unordered as usize),
            column(R_KINDS + Kind::Null as usize),
            self.used as f64 / pages_seen,
            pool.map_or(0, |p| p.slots()),
            b[0],
            b[1],
            b[2],
            b[3],
            self.tabled as f64 / pages_seen,
            self.used.saturating_sub(self.tabled) as f64 / pages_seen,
            self.pick.map_or_else(|| "not seen".to_owned(), |p| p.to_string()),
            self.pick_ever.map_or_else(|| "not seen".to_owned(), |p| p.to_string()),
            column(R_DYNAMIC),
            self.dynamic_count,
            self.dynamic_peak,
            REFUSED.swap(0, Relaxed),
        );
        self.bands = [0; 4];
        self.used = 0;
        self.tabled = 0;
        self.pick = None;
    }
}

#[cfg(test)]
mod tests {
    use super::{band, spread};

    #[test]
    fn spreads_and_bands_count_as_meant() {
        assert_eq!(spread(&mut []), (0.0, 0, 0));
        let mut v: Vec<u64> = (1..=200).rev().collect();
        let (mean, p99, max) = spread(&mut v);
        assert_eq!((mean, p99, max), (100.5, 198, 200));
        assert_eq!(spread(&mut [7]), (7.0, 7, 7));
        assert_eq!([0, 1023, 1024, 2048, 3071, 3072, 4096].map(|u| band(u, 4096)), [0, 0, 1, 2, 2, 3, 3]);
    }
}
