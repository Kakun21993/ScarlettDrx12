//! The title's alias pool as memory the card owns (`DARNER_POOL_OWNED=1`; off by default).
//!
//! Design from CNF-Larp (recklessfish, GPL-3.0-or-later), `crates/larp-gpu/src/regions.rs`
//! (`POOL`, `own`, `owned`) and `crates/larp-gpu/src/shadow.rs` (`owned_copy`); the code here
//! is new.
//!
//! The title keeps its render targets, pass-written textures and pass-lifetime buffers in one
//! reservation: few physical pages under many addresses, resources whose passes do not overlap
//! sharing pages. Its own code neither reads nor writes those bytes. Mirrored like other title
//! memory, every landing of the card's writes into one resource's range marked the pages of
//! every other copy showing them as written, and the next refresh of each read them again.
//!
//! With the switch, a buffer wholly inside the pool gets a host copy in card memory with no CPU
//! side (`crate::shadow`, `Shadow::owned`): made zeroed, never refreshed from title memory, and
//! what the card writes to it is never landed or fetched. Title memory there goes stale; the
//! CPU reads of it that remain are counted here ([`read`], [`left_to_cpu`]), also with the
//! switch off, so one run without it shows the readers.
//!
//! How the title reserves the pool: `XMemVirtualAlloc(0, size, MEM_RESERVE | 64 KiB pages,
//! 0x23, 0x2404)`, the only call with these three arguments ([`POOL`]). One pool at a time: a new
//! reservation of it replaces the last ([`reserved_by_title`]).
//!
//! Textures and render targets are not affected: only buffer copies are made owned.
//!
//! **The host-side layout** (`crate::cardmem::share_pool`, independent of
//! `DARNER_POOL_OWNED`):
//!
//! The title's alias pool on the host: its resources' host copies share
//! memory where the title has them share physical pages.
//!
//! The title's render targets, the other textures its passes write and its
//! pass-lifetime buffers lie in one reservation, the alias pool, whose
//! address pages show few physical pages: resources whose passes do not
//! overlap are given the same pages.
//! A drive as a Series S had 1,739 MiB of addresses over 360 MiB of pages.
//! A host copy of memory of its own for each resource holds what the
//! addresses come to, not what the pages do: 1,072 MiB for the 530
//! resources used in one run, 1,645 for all 644.
//!
//! Here the pool's resources are placed in one heap, and two of them
//! overlap in it only if the title has them share a physical page. That
//! restriction is what makes the title's own records enough: the title
//! takes a resource into use by a barrier from the undefined layout, with
//! the discard flag or a clear behind it for a texture, and at that barrier
//! puts every resource that shares a page with it back to undefined
//! (`crate::barriers` passes them unchanged), which is what D3D12 asks of
//! resources that share memory. Two resources the title does not have
//! share get no such barriers between them, however far apart their passes
//! are, so they never overlap here. The title's pages cannot be followed
//! page by page: it gives a resource pages that are not next to each
//! other, and a placed resource is one range of its heap. So the layer
//! packs them itself under the restriction, which came to 387 MiB for
//! those 530 resources and 476 for the 644.
//!
//! **The members** are the title's objects at addresses in the pool
//! ([`member`], at `crate::resource` `create_at_address`; [`gone`] at their
//! end). The title places the pool and creates every object of it before
//! any is used, at start-up and again at a frame reset, where it frees the
//! reservation and takes a new one.
//!
//! **The layout** of a reservation is made at the first host copy asked
//! for in it ([`texture`], [`buffer`]): each member's size and alignment
//! from the device, the physical pages under it from `darner_hle`
//! (`crate::regions::pool_pages`), the members packed largest first at the
//! lowest offset where everything they would overlap shares a page with
//! them, and a heap of what that comes to. A host whose heaps hold one kind
//! of resource gets a heap for targets, one for other textures and one for
//! buffers. A member made after the layout, or whose description is not
//! the one laid out, gets memory of its own as before (counted).
//!
//! A placed resource holds its heap (private data), so a layout whose
//! reservation the title freed is dropped here and its heap goes with the
//! last resource in it.
//!
//! Sharing is for a card that has no room for a host copy each
//! (`crate::cardmem::share_pool`); with room, nothing here is used.
//!
//! Lock order: [`STATE`] is taken under a texture's own lock
//! (`crate::resource` `hosted`); a buffer's copy asks for its place with no
//! lock of `crate::shadow`'s held. Under it only the reservations' lock
//! (`crate::regions`) is taken, and `darner_hle`'s table of pages is
//! asked without waiting for it. A place is fixed per member and nothing
//! is reserved by asking: a copy made and let go unused (another thread's
//! was stored first) leaves nothing behind.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_FEATURE_D3D12_OPTIONS, D3D12_FEATURE_DATA_D3D12_OPTIONS, D3D12_HEAP_DESC, D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES, D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES, D3D12_HEAP_FLAG_NONE,
    D3D12_HEAP_FLAGS, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_HEAP_TIER_2, ID3D12Heap,
    ID3D12Resource,
};

