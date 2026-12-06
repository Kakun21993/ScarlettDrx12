//! A census of the console game's memory pools (`DARNER_POOL_CENSUS=1`; off
//! by default: with it off no hook here takes a lock, a lookup or a count,
//! each only reads the switch, cached once).
//!
//! A pool is one reservation or allocation the title made through `xmem`
//! (base and size). The registry is a sorted `Vec` under a `RwLock`, looked
//! up by binary search, fed by the hooks `xmem` calls where a reservation is
//! made or released, where pages are mapped or taken away, and where
//! DirectStorage fills memory, and by counters next to operations that exist
//! already: the copies of title memory (`host::copy_mapped`), landings from
//! the card (`land::piece`), the kernel's write-watch asks
//! (`watch::kernel_written`) and the guards' write faults (`watch`'s
//! handler). Counting only follows an operation, it never replaces or
//! orders one: nothing here waits for anything but a registry write of a
//! moment (a pool made or released).
//!
//! The planned memory model puts the title's buffer pools in the card's
//! memory, or maps them into one card address space by 64 KiB tiles. That
//! works only for pools whose pages are not remapped or shown at two
//! addresses at once, whose address the title lets us choose, and which its
//! CPU writes but does not read. The census says, per pool, how it was made,
//! how often its pages are mapped and taken away, how many of its physical
//! pages are shown twice, what is copied out of it, written to it and asked
//! of the kernel about it per frame, and what Darner keeps in it (buffer
//! copies, texture copies, descriptor heaps, the heap twin). Lines go to the
//! log 30 and 90 seconds after the first frame of the world, as the in-place
//! census does (`crate::inplace`); rates are over the time since the line
//! before (the first: since the world began).
//!
//! Also per pool, for the shape of the title's mapping calls: pages per
//! call and, for scatter calls, the runs of consecutive pages in them (to
//! batch tile mappings); the protection in effect for the pages each call
//! maps (the calls carry none: it is that of the part the title gave in
//! `XMemVirtualAlloc`, or the pool's); the protection the PC side really
//! has on 64 mapped pages sampled when a line is made; and, by whose code,
//! the touches of memory the runtime mapped lazily (the soft-view faults of
//! `watch`). `DARNER_POOL_READS` adds a sampling of reads of the pools
//! (`reads`).
//!
//! shortcut: an event that spans pools is told to the pool holding its
//! first byte. A guard fault or a soft-view fault is noted lock-free in a
//! ring (the handler must not wait for the registry) and given to its pool
//! when a census is made; a ring that ran over loses its oldest faults,
//! counted apart (guard faults only).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

mod reads;

const PAGE: usize = 64 << 10;
const MIB: usize = 1 << 20;

/// Whether the census is on (`DARNER_POOL_CENSUS=1`), read once.
#[inline]
pub fn on() -> bool {
    crate::asked_for!("DARNER_POOL_CENSUS")
}

/// Whether pools are noted at all: for the census, or for the RAM census
/// (`crate::ramcensus`), which reads the pool list only. The counting hooks
/// stay with [`on`].
#[inline]
pub fn registering() -> bool {
    on() || crate::ramcensus::on()
}

/// The pools noted now: base, bytes, how each was made (for
/// `crate::ramcensus`).
pub(crate) fn pool_list() -> Vec<(usize, usize, How)> {
    registry().iter().map(|p| (p.base, p.size, p.origin.how)).collect()
}

/// How a pool was made.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum How {
    /// `XMemVirtualAlloc`: reserved and committed.
    Committed,
    /// `XMemVirtualAlloc`: reserved only.
    Reserved,
    /// `XMemVirtualAlloc`: a placeholder of 64 KiB pages, to be given
    /// physical pages (`XMemMapPhysicalPages`).
    Placeholder,
    /// A 32-bit graphics reservation of the title's (its pages are mapped
    /// later).
    Graphics32,
    /// The graphics heap as private memory (`DARNER_HEAP_TWIN`).
    GraphicsHeap,
    /// A large block of `XMemAllocDefault`'s on the host (a watched
    /// reservation of its own).
    HostBlock,
}

impl How {
    const ALL: [How; 6] = [How::Committed, How::Reserved, How::Placeholder, How::Graphics32, How::GraphicsHeap, How::HostBlock];

    fn name(self) -> &'static str {
        match self {
            How::Committed => "reserved+committed",
            How::Reserved => "reserved",
            How::Placeholder => "placeholder for physical pages",
            How::Graphics32 => "32-bit graphics reservation",
            How::GraphicsHeap => "graphics heap (private)",
            How::HostBlock => "host block (XMemAlloc)",
        }
    }
}

/// What the title asked for when it made a pool.
#[derive(Clone, Copy, Debug)]
pub struct Origin {
    pub how: How,
    /// The allocation type (`MEM_*` bits), as the title passed it.
    pub kind: u32,
    /// The `XMEM` flags (for `XMemAllocDefault`: its attributes).
    pub flags: u64,
    /// The console protection, with the GPU's bits.
    pub protect: u32,
    /// The title passed the address (else we chose it).
    pub title_address: bool,
}

/// What is counted per pool. The first group are per-interval counts; the
/// census tells rates from their differences.
#[derive(Clone, Copy)]
#[repr(usize)]
enum C {
    /// `XMemMapPhysicalPages` and `...Scatter` asks that mapped pages into
    /// the pool, and the pages (64 KiB) they named.
    MapCalls,
    MapPages,
    /// Pages asked to be unmapped (no page number given).
    UnmapPages,
    /// Pages of views taken away for any reason (an unmapping or a mapping
    /// over them): the churn.
    Dropped,
    /// Page-mapping copies (`CopyPageMappings`) into the pool, and pages.
    CopyMapCalls,
    CopyMapPages,
    /// Reads of title memory by `copy_mapped`: calls, and bytes by the
    /// module that asked (buffers' copies, textures, page buffers, others).
    ReadCalls,
    ReadBuffers,
    ReadTextures,
    ReadPages,
    ReadOther,
    /// Bytes `copy_mapped` wrote into title memory.
    CopiedInto,
    /// Bytes the card's writes changed in title memory (`land::piece`).
    Landed,
    /// Our write-watch asks of the kernel: asks, bytes asked about, dirty
    /// 4 KiB pages reported, asks that failed.
    WwAsks,
    WwBytes,
    WwDirty,
    WwFailed,
    /// Write faults on the guards of copies.
    GuardFaults,
    /// DirectStorage fills: requests and bytes.
    DsRequests,
    DsBytes,
    /// The title's own `XMemGetWriteWatch`: calls and dirty pages.
    TitleWwCalls,
    TitleWwDirty,
    /// Pages per call, in four buckets (1, 2 to 15, 16 to 255, 256 or more;
    /// [`bucket`]): map calls, copy-map calls, and runs of consecutive pages
    /// within a scatter call. Each is the first of four.
    MapSize0,
    #[allow(dead_code)]
    MapSize1,
    #[allow(dead_code)]
    MapSize2,
    #[allow(dead_code)]
    MapSize3,
    CopySize0,
    #[allow(dead_code)]
    CopySize1,
    #[allow(dead_code)]
    CopySize2,
    #[allow(dead_code)]
    CopySize3,
    RunSize0,
    #[allow(dead_code)]
    RunSize1,
    #[allow(dead_code)]
    RunSize2,
    #[allow(dead_code)]
    RunSize3,
    /// Touches of memory the runtime mapped lazily (the soft-view faults), by
    /// the title's code and by ours or other code: reads and writes.
    SoftGameRead,
    SoftGameWrite,
    SoftOursRead,
    SoftOursWrite,
    Count,
}