/// The pool's `XMemVirtualAlloc` arguments: allocation kind, flags, protection.
pub const POOL: (u32, u64, u32) = (0x2040_2000, 0x23, 0x2404);

/// Whether buffers in the pool get owned copies (`DARNER_POOL_OWNED`, on unless `0`, read once).
pub fn on() -> bool {
    crate::toggled!("DARNER_POOL_OWNED")
}

/// The pool's current reservation, `[start, end)`; empty when there is none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Pool {
    start: u64,
    end: u64,
}

impl Pool {
    /// A reservation the title made at `[at, at + len)`: the pool's replaces the current one; one
    /// of ours over the current pool means the pool was given back. Whether the pool changed.
    fn reserve(&mut self, at: u64, len: u64, pool: bool) -> bool {
        let end = at.saturating_add(len);
        if pool {
            let new = Pool { start: at, end };
            let changed = *self != new;
            *self = new;
            return changed;
        }
        if self.end > self.start && at < self.end && end > self.start {
            *self = Pool::default();
            return true;
        }
        false
    }

    /// The reservation at `base` was released. Whether the pool went with it: only a release at
    /// its start (a part of it released alone leaves the rest the pool's).
    fn free(&mut self, base: u64) -> bool {
        if self.end > self.start && base == self.start {
            *self = Pool::default();
            return true;
        }
        false
    }

    /// Whether all of `[at, at + len)` (`len` 0: the byte at `at`) lies in the pool.
    fn holds(&self, at: u64, len: u64) -> bool {
        at >= self.start && at.saturating_add(len.max(1)) <= self.end
    }

    /// How many bytes of `[at, at + len)` lie in the pool.
    fn inside(&self, at: u64, len: u64) -> u64 {
        self.end.min(at.saturating_add(len)).saturating_sub(self.start.max(at))
    }
}

/// The pool, changed under this lock; read lock-free from [`START`] and [`END`] (set after it:
/// the end cleared first, so a reader in between sees no pool or the old one's start).
static POOL_NOW: RwLock<Pool> = RwLock::new(Pool { start: 0, end: 0 });
static START: AtomicU64 = AtomicU64::new(0);
static END: AtomicU64 = AtomicU64::new(0);
/// Whether a pool is reserved now: the one load every test makes while there is none.
static ANY: AtomicBool = AtomicBool::new(false);
/// Whether the title ever reserved one (the frame line says nothing before).
static EVER: AtomicBool = AtomicBool::new(false);

fn pool() -> Pool {
    Pool { start: START.load(Relaxed), end: END.load(Relaxed) }
}

/// Publishes `now` to the lock-free readers (under [`POOL_NOW`]'s write lock).
fn publish(now: &Pool) {
    END.store(0, Relaxed);
    START.store(now.start, Relaxed);
    END.store(now.end, Relaxed);
    ANY.store(now.end > now.start, Relaxed);
}

/// `XMemVirtualAlloc` made `[at, at + len)` with these arguments; `title_placed`: at an address
/// the title chose.
pub fn reserved_by_title(at: usize, len: usize, kind: u32, flags: u64, protect: u32, title_placed: bool) {
    let is_pool = (kind, flags, protect) == POOL;
    // A reservation the title placed itself lies inside one of its own: not a release of the pool.
    if title_placed && !is_pool {
        return;
    }
    if !is_pool && !ANY.load(Relaxed) {
        return;
    }
    let mut now = POOL_NOW.write().unwrap_or_else(|e| e.into_inner());
    if now.reserve(at as u64, len as u64, is_pool) {
        publish(&now);
        if is_pool {
            EVER.store(true, Relaxed);
            tracing::info!(
                base = format_args!("{at:#x}"),
                mb = len >> 20,
                owned = on(),
                "the title's alias pool is reserved (DARNER_POOL_OWNED: its buffers' host copies are the card's own when on)"
            );
        }
    }
}