const N: usize = C::Count as usize;

struct Counts([AtomicU64; N]);

impl Counts {
    const fn new() -> Counts {
        Counts([const { AtomicU64::new(0) }; N])
    }

    fn add(&self, c: C, n: u64) {
        self.0[c as usize].fetch_add(n, Relaxed);
    }

    /// Adds to the `k`th counter after `first` (a histogram's bucket).
    fn add_at(&self, first: C, k: usize, n: u64) {
        self.0[first as usize + k].fetch_add(n, Relaxed);
    }

    fn take(&self) -> [u64; N] {
        std::array::from_fn(|i| self.0[i].load(Relaxed))
    }
}

/// One pool.
pub struct Pool {
    base: usize,
    size: usize,
    origin: Origin,
    /// `XMemAllocDefault`'s attributes (bit 63 set once given).
    xalloc: AtomicU64,
    /// Parts of it the title gave protections of their own (replacing
    /// placeholders, committing), their bytes, and the union of those
    /// protections.
    parts: AtomicU64,
    part_bytes: AtomicU64,
    part_protect: AtomicU32,
    counts: Counts,
    protects: Mutex<Protects>,
}

/// The protections the title gave a pool's parts, and the protection in
/// effect for the pages each mapping call put in it (value to count, since
/// the start).
#[derive(Default)]
struct Protects {
    /// Parts by first byte: end and protection.
    parts: BTreeMap<usize, (usize, u32)>,
    map: HashMap<u32, u64>,
    copy: HashMap<u32, u64>,
}

impl Pool {
    fn new(base: usize, size: usize, origin: Origin) -> Pool {
        Pool {
            base,
            size,
            origin,
            xalloc: AtomicU64::new(0),
            parts: AtomicU64::new(0),
            part_bytes: AtomicU64::new(0),
            part_protect: AtomicU32::new(0),
            counts: Counts::new(),
            protects: Mutex::new(Protects::default()),
        }
    }

    fn end(&self) -> usize {
        self.base.saturating_add(self.size)
    }

    /// A mapping call (`copy`: a page-mapping copy) put pages at `at`: counts
    /// the protection in effect there, that of the part holding `at` or, with
    /// none noted, the pool's own.
    fn note_call_protect(&self, at: usize, copy: bool) {
        let mut p = self.protects.lock().unwrap_or_else(|e| e.into_inner());
        let protect = p.parts.range(..=at).next_back().filter(|(_, v)| at < v.0).map_or(self.origin.protect, |(_, v)| v.1);
        *(if copy { &mut p.copy } else { &mut p.map }).entry(protect).or_default() += 1;
    }
}

/// Which of four buckets a count of pages falls in: 1, 2 to 15, 16 to 255,
/// 256 or more.
fn bucket(pages: u64) -> usize {
    match pages {
        0..=1 => 0,
        2..=15 => 1,
        16..=255 => 2,
        _ => 3,
    }
}

/// The four counts after `first`, as the census says them.
fn buckets(d: &[u64; N], first: C) -> String {
    let k = first as usize;
    format!("1: {}, 2-15: {}, 16-255: {}, 256+: {}", d[k], d[k + 1], d[k + 2], d[k + 3])
}

/// The most common values of a histogram of protections, `n` at most:
/// "0x2404 x120, 0x4 x3".
fn top_values(hist: impl IntoIterator<Item = (u32, u64)>, n: usize) -> String {
    let mut all: Vec<(u32, u64)> = hist.into_iter().collect();
    all.sort_by_key(|&(value, count)| (std::cmp::Reverse(count), value));
    if all.is_empty() {
        return "none".into();
    }
    all.iter().take(n).map(|(value, count)| format!("{value:#x} x{count}")).collect::<Vec<_>>().join(", ")
}

// The registry's rules, as plain functions on the sorted list, for the tests.

/// The index of the pool holding `at`.
fn find(pools: &[Arc<Pool>], at: usize) -> Option<usize> {
    let after = pools.partition_point(|p| p.base <= at);
    after.checked_sub(1).filter(|&i| at < pools[i].end())
}

/// Puts `pool` in its place; pools that overlap it were released without
/// notice (an address reused): they are taken out and returned.
fn insert(pools: &mut Vec<Arc<Pool>>, pool: Arc<Pool>) -> Vec<Arc<Pool>> {
    let (from, to) = (pool.base, pool.end());
    let first = pools.partition_point(|p| p.end() <= from);
    let mut last = first;
    while last < pools.len() && pools[last].base < to {
        last += 1;
    }
    pools.splice(first..last, [pool]).collect()
}

/// Takes out the pool at `at` (`len` 0), or the pools that lie wholly in
/// `[at, at + len)`.
fn remove(pools: &mut Vec<Arc<Pool>>, at: usize, len: usize) -> Vec<Arc<Pool>> {
    let end = at.saturating_add(len);
    let mut out = Vec::new();
    pools.retain(|p| {
        let gone = if len == 0 { p.base == at } else { at <= p.base && p.end() <= end };
        if gone {
            out.push(p.clone());
        }
        !gone
    });
    out
}

static REGISTRY: RwLock<Vec<Arc<Pool>>> = RwLock::new(Vec::new());
/// What happened outside every pool: the host heap's small blocks, other
/// memory, events from before a pool was noted.
static OUTSIDE: Counts = Counts::new();
/// What pools that were released had counted, and how many were.
static FREED: Counts = Counts::new();
static FREED_POOLS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn registry() -> std::sync::RwLockReadGuard<'static, Vec<Arc<Pool>>> {
    REGISTRY.read().unwrap_or_else(|e| e.into_inner())
}

fn retire(gone: Vec<Arc<Pool>>) {
    for p in gone {
        for (i, n) in p.counts.take().into_iter().enumerate() {
            FREED.0[i].fetch_add(n, Relaxed);
        }
        FREED_POOLS[0].fetch_add(1, Relaxed);
        FREED_POOLS[1].fetch_add(p.size as u64, Relaxed);
    }
}

/// Runs `f` on the counts of the pool holding `at`, or the outside's.
fn with(at: usize, f: impl FnOnce(&Counts)) {
    let pools = registry();
    match find(&pools, at) {
        Some(i) => f(&pools[i].counts),
        None => f(&OUTSIDE),
    }
}

/// [`with`], and the pool itself when there is one.
fn with_pool(at: usize, f: impl FnOnce(&Counts, Option<&Pool>)) {
    let pools = registry();
    match find(&pools, at) {
        Some(i) => f(&pools[i].counts, Some(&pools[i])),
        None => f(&OUTSIDE, None),
    }
}

// The hooks. Each is for the caller that has the switch on (they check it
// again: a read of a cached flag).

/// A pool was made at `base`, `size` bytes.
pub fn allocated(base: usize, size: usize, origin: Origin) {
    if !registering() || base == 0 || size == 0 {
        return;
    }
    let gone = insert(&mut REGISTRY.write().unwrap_or_else(|e| e.into_inner()), Arc::new(Pool::new(base, size, origin)));
    retire(gone);
}

/// The pool at `base` is released (`size` 0), or those in `[base, base +
/// size)`. Told before the memory is: its address may be another's at once.
pub fn freed(base: usize, size: usize) {
    if !registering() {
        return;
    }
    let gone = remove(&mut REGISTRY.write().unwrap_or_else(|e| e.into_inner()), base, size);
    for p in &gone {
        reads::forget(p.base, p.size);
    }
    retire(gone);
}

/// `XMemAllocDefault`'s attributes of the block at `base`.
pub fn tag_xalloc(base: usize, attributes: u64) {
    if !registering() {
        return;
    }
    let pools = registry();
    if let Some(i) = find(&pools, base) {
        pools[i].xalloc.store(attributes | 1 << 63, Relaxed);
    }
}

/// A part of a pool, `[at, at + size)`, was given protection `protect`
/// (replacing a placeholder, or committing).
pub fn part(at: usize, size: usize, protect: u32) {
    if !registering() {
        return;
    }
    let pools = registry();
    if let Some(i) = find(&pools, at) {
        let p = &pools[i];
        p.parts.fetch_add(1, Relaxed);
        p.part_bytes.fetch_add(size as u64, Relaxed);
        p.part_protect.fetch_or(protect, Relaxed);
        p.protects.lock().unwrap_or_else(|e| e.into_inner()).parts.insert(at, (at.saturating_add(size), protect));
    }
}

/// One `XMemMapPhysicalPages` ask: `pages` pages at `at`, or unmapped
/// (`unmap`).
pub fn mapping(at: usize, pages: usize, unmap: bool) {
    if !on() {
        return;
    }
    with_pool(at, |c, pool| {
        if unmap {
            c.add(C::UnmapPages, pages as u64);
        } else {
            c.add(C::MapCalls, 1);
            c.add(C::MapPages, pages as u64);
            c.add_at(C::MapSize0, bucket(pages as u64), 1);
            if let Some(p) = pool {
                p.note_call_protect(at, false);
            }
        }
    });
    reads::forget(at, pages.saturating_mul(PAGE));
}

/// One `XMemMapPhysicalPagesScatter` ask: each entry an address and
/// whether it maps a page (else unmaps). A call counts once for each pool
/// it maps into.
pub fn scattered(entries: &[(usize, bool)]) {
    if !on() {
        return;
    }
    let pools = registry();
    // Pool, mapped, unmapped, and the first address mapped.
    let mut touched: Vec<(Option<usize>, u64, u64, usize)> = Vec::new();
    // The run of consecutive pages the entries make now: its pool, last
    // address, whether it maps, pages.
    let mut run: Option<(Option<usize>, usize, bool, u64)> = None;
    let flush = |run: Option<(Option<usize>, usize, bool, u64)>| {
        if let Some((pool, _, _, len)) = run {
            pool.map_or(&OUTSIDE, |i| &pools[i].counts).add_at(C::RunSize0, bucket(len), 1);
        }
    };
    for &(at, map) in entries {
        let pool = find(&pools, at);
        let slot = match touched.iter().position(|t| t.0 == pool) {
            Some(i) => i,
            None => {
                touched.push((pool, 0, 0, at));
                touched.len() - 1
            }
        };
        if map {
            if touched[slot].1 == 0 {
                touched[slot].3 = at;
            }
            touched[slot].1 += 1;
        } else {
            touched[slot].2 += 1;
        }
        run = match run {
            Some((p, last, m, len)) if p == pool && m == map && last.checked_add(PAGE) == Some(at) => Some((p, at, m, len + 1)),
            before => {
                flush(before);
                Some((pool, at, map, 1))
            }
        };
    }
    flush(run);
    for (pool, mapped, unmapped, first) in touched {
        let c = pool.map_or(&OUTSIDE, |i| &pools[i].counts);
        if mapped > 0 {
            c.add(C::MapCalls, 1);
            c.add(C::MapPages, mapped);
            c.add_at(C::MapSize0, bucket(mapped), 1);
            if let Some(i) = pool {
                pools[i].note_call_protect(first, false);
            }
        }
        c.add(C::UnmapPages, unmapped);
    }
    drop(pools);
    for &(at, _) in entries {
        reads::forget(at, PAGE);
    }
}

/// A page-mapping copy of `pages` pages into `at` (`unmap`: from nothing).
pub fn copy_mapped_pages(at: usize, pages: usize, unmap: bool) {
    if !on() {
        return;
    }
    with_pool(at, |c, pool| {
        if unmap {
            c.add(C::UnmapPages, pages as u64);
        } else {
            c.add(C::CopyMapCalls, 1);
            c.add(C::CopyMapPages, pages as u64);
            c.add_at(C::CopySize0, bucket(pages as u64), 1);
            if let Some(p) = pool {
                p.note_call_protect(at, true);
            }
        }
    });
    reads::forget(at, pages.saturating_mul(PAGE));
}

/// `bytes` of views at `at` were taken away (unmapped, or mapped over).
pub fn dropped(at: usize, bytes: usize) {
    if !on() {
        return;
    }
    with(at, |c| c.add(C::Dropped, bytes.div_ceil(PAGE) as u64));
    reads::forget(at, bytes);
}

/// DirectStorage put `bytes` at `at` (0: where no view shows them).
pub fn directstorage(at: usize, bytes: usize) {
    if !on() {
        return;
    }
    with(at, |c| {
        c.add(C::DsRequests, 1);
        c.add(C::DsBytes, bytes as u64);
    });
}

/// The title's own `XMemGetWriteWatch` of `[at, at + size)` found `dirty`
/// pages.
pub fn title_write_watch(at: usize, dirty: usize) {
    if !on() {
        return;
    }
    with(at, |c| {
        c.add(C::TitleWwCalls, 1);
        c.add(C::TitleWwDirty, dirty as u64);
    });
}