/// The title released the reservation at `base`.
pub fn freed(base: usize) {
    if !ANY.load(Relaxed) {
        return;
    }
    let mut now = POOL_NOW.write().unwrap_or_else(|e| e.into_inner());
    if now.free(base as u64) {
        publish(&now);
    }
}

/// Whether all of `[at, at + len)` lies in the alias pool now.
#[inline]
pub fn holds(at: u64, len: u64) -> bool {
    ANY.load(Relaxed) && pool().holds(at, len)
}

/// Whether a host copy of `[at, at + len)` is to be the card's own ([`on`] and [`holds`]).
#[inline]
pub(crate) fn owns(at: u64, len: u64) -> bool {
    on() && holds(at, len)
}

/// Host copies in the pool now (count, bytes), and of them owned ones.
static COPIES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static OWNED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn count(of: &[AtomicU64; 2], len: u64, made: bool) {
    if made {
        of[0].fetch_add(1, Relaxed);
        of[1].fetch_add(len, Relaxed);
    } else {
        of[0].fetch_sub(1, Relaxed);
        of[1].fetch_sub(len, Relaxed);
    }
}

/// A host copy of `len` bytes in the pool was made (`made`) or let go.
pub(crate) fn copy_made(len: u64, made: bool) {
    count(&COPIES, len, made);
}

/// An owned copy of `len` bytes was made (`made`) or let go.
pub(crate) fn owned_made(len: u64, made: bool) {
    count(&OWNED, len, made);
}

/// Since the last line: refreshes of owned copies left out (asks, bytes asked); bytes refreshed
/// into other copies in the pool (calls, bytes copied); writes declared for copies in the pool
/// (calls, bytes; left out for owned ones); bytes landed into pool memory (calls, bytes).
static STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
const ASKED: usize = 0;
const REFRESHED: usize = 2;
const DECLARED: usize = 4;
const LANDED: usize = 6;

fn add(at: usize, bytes: u64) {
    STATS[at].fetch_add(1, Relaxed);
    STATS[at + 1].fetch_add(bytes, Relaxed);
}

/// A refresh of an owned copy, `len` bytes asked, left out.
pub(crate) fn refresh_left_out(len: u64) {
    add(ASKED, len);
}

/// A refresh of a copy in the pool (not owned) copied `bytes`.
pub(crate) fn refreshed(bytes: u64) {
    if bytes != 0 {
        add(REFRESHED, bytes);
    }
}

/// Shaders or card copies were declared to write `len` bytes of a copy in the pool.
pub(crate) fn declared(len: u64) {
    add(DECLARED, len);
}

/// A landing wrote `bytes` of the card's writes into title memory of a copy in the pool.
pub(crate) fn landed(bytes: u64) {
    if bytes != 0 {
        add(LANDED, bytes);
    }
}

/// Reads of pool memory by Darner's CPU, by the source line that asked: slots claimed by a
/// compare-exchange on the location's address, never freed (as `crate::rebar_pool`'s).
const SITES: usize = 64;
static SITE_KEY: [AtomicUsize; SITES] = [const { AtomicUsize::new(0) }; SITES];
static SITE_STATS: [[AtomicU64; 2]; SITES] = [const { [const { AtomicU64::new(0) }; 2] }; SITES];
static READS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Darner's CPU read `len` bytes at `at` (`crate::host::copy_mapped`), for `site`: counted if
/// any of it is in the pool.
#[inline]
pub(crate) fn read(at: usize, len: usize, site: &'static std::panic::Location<'static>) {
    if !ANY.load(Relaxed) {
        return;
    }
    let bytes = pool().inside(at as u64, len as u64);
    if bytes == 0 {
        return;
    }
    READS[0].fetch_add(1, Relaxed);
    READS[1].fetch_add(bytes, Relaxed);
    let key = site as *const _ as usize;
    let first = (key >> 3) % SITES;
    for k in 0..SITES {
        let i = (first + k) % SITES;
        let now = SITE_KEY[i].load(Relaxed);
        if now == key || now == 0 && SITE_KEY[i].compare_exchange(0, key, Relaxed, Relaxed).map_or_else(|v| v == key, |_| true) {
            SITE_STATS[i][0].fetch_add(1, Relaxed);
            SITE_STATS[i][1].fetch_add(bytes, Relaxed);
            return;
        }
    }
}