/// After `copy_mapped`: `len` bytes from `src` to `dst`; `file` is the
/// source file of its caller, which says what it is for.
pub(crate) fn copy(dst: usize, src: usize, len: usize, title_dst: bool, file: &str) {
    if title_dst {
        with(dst, |c| c.add(C::CopiedInto, len as u64));
        return;
    }
    let which = if file.ends_with("shadow.rs") {
        C::ReadBuffers
    } else if file.ends_with("texture.rs") {
        C::ReadTextures
    } else if file.ends_with("pagebuf.rs") {
        C::ReadPages
    } else {
        C::ReadOther
    };
    with(src, |c| {
        c.add(C::ReadCalls, 1);
        c.add(which, len as u64);
    });
}

/// After a piece of the card's writes was landed at `at`: `bytes` changed.
pub(crate) fn landed(at: usize, bytes: u64) {
    if on() && bytes > 0 {
        with(at, |c| c.add(C::Landed, bytes));
    }
}

/// After a write-watch ask of the kernel about `[at, at + len)`: the dirty
/// 4 KiB pages it reported (`None`: it failed).
pub(crate) fn write_watch(at: usize, len: usize, dirty: Option<usize>) {
    if !on() {
        return;
    }
    with(at, |c| {
        c.add(C::WwAsks, 1);
        c.add(C::WwBytes, len as u64);
        match dirty {
            Some(n) => c.add(C::WwDirty, n as u64),
            None => c.add(C::WwFailed, 1),
        }
    });
}

const FAULTS: usize = 1 << 15;
static FAULT_RING: [AtomicUsize; FAULTS] = [const { AtomicUsize::new(0) }; FAULTS];
static FAULT_N: AtomicUsize = AtomicUsize::new(0);
static FAULT_DRAINED: AtomicUsize = AtomicUsize::new(0);
static FAULTS_LOST: AtomicU64 = AtomicU64::new(0);

/// A write fault on a guard at `at`. Called from the fault handler: no lock,
/// no wait; a census gives it to its pool.
pub(crate) fn guard_fault(at: usize) {
    if on() {
        FAULT_RING[FAULT_N.fetch_add(1, Relaxed) % FAULTS].store(at, Relaxed);
    }
}

const SOFT: usize = 1 << 14;
/// Soft-view faults: the address with the write bit under it, and the code's.
static SOFT_AT: [AtomicUsize; SOFT] = [const { AtomicUsize::new(0) }; SOFT];
static SOFT_RIP: [AtomicUsize; SOFT] = [const { AtomicUsize::new(0) }; SOFT];
static SOFT_N: AtomicUsize = AtomicUsize::new(0);
static SOFT_DRAINED: AtomicUsize = AtomicUsize::new(0);

/// The fault handler took an access to memory the runtime mapped lazily (the
/// soft-view branch of `watch`'s handler): `at` the address, `rip` the code
/// that made it. Called from the fault handler: no lock, no wait; whose code
/// it was is told when a census is made.
pub(crate) fn soft_touch(at: usize, rip: usize, write: bool) {
    if on() {
        let n = SOFT_N.fetch_add(1, Relaxed) % SOFT;
        SOFT_RIP[n].store(rip, Relaxed);
        SOFT_AT[n].store(at << 1 | usize::from(write), Relaxed);
    }
}

/// Gives the soft-view faults noted since the last time to their pools, by
/// whether the title's image holds the code.
fn drain_soft() {
    let now = SOFT_N.load(Relaxed);
    let before = SOFT_DRAINED.swap(now, Relaxed);
    let from = if now.saturating_sub(before) > SOFT { now - SOFT } else { before };
    let title = crate::remote::title_image();
    let pools = registry();
    for n in from..now {
        let word = SOFT_AT[n % SOFT].load(Relaxed);
        if word == 0 {
            continue;
        }
        let (at, write) = (word >> 1, word & 1 != 0);
        let rip = SOFT_RIP[n % SOFT].load(Relaxed);
        let game = title.is_some_and(|(lo, hi)| (lo as usize..hi as usize).contains(&rip));
        let c = match find(&pools, at) {
            Some(i) => &pools[i].counts,
            None => &OUTSIDE,
        };
        c.add(
            match (game, write) {
                (true, false) => C::SoftGameRead,
                (true, true) => C::SoftGameWrite,
                (false, false) => C::SoftOursRead,
                (false, true) => C::SoftOursWrite,
            },
            1,
        );
    }
}

/// Gives the faults noted since the last time to their pools.
fn drain_faults() {
    drain_soft();
    let now = FAULT_N.load(Relaxed);
    let before = FAULT_DRAINED.swap(now, Relaxed);
    let new = now.saturating_sub(before);
    let from = if new > FAULTS {
        FAULTS_LOST.fetch_add((new - FAULTS) as u64, Relaxed);
        now - FAULTS
    } else {
        before
    };
    let pools = registry();
    for n in from..now {
        let at = FAULT_RING[n % FAULTS].load(Relaxed);
        if at == 0 {
            continue;
        }
        match find(&pools, at) {
            Some(i) => pools[i].counts.add(C::GuardFaults, 1),
            None => OUTSIDE.add(C::GuardFaults, 1),
        }
    }
}

/// What `xmem` shows now: each view's address, bytes, section and first
/// page in it.
pub type Views = Vec<(usize, usize, usize, usize)>;

static VIEWS: OnceLock<fn() -> Views> = OnceLock::new();

/// `xmem` tells how to list its views (for the pages shown twice).
pub fn set_views(list: fn() -> Views) {
    let _ = VIEWS.set(list);
}

pub(crate) fn physical_views() -> Option<Views> {
    VIEWS.get().map(|list| list())
}

/// Per pool: pages mapped, and of them those whose physical page is shown at
/// another address too; and for all views: physical pages mapped, and shown
/// more than once.
fn alias_counts(views: &[(usize, usize, usize, usize)], pools: &[Arc<Pool>]) -> (Vec<(u64, u64)>, (u64, u64)) {
    let mut shown: HashMap<(usize, usize), Vec<usize>> = HashMap::new();
    for &(at, len, section, first) in views {
        for k in 0..len / PAGE {
            shown.entry((section, first + k)).or_default().push(at + k * PAGE);
        }
    }
    let mut per = vec![(0u64, 0u64); pools.len()];
    let (mut physical, mut twice) = (0u64, 0u64);
    for addresses in shown.values() {
        physical += 1;
        let aliased = addresses.len() > 1;
        twice += u64::from(aliased);
        for &at in addresses {
            if let Some(i) = find(pools, at) {
                per[i].0 += 1;
                per[i].1 += u64::from(aliased);
            }
        }
    }
    (per, (physical, twice))
}

/// The bytes of each pool that `ranges` cover, each byte once (the ranges
/// may overlap).
fn covered(pools: &[Arc<Pool>], mut ranges: Vec<(usize, usize)>) -> Vec<u64> {
    ranges.retain(|r| r.0 < r.1);
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (from, to) in ranges {
        match merged.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => merged.push((from, to)),
        }
    }
    let mut bytes = vec![0u64; pools.len()];
    for (from, to) in merged {
        let mut i = pools.partition_point(|p| p.end() <= from);
        while i < pools.len() && pools[i].base < to {
            bytes[i] += (to.min(pools[i].end()) - from.max(pools[i].base)) as u64;
            i += 1;
        }
    }
    bytes
}

/// Counts as of the last census line.
struct Prev {
    at: Instant,
    frames: u64,
    pools: HashMap<usize, [u64; N]>,
    outside: [u64; N],
    freed: [u64; N],
}

static PREV: Mutex<Option<Prev>> = Mutex::new(None);

fn snapshot(pools: &[Arc<Pool>]) -> Prev {
    Prev {
        at: Instant::now(),
        frames: crate::frames_begun(),
        pools: pools.iter().map(|p| (Arc::as_ptr(p) as usize, p.counts.take())).collect(),
        outside: OUTSIDE.take(),
        freed: FREED.take(),
    }
}

fn since(now: &[u64; N], before: Option<&[u64; N]>) -> [u64; N] {
    std::array::from_fn(|i| now[i].saturating_sub(before.map_or(0, |b| b[i])))
}

fn mb(bytes: u64) -> f64 {
    bytes as f64 / MIB as f64
}

/// What a pool, or a sum of pools, did in an interval, as the census says it.
struct Rates<'a> {
    d: &'a [u64; N],
    secs: f64,
    frames: f64,
}

impl Rates<'_> {
    fn per_s(&self, c: C) -> f64 {
        self.d[c as usize] as f64 / self.secs
    }

    fn per_frame(&self, c: C) -> f64 {
        self.d[c as usize] as f64 / self.frames
    }

    fn per_frame_mb(&self, c: C) -> f64 {
        mb(self.d[c as usize]) / self.frames
    }

    fn remap(&self) -> String {
        format!(
            "per s: map {:.1} calls {:.1} pages, unmap asked {:.1}, views dropped {:.1}, copy-maps {:.1} calls {:.1} pages",
            self.per_s(C::MapCalls),
            self.per_s(C::MapPages),
            self.per_s(C::UnmapPages),
            self.per_s(C::Dropped),
            self.per_s(C::CopyMapCalls),
            self.per_s(C::CopyMapPages),
        )
    }

    fn work(&self) -> String {
        let read = self.d[C::ReadBuffers as usize] + self.d[C::ReadTextures as usize] + self.d[C::ReadPages as usize] + self.d[C::ReadOther as usize];
        format!(
            "per frame: copied out {:.3} MB in {:.1} calls (buffers {:.3} textures {:.3} page buffers {:.3} other {:.3}), copied into {:.3} MB, landed {:.3} MB; \
             write watch {:.2} asks {:.1} dirty 4K pages ({:.3} MB) {:.2} failed; guard faults {:.2}; DirectStorage {:.3} MB in {:.2} requests; title's own GetWriteWatch {:.2} calls {:.1} pages",
            mb(read) / self.frames,
            self.per_frame(C::ReadCalls),
            self.per_frame_mb(C::ReadBuffers),
            self.per_frame_mb(C::ReadTextures),
            self.per_frame_mb(C::ReadPages),
            self.per_frame_mb(C::ReadOther),
            self.per_frame_mb(C::CopiedInto),
            self.per_frame_mb(C::Landed),
            self.per_frame(C::WwAsks),
            self.per_frame(C::WwDirty),
            mb(self.d[C::WwDirty as usize] * 4096) / self.frames,
            self.per_frame(C::WwFailed),
            self.per_frame(C::GuardFaults),
            self.per_frame_mb(C::DsBytes),
            self.per_frame(C::DsRequests),
            self.per_frame(C::TitleWwCalls),
            self.per_frame(C::TitleWwDirty),
        )
    }
}

fn read_bytes(d: &[u64; N]) -> u64 {
    d[C::ReadBuffers as usize] + d[C::ReadTextures as usize] + d[C::ReadPages as usize] + d[C::ReadOther as usize]
}

/// What Darner keeps in title memory, as ranges.
struct Keeps {
    buffers: Vec<(usize, usize)>,
    windows: Vec<(usize, usize)>,
    textures: Vec<(usize, usize)>,
    heaps: Vec<(usize, usize)>,
    twin: Vec<(usize, usize)>,
}

fn keeps() -> Keeps {
    let mut k = Keeps { buffers: Vec::new(), windows: Vec::new(), textures: Vec::new(), heaps: Vec::new(), twin: Vec::new() };
    for (start, len, window) in crate::shadow::spans() {
        let range = (start as usize, (start + len) as usize);
        if window { k.windows.push(range) } else { k.buffers.push(range) }
    }
    crate::resource::host_copied_ranges(|start, bytes| k.textures.push((start as usize, (start + bytes) as usize)));
    k.heaps = crate::descriptor::shader_heap_ranges().into_iter().map(|(a, b)| (a as usize, b as usize)).collect();
    if let Some((a, b)) = crate::heap_twin::range() {
        k.twin.push((a as usize, b as usize));
    }
    k
}

/// How the census marks a pool as one the planned model could move.
struct Verdict {
    remapped: bool,
    aliased: bool,
    title_address: bool,
    not_wc: bool,
}

impl Verdict {
    fn movable(&self) -> bool {
        !(self.remapped || self.aliased || self.title_address || self.not_wc)
    }
}