/// The sites that read most since the last line, by bytes.
fn top_sites(frames: f64, most: usize) -> String {
    let mut rows: Vec<(u64, u64, String)> = (0..SITES)
        .filter_map(|i| {
            let key = SITE_KEY[i].load(Relaxed);
            let calls = SITE_STATS[i][0].swap(0, Relaxed);
            let bytes = SITE_STATS[i][1].swap(0, Relaxed);
            // SAFETY: keys are addresses of `&'static Location`s stored by `read`.
            let site = (key != 0 && bytes != 0).then(|| unsafe { &*(key as *const std::panic::Location<'static>) })?;
            Some((bytes, calls, format!("{}:{}", site.file().rsplit(['\\', '/']).next().unwrap_or(""), site.line())))
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    rows.iter()
        .take(most)
        .map(|(b, c, s)| format!("{s} {:.1} calls {:.1} KB", *c as f64 / frames, *b as f64 / frames / 1024.0))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Title copies and fills whose source is an owned copy and that steps on the card left to the
/// CPU, by why, since the last line.
static LEFT: Mutex<Vec<(&'static str, u64)>> = Mutex::new(Vec::new());

/// `n` steps reading an owned copy were left to the CPU, for `why`.
pub(crate) fn left_to_cpu(why: &'static str, n: u64) {
    if n == 0 {
        return;
    }
    let mut left = LEFT.lock().unwrap_or_else(|e| e.into_inner());
    match left.iter_mut().find(|(w, _)| *w == why) {
        Some((_, count)) => *count += n,
        None => left.push((why, n)),
    }
}

/// The frame line, once a second (called before submissions, beside `crate::page_backing::tick`).
pub(crate) fn tick() {
    static LAST: Mutex<Option<(u64, Instant)>> = Mutex::new(None);
    if !EVER.load(Relaxed) {
        return;
    }
    let frame = crate::frame::current();
    let now = Instant::now();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let (since, at) = last.get_or_insert((frame, now));
    if now.duration_since(*at) < Duration::from_secs(1) {
        return;
    }
    let frames = frame.saturating_sub(*since).max(1) as f64;
    *since = frame;
    *at = now;
    drop(last);
    let p = pool();
    let mb = |b: u64| b as f64 / f64::from(1 << 20);
    let s: Vec<u64> = STATS.iter().map(|s| s.swap(0, Relaxed)).collect();
    let per = |i: usize| s[i] as f64 / frames;
    let reads = (READS[0].swap(0, Relaxed) as f64 / frames, READS[1].swap(0, Relaxed) as f64 / frames / 1024.0);
    let left: Vec<String> = std::mem::take(&mut *LEFT.lock().unwrap_or_else(|e| e.into_inner()))
        .into_iter()
        .map(|(why, n)| format!("{:.1} {why}", n as f64 / frames))
        .collect();
    tracing::info!(
        "alias pool (DARNER_POOL_OWNED={}): {:.0} MB at {:#x}; host copies in it {} ({:.1} MB), owned copies {} ({:.1} MB); per frame: \
         refreshes left out {:.1} ({:.2} MB asked), refreshes of other copies in it {:.1} ({:.2} MB copied), \
         writes declared {:.1} ({:.2} MB; landings left out for owned copies), landed into it {:.1} ({:.2} MB), \
         CPU reads of pool memory {:.1} ({:.1} KB) [{}], copies left to the CPU that read an owned copy [{}]",
        u8::from(on()),
        mb(p.end - p.start),
        p.start,
        COPIES[0].load(Relaxed),
        mb(COPIES[1].load(Relaxed)),
        OWNED[0].load(Relaxed),
        mb(OWNED[1].load(Relaxed)),
        per(ASKED),
        mb(s[ASKED + 1]) / frames,
        per(REFRESHED),
        mb(s[REFRESHED + 1]) / frames,
        per(DECLARED),
        mb(s[DECLARED + 1]) / frames,
        per(LANDED),
        mb(s[LANDED + 1]) / frames,
        reads.0,
        reads.1,
        top_sites(frames, 4),
        left.join(", "),
    );
}

// ---- The host-side layout of the pool (`crate::cardmem::share_pool`).


const PAGE: usize = 64 << 10;

/// A title object at an address of the pool.
struct Member {
    /// The object (several may be made at one address; the last is the
    /// member).
    object: usize,
    /// The end of its title memory.
    end: usize,
    /// Its host copy's description (a buffer's: its bytes on 64 KiB), and
    /// the formats a texture's host copy is made castable to
    /// (`crate::formatviews::casts_for`).
    desc: D3D12_RESOURCE_DESC,
    casts: Box<[u32]>,
}

/// Where a member's host copy lies.
struct Place {
    heap: usize,
    offset: u64,
    desc: D3D12_RESOURCE_DESC,
}

/// A reservation's layout.
struct Layout {
    range: (usize, usize),
    /// Which placement of the pool it is of
    /// (`crate::regions::pool_placements`).
    placement: u64,
    heaps: Vec<ID3D12Heap>,
    places: HashMap<usize, Place>,
}

#[derive(Default)]
struct State {
    /// By address.
    members: BTreeMap<usize, Member>,
    layouts: Vec<Layout>,
    /// Reservations (with their placement) no heap could be made for: not
    /// tried again.
    refused: Vec<(usize, usize, u64)>,
}
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for State {}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state() -> std::sync::MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

// Since the start.
const LAID_OUT: usize = 0;
const PLACED_TEXTURES: usize = 1;
const PLACED_BUFFERS: usize = 2;
/// A host copy asked for at a pool address that the layout does not have
/// (made after it), and one whose description is not the one laid out.
const LATE: usize = 3;
const UNLIKE: usize = 4;
/// The pages could not be asked without waiting; a heap was refused; a
/// placement was refused (the caller then makes the copy on its own).
const BUSY: usize = 5;
const NO_HEAP: usize = 6;
const REFUSED: usize = 7;
const COUNTS: usize = 8;
static COUNT: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];
/// Of the layout made last: members, the bytes of a host copy each, the
/// heaps' bytes.
static LAST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// The title made `object`, of host description `desc`, at `[address,
/// end)` (a buffer's: its bytes on 64 KiB): a member, if the address is in
/// the pool.
/// `casts`: the formats a texture's host copy is made castable to.
pub(crate) fn member(object: usize, address: usize, end: usize, desc: D3D12_RESOURCE_DESC, casts: Box<[u32]>) {
    if crate::regions::pool_range_of(address).is_none() {
        return;
    }
    state().get_or_insert_with(State::default).members.insert(address, Member { object, end, desc, casts });
}

/// `object` at `address` ended.
pub(crate) fn gone(object: usize, address: usize) {
    let mut g = state();
    let Some(s) = g.as_mut() else { return };
    if s.members.get(&address).is_some_and(|m| m.object == object) {
        s.members.remove(&address);
    }
}

/// Where the host copy of the texture at `address`, of host description
/// `desc`, is placed: the heap and the offset. `None`: it is made with
/// memory of its own.
pub(crate) fn texture(address: usize, desc: &D3D12_RESOURCE_DESC) -> Option<(ID3D12Heap, u64)> {
    let found = place(address, desc);
    if found.is_some() {
        COUNT[PLACED_TEXTURES].fetch_add(1, Relaxed);
    }
    found
}

/// As [`texture`], for the host copy of the buffer at `address` of `size`
/// bytes (on 64 KiB).
pub(crate) fn buffer(address: usize, size: u64) -> Option<(ID3D12Heap, u64)> {
    let found = place(address, &buffer_desc(size));
    if found.is_some() {
        COUNT[PLACED_BUFFERS].fetch_add(1, Relaxed);
    }
    found
}

/// A placement the host refused: the caller made the copy on its own.
pub(crate) fn refused() {
    COUNT[REFUSED].fetch_add(1, Relaxed);
}

/// `resource`, placed in `heap`, holds it until the host destroys it.
/// `false` where it cannot be made to (said once): the caller lets the
/// resource go and makes the copy on its own.
pub(crate) fn hold(resource: &ID3D12Resource, heap: &ID3D12Heap) -> bool {
    // {8E0B2F64-6C1D-4E57-9A33-51D0C7A4E2B9}
    const KEY: windows::core::GUID = windows::core::GUID::from_u128(0x8e0b2f64_6c1d_4e57_9a33_51d0c7a4e2b9);
    // SAFETY: a plain call on a live object; the host takes a reference of
    // its own to the heap and releases it when it destroys the resource.
    match unsafe { resource.SetPrivateDataInterface(&KEY, heap) } {
        Ok(()) => true,
        Err(e) => {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| tracing::warn!(error = %e, "alias pool: a resource placed in its heap could not be made to hold the heap: made on its own (said once)"));
            false
        }
    }
}

/// The description of a host buffer of `size` bytes, as
/// `Host::uav_buffer_from` makes it.
pub(crate) fn buffer_desc(size: u64) -> D3D12_RESOURCE_DESC {
    use windows::Win32::Graphics::Direct3D12::{D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_TEXTURE_LAYOUT_ROW_MAJOR};
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    }
}

fn same(a: &D3D12_RESOURCE_DESC, b: &D3D12_RESOURCE_DESC) -> bool {
    (a.Dimension, a.Width, a.Height, a.DepthOrArraySize, a.MipLevels, a.Format, a.SampleDesc.Count, a.SampleDesc.Quality, a.Flags)
        == (b.Dimension, b.Width, b.Height, b.DepthOrArraySize, b.MipLevels, b.Format, b.SampleDesc.Count, b.SampleDesc.Quality, b.Flags)
}

fn place(address: usize, desc: &D3D12_RESOURCE_DESC) -> Option<(ID3D12Heap, u64)> {
    let range = crate::regions::pool_range_of(address)?;
    if !crate::cardmem::share_pool() {
        return None;
    }
    let placement = crate::regions::pool_placements();
    let mut g = state();
    let s = g.as_mut()?;
    if !s.layouts.iter().any(|l| l.range == range && l.placement == placement) {
        // The layouts of placements before this one go, and of reservations
        // the title freed: their heaps stay with what is still placed in
        // them.
        let live = crate::regions::pool_ranges();
        s.layouts.retain(|l| l.placement == placement && live.contains(&l.range));
        s.refused.retain(|r| r.2 == placement && live.contains(&(r.0, r.1)));
        if s.refused.contains(&(range.0, range.1, placement)) {
            return None;
        }
        match lay_out(&s.members, range, placement) {
            Ok(layout) => s.layouts.push(layout),
            Err(Why::Busy) => {
                COUNT[BUSY].fetch_add(1, Relaxed);
                return None;
            }
            Err(Why::NoHeap) => {
                COUNT[NO_HEAP].fetch_add(1, Relaxed);
                s.refused.push((range.0, range.1, placement));
                return None;
            }
        }
    }
    let layout = s.layouts.iter().find(|l| l.range == range && l.placement == placement)?;
    let Some(place) = layout.places.get(&address) else {
        COUNT[LATE].fetch_add(1, Relaxed);
        return None;
    };
    if !same(&place.desc, desc) {
        COUNT[UNLIKE].fetch_add(1, Relaxed);
        return None;
    }
    Some((layout.heaps[place.heap].clone(), place.offset))
}

enum Why {
    Busy,
    NoHeap,
}

/// Which heap a resource of `desc` goes in on a host whose heaps hold one
/// kind: targets, other textures, buffers.
fn kind(desc: &D3D12_RESOURCE_DESC) -> usize {
    if desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        2
    } else if (desc.Flags & (D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL)).0 != 0 {
        0
    } else {
        1
    }
}

/// The layout of reservation `range`, the pool's `placement`th, for
/// `members` (module comment).
fn lay_out(members: &BTreeMap<usize, Member>, range: (usize, usize), placement: u64) -> Result<Layout, Why> {
    let host = crate::host::host().ok_or(Why::NoHeap)?;
    let pages = crate::regions::pool_pages(range.0, range.1).ok_or(Why::Busy)?;
    // (The pages come in address order.)
    let under = |from: usize, to: usize| {
        let first = pages.partition_point(|p| p.0 < from & !(PAGE - 1));
        pages[first..].iter().take_while(move |p| p.0 < to).map(|p| p.1)
    };
    struct One {
        address: usize,
        desc: D3D12_RESOURCE_DESC,
        size: u64,
        alignment: u64,
        heap: usize,
    }
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
    // SAFETY: a plain query into a structure of the size given.
    let one_heap = unsafe {
        host.device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS,
            (&raw mut options).cast(),
            size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS>() as u32,
        )
    }
    .is_ok()
        && options.ResourceHeapTier.0 >= D3D12_RESOURCE_HEAP_TIER_2.0;
    let mut ones: Vec<One> = Vec::new();
    let mut by_page: HashMap<[usize; 2], Vec<usize>> = HashMap::new();
    for (&address, m) in members.range(range.0..range.1) {
        // One the title gave no pages has no memory of the pool's.
        let mut any = false;
        for page in under(address, m.end) {
            by_page.entry(page).or_default().push(ones.len());
            any = true;
        }
        if !any {
            continue;
        }
        let (size, alignment) = if m.desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
            (m.desc.Width.next_multiple_of(PAGE as u64), PAGE as u64)
        } else {
            // SAFETY: a plain query on a live device.
            let info = unsafe { host.device.GetResourceAllocationInfo(0, &[m.desc]) };
            if info.SizeInBytes == u64::MAX || info.Alignment == 0 {
                by_page.values_mut().for_each(|v| v.retain(|&i| i != ones.len()));
                continue;
            }
            // What it takes made castable, where the host says: no less
            // than that.
            let castable = castable_info(host, &m.desc, &m.casts);
            (
                info.SizeInBytes.max(castable.map_or(0, |c| c.0)),
                info.Alignment.max(castable.map_or(0, |c| c.1)).max(PAGE as u64),
            )
        };
        ones.push(One { address, desc: m.desc, size, alignment, heap: if one_heap { 0 } else { kind(&m.desc) } });
    }
    let mut shares: Vec<Vec<bool>> = vec![vec![false; ones.len()]; ones.len()];
    for there in by_page.values() {
        for &i in there {
            for &j in there {
                shares[i][j] = i != j;
            }
        }
    }
    // Largest first, each at the lowest offset (0, or the end of one
    // placed) where everything placed that it would overlap shares a page
    // with it.
    let mut order: Vec<usize> = (0..ones.len()).collect();
    order.sort_by_key(|&i| (std::cmp::Reverse(ones[i].size), ones[i].address));
    let heaps_n = if one_heap { 1 } else { 3 };
    let mut placed: Vec<Vec<(u64, u64, usize)>> = vec![Vec::new(); heaps_n];
    let mut ends: Vec<Vec<u64>> = vec![vec![0]; heaps_n];
    let mut offsets = vec![0u64; ones.len()];
    for &i in &order {
        let one = &ones[i];
        let there = &mut placed[one.heap];
        let at = ends[one.heap]
            .iter()
            .map(|&end| end.next_multiple_of(one.alignment))
            .find(|&at| there.iter().all(|&(from, to, j)| to <= at || from >= at + one.size || shares[i][j]))
            .unwrap_or(0);
        offsets[i] = at;
        there.push((at, at + one.size, i));
        let end = at + one.size;
        let ends = &mut ends[one.heap];
        if let Err(spot) = ends.binary_search(&end) {
            ends.insert(spot, end);
        }
    }
    let flags: [D3D12_HEAP_FLAGS; 3] = if one_heap {
        [D3D12_HEAP_FLAG_NONE; 3]
    } else {
        [D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES, D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES, D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS]
    };
    let mut heaps: Vec<ID3D12Heap> = Vec::new();
    let mut held = 0u64;
    for (n, there) in placed.iter().enumerate() {
        let top = there.iter().map(|p| p.1).max().unwrap_or(0).max(PAGE as u64).next_multiple_of(PAGE as u64);
        let alignment = there.iter().map(|p| ones[p.2].alignment).max().unwrap_or(PAGE as u64);
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: top.next_multiple_of(alignment),
            Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Alignment: alignment,
            Flags: flags[n],
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation.
        let made = unsafe { host.device.CreateHeap(&desc, &mut heap) };
        let Some(heap) = made.as_ref().ok().and(heap) else {
            tracing::warn!(
                error = ?made.err(),
                bytes = desc.SizeInBytes,
                "alias pool: no heap for its host copies: each gets memory of its own"
            );
            return Err(Why::NoHeap);
        };
        crate::hostmem::heap(crate::hostmem::Pool::AliasPool, &heap);
        crate::host::name(&heap, || format!("the alias pool {:#x}+{:#x}, heap {n}", range.0, range.1 - range.0));
        held += desc.SizeInBytes;
        heaps.push(heap);
    }
    let own: u64 = ones.iter().map(|o| o.size).sum();
    COUNT[LAID_OUT].fetch_add(1, Relaxed);
    LAST[0].store(ones.len() as u64, Relaxed);
    LAST[1].store(own, Relaxed);
    LAST[2].store(held, Relaxed);
    tracing::debug!(
        "alias pool: {:#x}+{:#x} laid out on the host: {} members of {} with pages under them, {} MB with memory of its \
         own each, {} MB in {} heap(s), members overlapping only where the title has them share a page",
        range.0,
        range.1 - range.0,
        ones.len(),
        members.range(range.0..range.1).count(),
        own >> 20,
        held >> 20,
        heaps.len(),
    );
    let places = ones
        .iter()
        .enumerate()
        .map(|(i, o)| (o.address, Place { heap: o.heap, offset: offsets[i], desc: o.desc }))
        .collect();
    Ok(Layout { range, placement, heaps, places })
}

/// The size and alignment of a texture of `desc` made castable to `casts`,
/// where there are any and the host has the call that says.
fn castable_info(host: &crate::host::Host, desc: &D3D12_RESOURCE_DESC, casts: &[u32]) -> Option<(u64, u64)> {
    use windows::Win32::Graphics::Direct3D12::{D3D12_MIP_REGION, D3D12_RESOURCE_DESC1, ID3D12Device12};
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
    use windows::core::Interface;
    if casts.is_empty() {
        return None;
    }
    let device: ID3D12Device12 = host.device.cast().ok()?;
    let desc1 = D3D12_RESOURCE_DESC1 {
        Dimension: desc.Dimension,
        Alignment: desc.Alignment,
        Width: desc.Width,
        Height: desc.Height,
        DepthOrArraySize: desc.DepthOrArraySize,
        MipLevels: desc.MipLevels,
        Format: desc.Format,
        SampleDesc: desc.SampleDesc,
        Layout: desc.Layout,
        Flags: desc.Flags,
        SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
    };
    let formats: Vec<DXGI_FORMAT> = casts.iter().map(|&f| DXGI_FORMAT(f as i32)).collect();
    let (count, list) = (formats.len() as u32, formats.as_ptr());
    // SAFETY: one description, its one list of `count` formats.
    let info = unsafe { device.GetResourceAllocationInfo3(0, 1, &desc1, Some(&count), Some(&list), None) };
    (info.SizeInBytes != u64::MAX && info.Alignment != 0).then_some((info.SizeInBytes, info.Alignment))
}

/// The diagnostics report's line.
#[cfg(feature = "diagnostics")]
pub(crate) fn report() {
    let c: [u64; COUNTS] = std::array::from_fn(|i| COUNT[i].load(Relaxed));
    let members = state().as_ref().map_or(0, |s| s.members.len());
    tracing::debug!(
        "memory of the alias pool, shared on the host (on: {}): {members} title objects in it now; layouts made {}, the last \
         of {} members, {} MB with memory of its own each, {} MB in its heaps; host copies placed in a heap since the start: \
         {} textures, {} buffers; made with memory of their own: {} not in the layout (made after it), {} of another \
         description than laid out, {} whose placement the host refused (each expected 0); layouts put off because the \
         pages' table was busy {}, heaps refused {}",
        u8::from(crate::cardmem::share_pool()),
        c[LAID_OUT],
        LAST[0].load(Relaxed),
        LAST[1].load(Relaxed) >> 20,
        LAST[2].load(Relaxed) >> 20,
        c[PLACED_TEXTURES],
        c[PLACED_BUFFERS],
        c[LATE],
        c[UNLIKE],
        c[REFUSED],
        c[BUSY],
        c[NO_HEAP],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_pool_reservation_replaces_the_last() {
        let mut p = Pool::default();
        assert!(!p.holds(0x1000, 16));
        assert!(p.reserve(0x10_0000, 0x10_0000, true));
        assert!(p.holds(0x10_0000, 0x10_0000));
        assert!(p.holds(0x18_0000, 0));
        assert!(!p.holds(0xF_FFFF, 2));
        assert!(!p.holds(0x1F_FFFF, 2));
        assert!(p.reserve(0x40_0000, 0x1000, true));
        assert!(!p.holds(0x10_0000, 16));
        assert!(p.holds(0x40_0000, 0x1000));
        assert!(!p.reserve(0x40_0000, 0x1000, true), "the same reservation again changes nothing");
    }

    #[test]
    fn a_release_or_a_reservation_over_it_ends_the_pool() {
        let mut p = Pool::default();
        p.reserve(0x10_0000, 0x10_0000, true);
        assert!(!p.free(0x30_0000), "another reservation's release");
        assert!(!p.free(0x18_0000), "a part of it released alone");
        assert!(p.free(0x10_0000));
        assert!(!p.holds(0x10_0000, 1));
        p.reserve(0x10_0000, 0x10_0000, true);
        assert!(!p.reserve(0x20_0000, 0x1000, false), "beside it");
        assert!(p.reserve(0x1F_0000, 0x2_0000, false), "over its end");
        assert!(!p.holds(0x10_0000, 1));
    }

    #[test]
    fn bytes_inside_are_cut_to_the_pool() {
        let mut p = Pool::default();
        assert_eq!(p.inside(0, 100), 0);
        p.reserve(0x1000, 0x1000, true);
        assert_eq!(p.inside(0x800, 0x1000), 0x800);
        assert_eq!(p.inside(0x1800, 0x1000), 0x800);
        assert_eq!(p.inside(0x1100, 0x10), 0x10);
        assert_eq!(p.inside(0x2000, 0x10), 0);
    }
}