fn census(label: &str) {
    drain_faults();
    let pools: Vec<Arc<Pool>> = registry().clone();
    let now = snapshot(&pools);
    let before = PREV.lock().unwrap_or_else(|e| e.into_inner()).replace(Prev {
        at: now.at,
        frames: now.frames,
        pools: now.pools.clone(),
        outside: now.outside,
        freed: now.freed,
    });
    let (secs, frames) = match &before {
        Some(b) => (now.at.duration_since(b.at).as_secs_f64(), now.frames.saturating_sub(b.frames)),
        None => (crate::world_since().map_or(1.0, |w| w.elapsed().as_secs_f64()), now.frames),
    };
    let (secs, frames) = (secs.max(1e-3), frames.max(1) as f64);
    let keep = keeps();
    let [buf, win, tex, heaps, twin] = [&keep.buffers, &keep.windows, &keep.textures, &keep.heaps, &keep.twin].map(|r| covered(&pools, r.clone()));
    let views = physical_views().unwrap_or_default();
    let (alias, (physical, twice)) = alias_counts(&views, &pools);
    let delta = |p: &Arc<Pool>| since(&now.pools[&(Arc::as_ptr(p) as usize)], before.as_ref().and_then(|b| b.pools.get(&(Arc::as_ptr(p) as usize))));
    let mut order: Vec<usize> = (0..pools.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(pools[i].size));
    tracing::info!(
        "pool census {label}: {} pools, {:.0} MB; interval {:.1} s, {} frames; {} physical pages mapped, {} shown at two or more addresses",
        pools.len(),
        mb(pools.iter().map(|p| p.size as u64).sum()),
        secs,
        frames as u64,
        physical,
        twice
    );
    let (mut small_n, mut small_bytes, mut small_d) = (0usize, 0u64, [0u64; N]);
    let mut small_cover = [0u64; 5];
    let mut verdicts: Vec<(usize, Verdict, [u64; N])> = Vec::new();
    for &i in &order {
        let p = &pools[i];
        let d = delta(p);
        let wc = crate::shadow::write_combined_bytes(p.base as u64, p.size as u64).min(p.size as u64);
        let total = p.counts.take();
        let verdict = Verdict {
            remapped: total[C::MapCalls as usize] + total[C::Dropped as usize] + total[C::CopyMapCalls as usize] > 0 || matches!(p.origin.how, How::Placeholder),
            aliased: alias[i].1 > 0,
            title_address: p.origin.title_address,
            not_wc: wc < p.size as u64,
        };
        let cover = [buf[i], win[i], tex[i], heaps[i], twin[i]];
        if p.size < MIB {
            small_n += 1;
            small_bytes += p.size as u64;
            small_d.iter_mut().zip(d).for_each(|(a, b)| *a += b);
            small_cover.iter_mut().zip(cover).for_each(|(a, b)| *a += b);
        } else {
            let rates = Rates { d: &d, secs, frames };
            let xalloc = p.xalloc.load(Relaxed);
            tracing::info!(
                "pool census {label}: pool {:#x} {:.1} MB, {}, kind {:#x}, flags {:#x}, protect {:#x}, address {}{}; write-combined {:.1} MB; {} parts ({:.1} MB, protect {:#x}); \
                 holds MB: buffer copies {:.1}, windows {:.1}, texture copies {:.1}, descriptor heaps {:.1}, heap twin {:.1}; mapped {} pages, {} shown twice; {}; {}; movable {}{}",
                p.base,
                mb(p.size as u64),
                p.origin.how.name(),
                p.origin.kind,
                p.origin.flags,
                p.origin.protect,
                if p.origin.title_address { "the title's" } else { "ours" },
                if xalloc >> 63 != 0 { format!(", xalloc attributes {:#x} (memory type {})", xalloc & !(1 << 63), xalloc >> 29 & 0xf) } else { String::new() },
                mb(wc),
                p.parts.load(Relaxed),
                mb(p.part_bytes.load(Relaxed)),
                p.part_protect.load(Relaxed),
                mb(cover[0]),
                mb(cover[1]),
                mb(cover[2]),
                mb(cover[3]),
                mb(cover[4]),
                alias[i].0,
                alias[i].1,
                rates.remap(),
                rates.work(),
                if verdict.movable() { "yes" } else { "no" },
                if verdict.movable() {
                    String::new()
                } else {
                    let mut why = Vec::new();
                    if verdict.remapped {
                        why.push("remapped");
                    }
                    if verdict.aliased {
                        why.push("aliased");
                    }
                    if verdict.title_address {
                        why.push("title's address");
                    }
                    if verdict.not_wc {
                        why.push("not all write-combined");
                    }
                    format!(" (blocked: {})", why.join(", "))
                },
            );
            let (parts, map, copy) = {
                let pr = p.protects.lock().unwrap_or_else(|e| e.into_inner());
                let mut parts: HashMap<u32, u64> = HashMap::new();
                for v in pr.parts.values() {
                    *parts.entry(v.1).or_default() += 1;
                }
                (top_values(parts, 4), top_values(pr.map.iter().map(|(&k, &v)| (k, v)), 4), top_values(pr.copy.iter().map(|(&k, &v)| (k, v)), 4))
            };
            tracing::info!(
                "pool census {label}: pool {:#x} shapes: pages per map call {{{}}}; pages per copy-map call {{{}}}; consecutive pages per run in scatter calls {{{}}}; \
                 protection in effect for map calls (since the start, top 4) {map}; for copy-map calls {copy}; protection of the parts the title made (top 4) {parts}; \
                 PC side protection of {}; lazily mapped memory touched (interval): by the title's code {} reads {} writes, by ours or other code {} reads {} writes",
                p.base,
                buckets(&d, C::MapSize0),
                buckets(&d, C::CopySize0),
                buckets(&d, C::RunSize0),
                sample_protects(p.base, p.size),
                d[C::SoftGameRead as usize],
                d[C::SoftGameWrite as usize],
                d[C::SoftOursRead as usize],
                d[C::SoftOursWrite as usize],
            );
        }
        verdicts.push((i, verdict, d));
    }
    if small_n > 0 {
        let rates = Rates { d: &small_d, secs, frames };
        tracing::info!(
            "pool census {label}: {small_n} pools under 1 MiB, {:.2} MB in all; holds MB: buffer copies {:.2}, windows {:.2}, texture copies {:.2}, descriptor heaps {:.2}, heap twin {:.2}; {}; {}",
            mb(small_bytes),
            mb(small_cover[0]),
            mb(small_cover[1]),
            mb(small_cover[2]),
            mb(small_cover[3]),
            mb(small_cover[4]),
            rates.remap(),
            rates.work(),
        );
    }
    let outside = since(&now.outside, before.as_ref().map(|b| &b.outside));
    let rates = Rates { d: &outside, secs, frames };
    tracing::info!(
        "pool census {label}: outside every pool (the host heap's small blocks, other memory, events before a pool was noted): {}; {}; guard faults lost to a full ring {}",
        rates.remap(),
        rates.work(),
        FAULTS_LOST.load(Relaxed),
    );
    let freed = since(&now.freed, before.as_ref().map(|b| &b.freed));
    let rates = Rates { d: &freed, secs, frames };
    tracing::info!(
        "pool census {label}: pools released so far {} ({:.0} MB); counted over the interval for pools since released: {}; {}",
        FREED_POOLS[0].load(Relaxed),
        mb(FREED_POOLS[1].load(Relaxed)),
        rates.remap(),
        rates.work(),
    );
    for line in summary(label, &pools, &verdicts, &outside, &freed) {
        tracing::info!("pool census {label}: {line}");
    }
    for line in reads::lines() {
        tracing::info!("pool census {label}: reads: {line}");
    }
    for line in crate::cardledger::census_lines() {
        tracing::info!("pool census {label}: card memory: {line}");
    }
}

/// The totals line: per kind of pool, write-combined or not, and the pools the
/// planned model could move with their share of the copying and watching.
fn summary(_label: &str, pools: &[Arc<Pool>], verdicts: &[(usize, Verdict, [u64; N])], outside: &[u64; N], freed: &[u64; N]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut by_how = String::new();
    for how in How::ALL {
        let (n, bytes) = pools.iter().filter(|p| p.origin.how == how).fold((0u64, 0u64), |a, p| (a.0 + 1, a.1 + p.size as u64));
        if n > 0 {
            by_how.push_str(&format!("{} {} ({:.0} MB); ", how.name(), n, mb(bytes)));
        }
    }
    let (mut wc, mut other) = (0u64, 0u64);
    for p in pools {
        let w = crate::shadow::write_combined_bytes(p.base as u64, p.size as u64).min(p.size as u64);
        wc += w;
        other += p.size as u64 - w;
    }
    lines.push(format!("summary by kind: {by_how}; write-combined {:.0} MB, not {:.0} MB", mb(wc), mb(other)));
    let mut sum = [0u64; N];
    for (_, _, d) in verdicts {
        sum.iter_mut().zip(d).for_each(|(a, b)| *a += b);
    }
    let all_read: u64 = read_bytes(&sum) + read_bytes(outside) + read_bytes(freed);
    let all_dirty = sum[C::WwDirty as usize] + outside[C::WwDirty as usize] + freed[C::WwDirty as usize];
    let (mut n, mut bytes, mut read, mut dirty) = (0u64, 0u64, 0u64, 0u64);
    let mut blocked = [(0u64, 0u64); 4];
    for (i, v, d) in verdicts {
        let size = pools[*i].size as u64;
        if v.movable() {
            n += 1;
            bytes += size;
            read += read_bytes(d);
            dirty += d[C::WwDirty as usize];
        }
        for (slot, set) in blocked.iter_mut().zip([v.remapped, v.aliased, v.title_address, v.not_wc]) {
            if set {
                slot.0 += 1;
                slot.1 += size;
            }
        }
    }
    let share = |part: u64, whole: u64| if whole == 0 { 0.0 } else { part as f64 * 100.0 / whole as f64 };
    lines.push(format!(
        "summary movable (not remapped, not aliased, address ours, all write-combined): {n} pools, {:.0} MB; {:.1}% of the bytes copied out of title memory, {:.1}% of the dirty pages the kernel reported",
        mb(bytes),
        share(read, all_read),
        share(dirty, all_dirty),
    ));
    lines.push(format!(
        "summary blocked by (a pool may be in several): remapped {} pools {:.0} MB, aliased {} {:.0} MB, the title's address {} {:.0} MB, not all write-combined {} {:.0} MB",
        blocked[0].0,
        mb(blocked[0].1),
        blocked[1].0,
        mb(blocked[1].1),
        blocked[2].0,
        mb(blocked[2].1),
        blocked[3].0,
        mb(blocked[3].1),
    ));
    lines
}

/// A step of a xorshift generator: random enough to pick pages.
fn xorshift(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

/// A seed that differs between runs (never 0).
fn seed(salt: usize) -> u64 {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    (nanos ^ (salt as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)) | 1
}

/// What Windows says of 64 random pages of a pool that are mapped (tried
/// 2,048 times at most, a pool may be mostly unmapped): the protection the
/// PC side really has, by count.
fn sample_protects(base: usize, size: usize) -> String {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery};
    let pages = size / 4096;
    if pages == 0 {
        return "no pages".into();
    }
    let mut rng = seed(base);
    let mut hist: HashMap<u32, u64> = HashMap::new();
    let (mut got, mut tries) = (0, 0);
    while got < 64 && tries < 2048 {
        tries += 1;
        let at = base + (xorshift(&mut rng) as usize % pages) * 4096;
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size; any address may be asked about.
        let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
        if n != 0 && info.State == MEM_COMMIT {
            *hist.entry(info.Protect).or_default() += 1;
            got += 1;
        }
    }
    format!("{got} mapped pages sampled in {tries} tries: {}", top_values(hist, 8))
}

/// The pools `reads` samples: those the census calls movable (as
/// [`Verdict::movable`] does it, but for the pages shown twice: those come
/// of mapping calls, which `remapped` has), and with `windows` the
/// placeholder pools whose reservation protection has the card-facing bit
/// (0x800). Each: base, size, whether it is such a window. At least 1 MiB;
/// movable ones first, then the windows, largest first, as many as `reads`
/// can hold.
fn target_pools(mode: u8) -> Vec<(usize, usize, bool)> {
    let windows = mode >= 2;
    let pools: Vec<Arc<Pool>> = registry().clone();
    let mut out: Vec<(usize, usize, bool)> = Vec::new();
    for p in &pools {
        if p.size < MIB {
            continue;
        }
        let c = p.counts.take();
        let remapped = c[C::MapCalls as usize] + c[C::Dropped as usize] + c[C::CopyMapCalls as usize] > 0 || matches!(p.origin.how, How::Placeholder);
        let wc = crate::shadow::write_combined_bytes(p.base as u64, p.size as u64).min(p.size as u64);
        let movable = !(remapped || p.origin.title_address || wc < p.size as u64);
        let window = windows && matches!(p.origin.how, How::Placeholder) && (p.origin.protect & 0x800 != 0 || mode == 3 && p.size >= 1 << 30);
        if movable || window {
            out.push((p.base, p.size, !movable));
        }
    }
    out.sort_by_key(|&(_, size, window)| (window, std::cmp::Reverse(size)));
    out.truncate(reads::POOLS);
    out
}

static STAGE: AtomicU8 = AtomicU8::new(0);

/// Called once a submission with the other sweeps (`host::sweep`): when the
/// world is reached the counts are noted, 30 and 90 seconds after the first
/// frame of it the census is made, on a thread of its own (it asks Windows
/// and walks the textures).
pub(crate) fn tick() {
    if !on() {
        return;
    }
    let Some(world) = crate::world_since() else { return };
    let secs = world.elapsed().as_secs();
    reads::tick();
    let stage = STAGE.load(Relaxed);
    let next = match stage {
        0 => Some(("", 1)),
        1 if secs >= 30 => Some(("30 s", 2)),
        2 if secs >= 90 => Some(("90 s", 3)),
        _ => None,
    };
    let Some((label, to)) = next else { return };
    if STAGE.compare_exchange(stage, to, Relaxed, Relaxed).is_err() {
        return;
    }
    let _ = std::thread::Builder::new().name("darner-pool-census".into()).spawn(move || {
        if label.is_empty() {
            drain_faults();
            let pools: Vec<Arc<Pool>> = registry().clone();
            *PREV.lock().unwrap_or_else(|e| e.into_inner()) = Some(snapshot(&pools));
            tracing::info!("pool census: counting from the first frame of the world ({} pools noted so far)", pools.len());
        } else {
            census(label);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(base: usize, size: usize) -> Arc<Pool> {
        Arc::new(Pool::new(base, size, Origin { how: How::Committed, kind: 0, flags: 0, protect: 0, title_address: false }))
    }

    fn bases(pools: &[Arc<Pool>]) -> Vec<usize> {
        pools.iter().map(|p| p.base).collect()
    }

    /// Lookup finds the pool holding an address, and nothing in a gap or
    /// past the last end.
    #[test]
    fn lookup_finds_the_pool_holding_an_address() {
        let mut pools = Vec::new();
        for (base, size) in [(0x30_0000, 0x1_0000), (0x10_0000, 0x2_0000), (0x20_0000, 0x1_0000)] {
            assert!(insert(&mut pools, pool(base, size)).is_empty());
        }
        assert_eq!(bases(&pools), [0x10_0000, 0x20_0000, 0x30_0000]);
        assert_eq!(find(&pools, 0x10_0000), Some(0));
        assert_eq!(find(&pools, 0x11_ffff), Some(0));
        assert_eq!(find(&pools, 0x12_0000), None);
        assert_eq!(find(&pools, 0x20_ffff), Some(1));
        assert_eq!(find(&pools, 0x0f_ffff), None);
        assert_eq!(find(&pools, 0x31_0000), None);
        assert_eq!(find(&pools, usize::MAX), None);
    }

    /// Pools that touch each other stay apart: the last byte of one and the
    /// first of the next are each in their own.
    #[test]
    fn adjacent_pools_stay_apart() {
        let mut pools = Vec::new();
        insert(&mut pools, pool(0x10_0000, 0x1_0000));
        insert(&mut pools, pool(0x11_0000, 0x1_0000));
        assert_eq!(pools.len(), 2);
        assert_eq!(find(&pools, 0x10_ffff), Some(0));
        assert_eq!(find(&pools, 0x11_0000), Some(1));
    }

    /// A pool made over addresses of pools never told as released takes their
    /// place; those it overlaps by one byte too, and no other.
    #[test]
    fn a_pool_over_old_ones_replaces_them() {
        let mut pools = Vec::new();
        for base in [0x10_0000, 0x20_0000, 0x30_0000, 0x40_0000] {
            insert(&mut pools, pool(base, 0x1_0000));
        }
        // From the last byte of the first to the first byte of the fourth.
        let gone = insert(&mut pools, pool(0x10_ffff, 0x40_0001 - 0x10_ffff));
        assert_eq!(bases(&gone), [0x10_0000, 0x20_0000, 0x30_0000, 0x40_0000]);
        assert_eq!(bases(&pools), [0x10_ffff]);
        let mut pools = Vec::new();
        for base in [0x10_0000, 0x20_0000, 0x30_0000] {
            insert(&mut pools, pool(base, 0x1_0000));
        }
        let gone = insert(&mut pools, pool(0x18_0000, 0x10_0000));
        assert_eq!(bases(&gone), [0x20_0000]);
        assert_eq!(bases(&pools), [0x10_0000, 0x18_0000, 0x30_0000]);
    }

    /// A pool goes by its base; a range takes the pools that lie wholly in it.
    #[test]
    fn removal_by_base_and_by_range() {
        let mut pools = Vec::new();
        for (base, size) in [(0x10_0000, 0x1_0000), (0x20_0000, 0x4_0000), (0x30_0000, 0x1_0000)] {
            insert(&mut pools, pool(base, size));
        }
        // Not a base: nothing.
        assert!(remove(&mut pools, 0x20_1000, 0).is_empty());
        assert_eq!(bases(&remove(&mut pools, 0x20_0000, 0)), [0x20_0000]);
        assert_eq!(bases(&pools), [0x10_0000, 0x30_0000]);
        // A range that cuts a pool takes nothing of it.
        assert!(remove(&mut pools, 0x10_8000, 0x1_0000).is_empty());
        assert_eq!(bases(&remove(&mut pools, 0x0f_0000, 0x3_0000)), [0x10_0000]);
        assert_eq!(bases(&pools), [0x30_0000]);
        assert!(find(&pools, 0x10_0000).is_none());
    }

    /// What ranges cover of each pool counts every byte once.
    #[test]
    fn coverage_counts_each_byte_once() {
        let mut pools = Vec::new();
        for (base, size) in [(0x1000, 0x1000), (0x3000, 0x2000)] {
            insert(&mut pools, pool(base, size));
        }
        // Two overlapping ranges, one reaching across the gap into the
        // second pool and beyond its end.
        let bytes = covered(&pools, vec![(0x1800, 0x2000), (0x1000, 0x1c00), (0x2800, 0x3400), (0x4f00, 0x6000), (5, 5)]);
        assert_eq!(bytes, [0x1000, 0x400 + 0x100]);
    }

    /// A physical page shown twice counts for the pool of each address.
    #[test]
    fn pages_shown_twice_are_counted_for_each_pool() {
        let mut pools = Vec::new();
        insert(&mut pools, pool(0x100_0000, 4 * PAGE));
        insert(&mut pools, pool(0x200_0000, 4 * PAGE));
        let views = vec![
            // Pages 0 to 2 of section 7 at the first pool; page 1 and 2 again in the second, page 9 of
            // section 8 once.
            (0x100_0000, 3 * PAGE, 7, 0),
            (0x200_0000, 2 * PAGE, 7, 1),
            (0x200_0000 + 2 * PAGE, PAGE, 8, 9),
            // Outside every pool.
            (0x300_0000, PAGE, 7, 0),
        ];
        let (per, (physical, twice)) = alias_counts(&views, &pools);
        // Page 0 of section 7 is at the first pool and outside; pages 1 and 2 at both pools.
        assert_eq!(per, [(3, 3), (3, 2)]);
        assert_eq!((physical, twice), (4, 3));
    }

    /// Pages per call fall in the four buckets, and the protection a call
    /// is counted under is the part's holding the address, else the pool's.
    #[test]
    fn call_shapes_and_the_protection_in_effect() {
        assert_eq!([0, 1, 2, 15, 16, 255, 256, 9999].map(bucket), [0, 0, 1, 1, 2, 2, 3, 3]);
        let p = Pool::new(0x100_0000, 4 * PAGE, Origin { how: How::Placeholder, kind: 0, flags: 0, protect: 0x801, title_address: false });
        p.protects.lock().unwrap().parts.insert(0x100_0000 + PAGE, (0x100_0000 + 2 * PAGE, 0x2404));
        p.note_call_protect(0x100_0000, false);
        p.note_call_protect(0x100_0000 + PAGE, false);
        p.note_call_protect(0x100_0000 + PAGE + 5, false);
        p.note_call_protect(0x100_0000 + 2 * PAGE, true);
        let pr = p.protects.lock().unwrap();
        assert_eq!(pr.map.get(&0x801), Some(&1));
        assert_eq!(pr.map.get(&0x2404), Some(&2));
        assert_eq!(pr.copy.get(&0x801), Some(&1));
        assert_eq!(top_values(pr.map.iter().map(|(&k, &v)| (k, v)), 4), "0x2404 x2, 0x801 x1");
        assert_eq!(top_values(std::iter::empty(), 4), "none");
    }

    /// Rates are differences of the counts over the interval's seconds and frames.
    #[test]
    fn rates_of_a_counted_interval() {
        let c = Counts::new();
        c.add(C::MapPages, 40);
        c.add(C::ReadBuffers, 3 << 20);
        let d = c.take();
        let rates = Rates { d: &d, secs: 2.0, frames: 4.0 };
        assert_eq!(rates.per_s(C::MapPages), 20.0);
        assert!((rates.per_frame_mb(C::ReadBuffers) - 0.75).abs() < 1e-9);
        assert_eq!(since(&d, Some(&d)), [0; N]);
    }
}
