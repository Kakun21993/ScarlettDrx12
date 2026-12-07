//! The title's streaming pager replaced by an arena of ours
//! (`DARNER_STREAM_ARENA=unsafe`: `=1` is refused, [`refused`] says why;
//! ported from the port source's `pager.rs`, GPL-3.0 as ours).
//!
//! **What it replaces.** The title's pager hands streamed resources address
//! ranges in two windows (A for the CPU, B for the GPU) and maps pages of a
//! physical pool under them (`XMemAllocatePhysicalPages`,
//! `XMemMapPhysicalPages`): the pool, about 6 GB, is committed whole and
//! stays resident, and the windows are ~85,000 views of 64 KiB. Here
//! `xmem_pager_init` reserves one arena of plain, write-watched title
//! memory, published as both windows, and the pager's entry points are
//! replaced whole: a hand-out commits its pages (64 KiB blocks from a buddy
//! allocator, 4 KiB slots in shared 64 KiB pages for small chunks), a
//! release decommits them. The process then holds what the title has
//! streamed in, not the pool. No pool and no views: the GPU side sees the
//! arena as any watched title memory (`darner_gpu::title_memory_allocated`
//! after a commit, `title_memory_freed` before a decommit).
//!
//! **The budget.** The title's counter `g_mem_stream_pool_used` is kept as
//! its pager keeps it, under its own lock (`g_xmem_pager_lock`, through its
//! lock functions): a block adds its chunk's size rounded to 64 KiB, a new
//! small page adds 64 KiB, an emptied one takes it back; a map that does not
//! fit under `g_mem_stream_pool_budget` is refused and sets
//! `g_mem_stream_starved`. The peak is kept.
//!
//! **Reads in flight.** A block given back while a storage read still
//! writes it rests until the read is done
//! (`crate::modules::dstorage::destination_in_flight`).
//!
//! **Checks.** Every hand-out comes from free space, and every release is
//! checked against what is live there; one that does not match is refused
//! and said loudly ([`breach`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

/// The pager's page and a small page's slot.
pub const PAGE: usize = 64 << 10;
const SLOT: usize = 4 << 10;
/// The smallest chunk that gets a block of its own (the title's
/// `xmem_pager_alloc_resource_map`: 0 to 61441 bytes get slots).
const BIG: u64 = 61442;
/// Orders of the buddy allocator: blocks of 1 to 2^MAX_ORDER pages.
const MAX_ORDER: usize = 20;

/// Where the title keeps what the allocator works with: addresses in its
/// image.
#[derive(Clone, Copy, Debug)]
pub struct Title {
    pub lock: usize,
    pub lock_fn: usize,
    pub unlock_fn: usize,
    pub used: usize,
    pub budget: usize,
    pub starved: usize,
    pub peak: usize,
}

static TITLE: OnceLock<Title> = OnceLock::new();
/// The arena's start and length, from [`open`].
static ARENA: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];
/// Whether the pager was replaced ([`install`]).
static ON: AtomicBool = AtomicBool::new(false);

/// Whether the arena is to be placed: only `DARNER_STREAM_ARENA=unsafe`, which crashes the
/// title (see [`refused`]).
pub fn wanted() -> bool {
    std::env::var_os("DARNER_STREAM_ARENA").is_some_and(|v| v == "unsafe")
}

/// Whether `DARNER_STREAM_ARENA=1` asked for the arena and it is refused: Darner has no compiled port of
/// the port source's mip streaming replacements, and the title's mip streaming does not take its
/// pages through the replaced entry points. With the arena placed, the title's own
/// `xmem_pager_init` never runs, so the pool's page table it builds (its pointer at title
/// +0x71bfb08, 0x30 bytes past the pager's lock at +0x71bfad8) stays null; the first mip
/// residency job that maps pool pages for a texture's levels reads through it (log
/// darner-play-20261207-163805: title+0x523885b `mov rax, [title+0x71bfb08]; mov rdx,
/// [rax+rdi*8]`, read of 0x0, 10 s after the arena opened, called from the xmem stream code at
/// title+0x221ba33 under the mip functions at title+0x43c4839, beside `tex_mip_commit_levels_q`
/// at +0x43c4850). The port source replaces those functions whole (its `apps/*/src/mips.rs`
/// `install`: `tex_mip_residency_update_q` and 22 more, levels held under handles of its
/// `crates/*-gpu/src/mips.rs`), so no title code reads the pool's table there.
/// Darner has that file as `apps/darner/src/mips.rs`, not compiled: it needs `darner_gpu::mips`,
/// cut in the merge (`apps/darner/src/main.rs`). Porting that module and installing the
/// replacements after the pager's is what makes the arena safe.
/// `DARNER_STREAM_ARENA=unsafe` places the arena anyway (to see that crash).
pub fn refused() -> bool {
    std::env::var_os("DARNER_STREAM_ARENA").is_some_and(|v| v == "1")
}

/// Whether the pager is replaced (the arena serves streamed memory).
pub fn on() -> bool {
    ON.load(Relaxed)
}

/// The pager's entry points were replaced; `title` is where the title keeps
/// its lock and counters. Call before the title runs.
pub fn install(title: Title) {
    let _ = TITLE.set(title);
    ON.store(true, Relaxed);
}

/// The arena `[base, base + len)` was reserved (in place of
/// `xmem_pager_init`): hand-outs come from it from now on.
pub fn open(base: usize, len: usize) {
    let pages = (len / PAGE) as u32;
    ARENA[0].store(base, Relaxed);
    ARENA[1].store(pages as usize * PAGE, Relaxed);
    *state() = Some(State::new(base, pages));
    tracing::info!(
        base = format_args!("{base:#x}"),
        mb = (pages as usize * PAGE) >> 20,
        "stream arena: the title's pager is replaced; streamed memory is committed as it is handed out \
         (DARNER_STREAM_ARENA=unsafe)"
    );
}

fn title() -> &'static Title {
    TITLE.get().expect("the arena is installed before the title runs")
}

/// The title's lock, held while this lives.
struct Locked(&'static Title);

impl Locked {
    fn take() -> Locked {
        let t = title();
        // SAFETY: the title's lock function on its lock, as its pager calls it.
        let lock: extern "system" fn(usize) = unsafe { std::mem::transmute(t.lock_fn) };
        lock(t.lock);
        Locked(t)
    }
    fn used(&self) -> u64 {
        // SAFETY: the title's counter, eight bytes in its image, written under this lock.
        unsafe { (self.0.used as *const u64).read_volatile() }
    }
    fn set_used(&self, v: u64) {
        // SAFETY: as above.
        unsafe { (self.0.used as *mut u64).write_volatile(v) }
    }
    fn budget(&self) -> u64 {
        // SAFETY: as above.
        unsafe { (self.0.budget as *const u64).read_volatile() }
    }
    fn starve(&self) {
        // SAFETY: the title's flag, a byte in its image.
        unsafe { (self.0.starved as *mut u8).write_volatile(1) }
    }
    fn peak(&self) {
        let used = self.used();
        // SAFETY: the title's peak, eight bytes in its image.
        unsafe {
            let peak = self.0.peak as *mut u64;
            if peak.read_volatile() < used {
                peak.write_volatile(used);
            }
        }
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        // SAFETY: as in `take`.
        let unlock: extern "system" fn(usize) = unsafe { std::mem::transmute(self.0.unlock_fn) };
        unlock(self.0.lock);
    }
}

/// What a block was handed out for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// A resource map's virtual chunk: the CPU's.
    Cpu,
    /// A physical chunk: the GPU's.
    Gpu,
}

#[derive(Clone, Copy, Debug)]
struct Block {
    order: u8,
    kind: Kind,
    /// Its first pages that are committed: its chunk's.
    committed: u32,
}

/// A small page: whether it holds GPU chunks, and which of its 16 slots are
/// handed out.
#[derive(Clone, Copy, Debug)]
struct Small {
    gpu: bool,
    used: u16,
}

/// The longest run of free slots in a small page's bitmap: start and length.
fn longest_free(used: u16) -> (u32, u32) {
    let (mut best, mut at, mut run) = ((0, 0), 0, 0);
    for slot in 0..16 {
        if used >> slot & 1 == 0 {
            if run == 0 {
                at = slot;
            }
            run += 1;
            if run > best.1 {
                best = (at, run);
            }
        } else {
            run = 0;
        }
    }
    best
}

/// The first run of `n` free slots in a small page's bitmap.
fn first_fit(used: u16, n: u32) -> Option<u32> {
    let mask = ((1u32 << n) - 1) as u16;
    (0..=16 - n).find(|&slot| used & (mask << slot) == 0)
}

/// The buddy allocator over the arena's pages: free blocks by order, each
/// at a page aligned to its size.
struct Buddy {
    free: Vec<BTreeSet<u32>>,
}

impl Buddy {
    fn new(pages: u32) -> Buddy {
        let mut free = vec![BTreeSet::new(); MAX_ORDER + 1];
        let mut at = 0u32;
        while at < pages {
            let order = (0..=MAX_ORDER as u32)
                .rev()
                .find(|&k| at % (1 << k) == 0 && at as u64 + (1u64 << k) <= pages as u64)
                .unwrap_or(0);
            free[order as usize].insert(at);
            at += 1 << order;
        }
        Buddy { free }
    }

    /// A block of 2^`order` pages: the lowest free one that fits.
    fn take(&mut self, order: usize) -> Option<u32> {
        let (mut k, at) =
            (order..=MAX_ORDER).filter_map(|k| Some((k, *self.free[k].first()?))).min_by_key(|&(_, at)| at)?;
        self.free[k].remove(&at);
        while k > order {
            k -= 1;
            self.free[k].insert(at + (1 << k));
        }
        Some(at)
    }

    fn give(&mut self, mut at: u32, mut order: usize) {
        while order < MAX_ORDER {
            let buddy = at ^ (1 << order);
            if !self.free[order].remove(&buddy) {
                break;
            }
            at = at.min(buddy);
            order += 1;
        }
        self.free[order].insert(at);
    }
}

/// The order of the block for `bytes`: the power of two of pages that holds them.
fn order_for(bytes: u64) -> usize {
    let pages = bytes.div_ceil(PAGE as u64).max(1);
    pages.next_power_of_two().trailing_zeros() as usize
}

fn round64k(bytes: u64) -> u64 {
    bytes.wrapping_add(0xFFFF) & !0xFFFF
}

struct State {
    base: usize,
    pages: u32,
    buddy: Buddy,
    /// Live blocks by first page.
    blocks: BTreeMap<u32, Block>,
    /// Small pages by page, and per class (CPU 0, GPU 1) and longest free
    /// run (1 to 16) the pages that have it.
    small: BTreeMap<u32, Small>,
    runs: [[BTreeSet<u32>; 17]; 2],
    /// Blocks given back while a storage read still wrote them (first page,
    /// order, committed pages): free again once it does not.
    resting: Vec<(u32, usize, u32)>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state() -> std::sync::MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bytes of the arena committed now, at most, and counts for the report.
static COMMITTED: AtomicU64 = AtomicU64::new(0);
static COMMITTED_MOST: AtomicU64 = AtomicU64::new(0);
static BREACHES: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);
static RESTED: AtomicU64 = AtomicU64::new(0);

impl State {
    fn new(base: usize, pages: u32) -> State {
        State {
            base,
            pages,
            buddy: Buddy::new(pages),
            blocks: BTreeMap::new(),
            small: BTreeMap::new(),
            runs: std::array::from_fn(|_| std::array::from_fn(|_| BTreeSet::new())),
            resting: Vec::new(),
        }
    }

    fn address(&self, page: u32) -> usize {
        self.base + page as usize * PAGE
    }

    fn page_of(&self, address: usize) -> Option<u32> {
        let off = address.checked_sub(self.base)?;
        let page = (off / PAGE) as u32;
        (page < self.pages).then_some(page)
    }

    /// Whether a storage read still writes the block of 2^`order` pages at `page`.
    fn written(&self, page: u32, order: usize) -> bool {
        crate::modules::dstorage::destination_in_flight(self.address(page), PAGE << order)
    }

    /// A block nothing holds goes back to the free ones and its pages to the
    /// system, unless a storage read still writes it: then it rests.
    fn give(&mut self, page: u32, order: usize, committed: u32) {
        if self.written(page, order) {
            self.resting.push((page, order, committed));
            RESTED.fetch_add(1, Relaxed);
        } else {
            self.decommit(page, committed);
            self.buddy.give(page, order);
        }
    }

    /// The resting blocks whose reads are done go back to the free ones.
    fn settle(&mut self) {
        if self.resting.is_empty() {
            return;
        }
        for (page, order, committed) in std::mem::take(&mut self.resting) {
            if self.written(page, order) {
                self.resting.push((page, order, committed));
            } else {
                self.decommit(page, committed);
                self.buddy.give(page, order);
            }
        }
    }

    /// Commits `pages` pages from `page` (free ones, none committed); false
    /// if the host refused.
    fn commit(&self, page: u32, pages: u32) -> bool {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, PAGE_READWRITE, VirtualAlloc};
        let (at, len) = (self.address(page), pages as usize * PAGE);
        // SAFETY: inside the arena's reservation, which is ours.
        let done = unsafe { VirtualAlloc(at as *const _, len, MEM_COMMIT, PAGE_READWRITE) };
        if done.is_null() {
            tracing::error!(
                at = format_args!("{at:#x}"),
                len = format_args!("{len:#x}"),
                error = std::io::Error::last_os_error().to_string(),
                "stream arena: the host refused to commit pages; the hand-out is refused"
            );
            return false;
        }
        darner_gpu::title_memory_allocated(at, len);
        let now = COMMITTED.fetch_add(len as u64, Relaxed) + len as u64;
        COMMITTED_MOST.fetch_max(now, Relaxed);
        true
    }

    /// The `pages` committed pages from `page`, of a block going back to the
    /// free ones, go back to the system; what the GPU side noted of them
    /// goes first.
    fn decommit(&self, page: u32, pages: u32) {
        use windows_sys::Win32::System::Memory::{MEM_DECOMMIT, VirtualFree};
        let (at, len) = (self.address(page), pages as usize * PAGE);
        darner_gpu::title_memory_freed(at, len);
        // SAFETY: pages of the arena that nothing is handed out in and no
        // storage read writes (`give`, `settle`).
        if unsafe { VirtualFree(at as *mut _, len, MEM_DECOMMIT) } == 0 {
            tracing::error!(
                at = format_args!("{at:#x}"),
                len = format_args!("{len:#x}"),
                error = std::io::Error::last_os_error().to_string(),
                "stream arena: the host refused to decommit pages; they stay committed"
            );
            return;
        }
        COMMITTED.fetch_sub(len as u64, Relaxed);
    }

    /// A block that holds `bytes` (a multiple of 64 KiB), handed out as `kind`.
    fn block(&mut self, bytes: u64, kind: Kind) -> Option<usize> {
        let order = order_for(bytes);
        self.settle();
        let page = self.buddy.take(order)?;
        let committed = (round64k(bytes) / PAGE as u64) as u32;
        if !self.commit(page, committed) {
            self.buddy.give(page, order);
            return None;
        }
        self.blocks.insert(page, Block { order: order as u8, kind, committed });
        Some(self.address(page))
    }

    /// Gives back the block at `address` handed out as `kind` for `bytes`.
    fn unblock(&mut self, address: usize, bytes: u64, kind: Kind, what: &str) -> Option<Block> {
        let page = self.page_of(address).filter(|&p| self.address(p) == address);
        let Some((page, b)) = page.and_then(|p| Some((p, *self.blocks.get(&p)?))) else {
            breach(format_args!("{what}: {address:#x}+{bytes:#x} is no block handed out; nothing is given back"));
            return None;
        };
        if b.kind != kind || (PAGE << b.order) < round64k(bytes) as usize {
            breach(format_args!(
                "{what}: {address:#x}+{bytes:#x} does not match the block handed out there ({:?}, {:#x} bytes); \
                 nothing is given back",
                b.kind,
                PAGE << b.order
            ));
            return None;
        }
        self.blocks.remove(&page);
        self.give(page, b.order as usize, b.committed);
        Some(b)
    }

    fn index(&mut self, page: u32, s: Small, on: bool) {
        let run = if s.used == u16::MAX { 0 } else { longest_free(s.used).1 } as usize;
        if run == 0 {
            return;
        }
        let set = &mut self.runs[usize::from(s.gpu)][run];
        if on {
            set.insert(page);
        } else {
            set.remove(&page);
        }
    }

    fn set_small(&mut self, page: u32, s: Small) {
        if let Some(old) = self.small.insert(page, s) {
            self.index(page, old, false);
        }
        self.index(page, s, true);
    }

    /// `n` slots (1 to 16) in a small page of the class, from an existing
    /// page if one has them; a new page adds 64 KiB to the title's count,
    /// unless it stands at the budget.
    fn slots(&mut self, t: &Locked, n: u32, gpu: bool) -> Option<usize> {
        if n <= 15 {
            let found = (n as usize..=16).filter_map(|run| self.runs[usize::from(gpu)][run].first().copied()).min();
            if let Some(page) = found {
                let mut s = self.small[&page];
                let slot = first_fit(s.used, n).expect("a page indexed by its longest free run has it");
                s.used |= (((1u32 << n) - 1) as u16) << slot;
                self.set_small(page, s);
                return Some(self.address(page) + slot as usize * SLOT);
            }
        }
        if t.used() == t.budget() {
            return None;
        }
        self.settle();
        let page = self.buddy.take(0)?;
        if !self.commit(page, 1) {
            self.buddy.give(page, 0);
            return None;
        }
        t.set_used(t.used() + PAGE as u64);
        self.set_small(page, Small { gpu, used: ((1u32 << n) - 1) as u16 });
        Some(self.address(page))
    }

    /// Gives back `n` slots from `address`: a page handed out as a one-page
    /// block becomes a small page first; an emptied small page goes back
    /// and takes 64 KiB from the title's count.
    fn unslot(&mut self, t: &Locked, address: usize, n: u32, what: &str) {
        let Some(page) = self.page_of(address) else {
            breach(format_args!("{what}: {address:#x} is outside the arena; nothing is given back"));
            return;
        };
        let slot = ((address - self.address(page)) / SLOT) as u32;
        if n == 0 || slot + n > 16 || address % SLOT != 0 {
            breach(format_args!("{what}: {n} slots from {address:#x} do not lie in one small page; nothing is given back"));
            return;
        }
        if !self.small.contains_key(&page) {
            match self.blocks.get(&page) {
                Some(b) if b.order == 0 => {
                    let gpu = b.kind == Kind::Gpu;
                    self.blocks.remove(&page);
                    // Its 64 KiB stay counted, as the small page's.
                    self.set_small(page, Small { gpu, used: u16::MAX });
                }
                _ => {
                    breach(format_args!("{what}: {n} slots from {address:#x}, a page that is no small page; nothing is given back"));
                    return;
                }
            }
        }
        let mut s = self.small[&page];
        let mask = (((1u32 << n) - 1) as u16) << slot;
        if s.used & mask != mask {
            breach(format_args!(
                "{what}: {n} slots from {address:#x}, of which some were not handed out (page {:#06x}); nothing is given back",
                s.used
            ));
            return;
        }
        s.used &= !mask;
        if s.used != 0 {
            self.set_small(page, s);
            return;
        }
        self.index(page, self.small[&page], false);
        self.small.remove(&page);
        self.give(page, 0, 1);
        t.set_used(t.used().wrapping_sub(PAGE as u64));
    }
}

/// A chunk of a resource map, 24 bytes from +16: `{source, destination, size}`.
///
/// # Safety
/// `map` is a live resource map with at least `i + 1` chunks.
unsafe fn chunk(map: *mut u8, i: usize) -> *mut u64 {
    // SAFETY: by the contract.
    unsafe { map.add(16 + 24 * i).cast::<u64>() }
}

/// The slots of a small chunk of `size` bytes; a chunk of no bytes takes one.
fn slots_for(size: u64) -> u32 {
    (size.wrapping_add(4095) >> 12).clamp(1, 16) as u32
}

/// In place of `xmem_pager_alloc_resource_map(cmds, map)`: every chunk of
/// the map gets its memory, or none does. True if they did.
///
/// # Safety
/// `map` is the title's resource map (`virtual_count` at +0,
/// `physical_count` at +1, the base at +8, the chunks from +16), alive for
/// the call.
pub unsafe fn alloc_map(map: *mut u8) -> bool {
    let t = Locked::take();
    // SAFETY: the map's header and chunks, by the contract.
    let (virtuals, physicals) = unsafe { (usize::from(map.read()), usize::from(map.add(1).read())) };
    let count = virtuals + physicals;
    // SAFETY: as above.
    let size = |i: usize| unsafe { chunk(map, i).add(2).read_unaligned() };
    // The title's estimate before any hand-out.
    let (mut slots, mut blocks) = (0u32, 0u64);
    for i in 0..count {
        let s = size(i);
        if s.wrapping_add(4095) < 0x10000 {
            slots = slots.wrapping_add((s.wrapping_add(4095) & 0xF000) as u32);
        } else {
            blocks = blocks.wrapping_add(round64k(s));
        }
    }
    let total = blocks.wrapping_add(u64::from(slots.wrapping_add(0xFFFF) & 0xFFFF_0000));
    if t.used().wrapping_add(total) > t.budget() {
        t.starve();
        REFUSED.fetch_add(1, Relaxed);
        return false;
    }
    let mut g = state();
    let Some(st) = g.as_mut() else {
        breach(format_args!("a resource map's hand-out before the arena was opened; it is refused"));
        return false;
    };
    let mut done = 0;
    for i in 0..count {
        let s = size(i);
        let gpu = i >= virtuals;
        let at = if s < BIG { st.slots(&t, slots_for(s), gpu) } else { st.block(round64k(s), if gpu { Kind::Gpu } else { Kind::Cpu }) };
        let Some(at) = at else { break };
        // SAFETY: as above.
        unsafe { chunk(map, i).add(1).write_unaligned(at as u64) };
        done += 1;
    }
    if done < count {
        for i in (0..done).rev() {
            let s = size(i);
            // SAFETY: as above.
            let at = unsafe { chunk(map, i).add(1).read_unaligned() } as usize;
            if s < BIG {
                st.unslot(&t, at, slots_for(s), "a refused map's hand-out back");
            } else {
                let kind = if i >= virtuals { Kind::Gpu } else { Kind::Cpu };
                let _ = st.unblock(at, round64k(s), kind, "a refused map's hand-out back");
            }
        }
        REFUSED.fetch_add(1, Relaxed);
        return false;
    }
    for i in 0..count {
        let s = size(i);
        if s >= BIG {
            t.set_used(t.used().wrapping_add(round64k(s)));
        }
    }
    t.peak();
    // SAFETY: as above; the map's base is its first chunk's address.
    unsafe { map.add(8).cast::<u64>().write_unaligned(map.add(24).cast::<u64>().read_unaligned()) };
    true
}

/// In place of `xmem_pager_free_resource_map(cmds, map)`: the map's chunks
/// go back, but with a page count at +2 (`small_pages`) the last virtual
/// chunk keeps its first `small_pages` slots.
///
/// # Safety
/// As [`alloc_map`].
pub unsafe fn free_map(map: *mut u8) {
    let t = Locked::take();
    // SAFETY: the map's header, by the contract.
    let (mut virtuals, physicals, kept) =
        unsafe { (usize::from(map.read()), usize::from(map.add(1).read()), map.add(2).cast::<u16>().read_unaligned()) };
    // SAFETY: the map's chunks.
    let field = |i: usize, f: usize| unsafe { chunk(map, i).add(f).read_unaligned() };
    let mut g = state();
    let Some(st) = g.as_mut() else {
        breach(format_args!("a resource map's release before the arena was opened; nothing is given back"));
        return;
    };
    let first_physical = virtuals;
    if kept != 0 && virtuals != 0 {
        let i = virtuals - 1;
        trim(st, &t, field(i, 1) as usize, field(i, 2), kept);
        virtuals -= 1;
    } else if kept != 0 {
        breach(format_args!("a map with a page count and no virtual chunk; the count is not read"));
    }
    for i in 0..virtuals + physicals {
        let (at, size) = (field(i, 1) as usize, field(i, 2));
        let gpu = i >= first_physical;
        if size < BIG {
            st.unslot(&t, at, slots_for(size), "a map's small chunk");
            continue;
        }
        let bytes = round64k(size);
        if st.unblock(at, bytes, if gpu { Kind::Gpu } else { Kind::Cpu }, "a map's chunk").is_some() {
            t.set_used(t.used().wrapping_sub(bytes));
        }
    }
}

/// The trim of the chunk at `at`, `size` bytes, to its first `kept` slots.
fn trim(st: &mut State, t: &Locked, at: usize, size: u64, kept: u16) {
    let keep = (u64::from(kept) << 12).wrapping_add(0xFFFF) & 0x1FFF_0000;
    let gone = (size.wrapping_add(4095) & !0xFFFF).wrapping_sub(keep);
    if size >= BIG {
        let Some(page) = st.page_of(at).filter(|&p| st.address(p) == at) else {
            breach(format_args!("a trim of {at:#x}+{size:#x}, which is no block; nothing is given back"));
            return;
        };
        let Some(b) = st.blocks.get(&page).copied() else {
            breach(format_args!("a trim of {at:#x}+{size:#x}, which is no block; nothing is given back"));
            return;
        };
        if b.order != 0 || gone != 0 {
            breach(format_args!(
                "a trim of {at:#x}+{size:#x} to {kept} slots, a block of {} pages: not a shape the title makes; kept whole",
                1u32 << b.order
            ));
            return;
        }
        if kept & 0xF != 0 {
            st.unslot(t, at + (usize::from(kept) << 12), 16 - u32::from(kept & 0xF), "a trim");
        }
        return;
    }
    if gone != 0 {
        breach(format_args!("a trim of the small chunk {at:#x}+{size:#x} to {kept} slots; its slots past those go back"));
    }
    let n = slots_for(size);
    if u32::from(kept) < n {
        st.unslot(t, at + (usize::from(kept) << 12), n - u32::from(kept), "a trim of a small chunk");
    }
}

/// Something asked that does not match what the allocator holds: said
/// loudly (the first 64), counted for the report.
fn breach(what: std::fmt::Arguments) {
    let n = BREACHES.fetch_add(1, Relaxed);
    if n < 64 {
        tracing::error!("stream arena: {what} (an invariant broken; {} so far)", n + 1);
    }
}

/// One line for the frame report: what the arena holds and has refused.
pub fn report() -> Option<String> {
    on().then(|| {
        format!(
            "stream arena: {} MB committed of {} MB reserved (most {} MB), {} maps refused, {} blocks rested for reads, {} broken invariants",
            COMMITTED.load(Relaxed) >> 20,
            ARENA[1].load(Relaxed) >> 20,
            COMMITTED_MOST.load(Relaxed) >> 20,
            REFUSED.load(Relaxed),
            RESTED.load(Relaxed),
            BREACHES.load(Relaxed)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buddy_takes_lowest_and_merges_back() {
        let mut b = Buddy::new(16);
        let a = b.take(0).unwrap();
        let c = b.take(1).unwrap();
        assert_eq!(a, 0);
        assert_eq!(c, 2);
        b.give(a, 0);
        b.give(c, 1);
        assert_eq!(b.take(4), Some(0), "all pages merge back into one block");
    }

    #[test]
    fn small_page_runs() {
        assert_eq!(longest_free(0), (0, 16));
        assert_eq!(longest_free(0b0000_0000_0000_0111), (3, 13));
        assert_eq!(first_fit(0b0000_0000_0000_0101, 2), Some(3));
        assert_eq!(slots_for(0), 1);
        assert_eq!(slots_for(4097), 2);
        assert_eq!(order_for(PAGE as u64 * 3), 2);
    }
}

/// The title's addresses the replacements need (the image base added).
#[derive(Clone, Copy, Debug)]
pub struct Hooks {
    pub title: Title,
    /// Entry points replaced: (name, address, first bytes).
    pub init: (usize, &'static [u8]),
    pub alloc_map: (usize, &'static [u8]),
    pub free_map: (usize, &'static [u8]),
    pub span_encode: (usize, &'static [u8]),
    pub readback_dest: (usize, &'static [u8]),
    /// `xmem_readback_item_alloc_dest_q`'s callees: substitute, blocks,
    /// bits, getter, set_getter, copy_wanted, new16, plain_size.
    pub readback_calls: [usize; 8],
    pub prereserved: usize,
    pub prereserved_size: usize,
    pub window_a: usize,
    pub window_size: usize,
    pub window_b: usize,
}

static HOOKS: OnceLock<Hooks> = OnceLock::new();

fn hooks() -> &'static Hooks {
    HOOKS.get().expect("set before the replacements are placed")
}

/// Replaces the title's pager with the arena: all five entry points or none
/// (every one is compared before the first is written). Call before the
/// title runs.
///
/// # Safety
/// The addresses are this build's, in its mapped image, and no title code
/// runs yet.
pub unsafe fn replace(h: Hooks) -> Result<(), String> {
    for (name, (at, entry)) in [
        ("xmem_pager_init", h.init),
        ("xmem_pager_alloc_resource_map", h.alloc_map),
        ("xmem_pager_free_resource_map", h.free_map),
        ("xmem_pager_span_encode", h.span_encode),
        ("xmem_readback_item_alloc_dest_q", h.readback_dest),
    ] {
        // SAFETY: the caller's mapped image.
        if unsafe { std::slice::from_raw_parts(at as *const u8, entry.len()) } != entry {
            return Err(format!("{name} at {at:#x} is not the code the table names; the pager is the title's"));
        }
    }
    let _ = HOOKS.set(h);
    install(h.title);
    for (name, (at, entry), to) in [
        ("xmem_pager_init", h.init, pager_init as *const () as usize),
        ("xmem_pager_alloc_resource_map", h.alloc_map, pager_alloc_map as *const () as usize),
        ("xmem_pager_free_resource_map", h.free_map, pager_free_map as *const () as usize),
        ("xmem_pager_span_encode", h.span_encode, pager_span_encode as *const () as usize),
        ("xmem_readback_item_alloc_dest_q", h.readback_dest, readback_dest as *const () as usize),
    ] {
        // SAFETY: compared above; by the caller's promise nothing runs yet.
        if let Err(e) = unsafe { darner_loader::callhook::replace_function(at, entry, to) } {
            // Some replaced and not all: hand-outs and releases would go to two allocators.
            panic!("stream arena: {name} at {at:#x} not replaced after its entry was compared: {e}");
        }
    }
    Ok(())
}

/// In place of `xmem_pager_init(window_size, pool_size)`: the arena, of the
/// window's size (the prereserved window's if set, which overrides the
/// argument as in the title's code), published as both windows; no pool, no
/// pool views. 0 if the windows are set already or the arena cannot be
/// reserved.
extern "system" fn pager_init(window_size: u64, _pool_size: u64) -> u64 {
    let h = hooks();
    // SAFETY: the title's globals, eight bytes each, in its mapped image.
    let read = |at: usize| unsafe { (at as *const u64).read_volatile() };
    if read(h.window_a) != 0 {
        return 0;
    }
    let (pre, pre_size) = (read(h.prereserved), read(h.prereserved_size));
    let size = if pre != 0 && pre_size != 0 { pre_size } else { window_size } as usize;
    const MEM_RESERVE: u32 = 0x2000;
    // As the title's pool is asked for: graphics memory (flags 0x23), read
    // and write for both processors (0x2004), so shader writes there are
    // treated as the pool's were.
    let arena = crate::modules::xmem::XMemVirtualAlloc(std::ptr::null_mut(), size, MEM_RESERVE, 0x23, 0x2004);
    if arena.is_null() {
        tracing::error!(len = format_args!("{size:#x}"), "stream arena: the arena could not be reserved; the pager's windows stay unset");
        return 0;
    }
    open(arena as usize, size);
    // SAFETY: the title's globals, as above; no title thread reads them before the init returns.
    unsafe {
        (h.window_size as *mut u64).write_volatile(size as u64);
        (h.window_b as *mut u64).write_volatile(arena as u64);
        (h.window_a as *mut u64).write_volatile(arena as u64);
    }
    1
}

extern "system" fn pager_alloc_map(_cmds: usize, map: *mut u8) -> u64 {
    static CALLS: AtomicU64 = AtomicU64::new(0);
    if CALLS.fetch_add(1, Relaxed) % 8192 == 8191
        && let Some(line) = report()
    {
        tracing::info!("{line}");
    }
    // SAFETY: the title's resource map, alive for the call.
    u64::from(unsafe { alloc_map(map) })
}

extern "system" fn pager_free_map(_cmds: usize, map: *mut u8) {
    // SAFETY: as above.
    unsafe { free_map(map) }
}

/// In place of `xmem_pager_span_encode(address, size)`: no span of pool
/// pages, so every storage read names its destination by address.
extern "system" fn pager_span_encode(_address: u64, _size: u64) -> u64 {
    0
}

/// In place of `xmem_readback_item_alloc_dest_q(item)`: sizes the item and
/// says where the CPU reads the texture, as the title's does, without its
/// test that window A is not window B (the copy into a block of the general
/// heap is made whenever `tex_readback_copy_wanted_q` says so) and with the
/// texture's address taken as it is (the arena is both windows).
///
/// The item: +8 its descriptor (width +8, height +0xA, depth +0xC,
/// dimension +0xE, format +0xF), +0x18 the CPU's source, +0x24 the size,
/// +0x30 the texture, +0x40 the mip (eight bytes), +0x48 the kind, +0x50
/// the copy's destination, +0x58 the row pitch. The texture: +8 the count,
/// +0xC the stride (low 12 bits), +0xE the bind flags, +0x10 the memory
/// flags, +0x18 the memory, +0x20 the resource, +0x30 the attribute list,
/// +0x38 its descriptor, whose byte +0xC (+0x44) holds the flags.
extern "system" fn readback_dest(item: *mut u8) -> u64 {
    let c = hooks().readback_calls;
    // SAFETY: the title's functions at their addresses in this build, with
    // the signatures read in their disassembly.
    let (substitute, blocks, bits, getter, set_getter, copy_wanted, new16, plain_size) = unsafe {
        (
            std::mem::transmute::<usize, extern "system" fn(u32) -> u32>(c[0]),
            std::mem::transmute::<usize, extern "system" fn(u32, u32, u32) -> u32>(c[1]),
            std::mem::transmute::<usize, extern "system" fn(u32) -> u32>(c[2]),
            std::mem::transmute::<usize, extern "system" fn(*mut u8) -> usize>(c[3]),
            std::mem::transmute::<usize, extern "system" fn(*mut u8, usize)>(c[4]),
            std::mem::transmute::<usize, extern "system" fn(usize, u8) -> u64>(c[5]),
            std::mem::transmute::<usize, extern "system" fn(u64) -> u64>(c[6]),
            std::mem::transmute::<usize, extern "system" fn(*mut u8) -> u32>(c[7]),
        )
    };
    // SAFETY: the item the title passed and its texture, alive for the call.
    unsafe {
        let mut format = u32::from(item.add(0xF).read());
        if (format <= 0x37 && (0x0080_0100_0010_0000u64 >> format) & 1 != 0) || format == 0x76 {
            format = substitute(format);
            item.add(0xF).write(format as u8);
        }
        let texture = item.add(0x30).cast::<*mut u8>().read_unaligned();
        let bc = (format.wrapping_sub(0x46) as u8) < 0xF
            || (format.wrapping_sub(0x5E) as u8) < 6
            || (format.wrapping_sub(0x79) as u8) < 4;
        let shift = u32::from(bc) * 2;
        let width = blocks(u32::from(item.add(8).cast::<u16>().read_unaligned()), format, 0);
        let height = blocks(u32::from(item.add(0xA).cast::<u16>().read_unaligned()), format, 0);
        let row = (bits(format).wrapping_mul(width) >> ((shift ^ 3) & 31)).wrapping_add(0xFF) & 0xFFFF_FF00;
        let pitch = if row >= 0x101 { row } else { 0x100 };
        item.add(0x58).cast::<u32>().write_unaligned(pitch);
        let depth = if item.add(0xE).read() == 3 { u32::from(item.add(0xC).cast::<u16>().read_unaligned()) } else { 1 };
        item.add(0x24).cast::<u32>().write_unaligned(depth.wrapping_mul(height).wrapping_mul(pitch >> shift));
        item.add(0x50).cast::<u64>().write_unaligned(0);
        let mut block = [0u64; 4];
        let b = block.as_mut_ptr().cast::<u8>();
        b.cast::<u64>().write_unaligned(texture.add(0x38).cast::<u64>().read_unaligned());
        b.add(6).cast::<u64>().write_unaligned(texture.add(0x3E).cast::<u64>().read_unaligned());
        b.add(0xE).write(texture.add(0x10).read() & 3);
        b.add(0x10).cast::<u64>().write_unaligned(item.add(0x40).cast::<u64>().read_unaligned());
        b.add(0x18).cast::<u32>().write_unaligned(u32::from(texture.add(0xE).cast::<u16>().read_unaligned()));
        b.add(0x1C).write(item.add(0x48).read());
        set_getter(item, getter(b));
        let mut memory = texture.add(0x18).cast::<u64>().read_unaligned();
        if memory == 0 {
            // The resource's GPU address (its vtable's +88).
            let resource = texture.add(0x20).cast::<*mut usize>().read_unaligned();
            let vtable = resource.read() as *const usize;
            let gpu_address: extern "system" fn(*mut usize) -> u64 = std::mem::transmute(vtable.add(11).read());
            memory = gpu_address(resource);
        }
        let bytes = u32::from(texture.add(0xC).cast::<u16>().read_unaligned() & 0xFFF)
            .wrapping_mul(texture.add(8).cast::<u32>().read_unaligned());
        if copy_wanted(texture.add(0x30).cast::<usize>().read_unaligned(), texture.add(0x44).read()) != 0 {
            memory = new16(u64::from(bytes));
            item.add(0x50).cast::<u64>().write_unaligned(memory);
        }
        item.add(0x18).cast::<u64>().write_unaligned(memory);
        let size = if bytes != 0 { bytes } else { plain_size(item.add(8)) };
        item.add(0x24).cast::<u32>().write_unaligned(size);
        u64::from(size)
    }
}

/// `DARNER_STREAM_BUDGET_MB`: the stream pool's budget asked for in place of
/// the title's, in MB (0 or unset: the title's own).
pub fn budget_wanted() -> u64 {
    std::env::var("DARNER_STREAM_BUDGET_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0) << 20
}

/// The title's budget globals for [`lower_budget`]: the pool's (eight
/// bytes) and the ten categories' (eight bytes each).
static BUDGET_AT: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];
static ASKED_BUDGET: AtomicU64 = AtomicU64::new(0);
const CATEGORIES: usize = 10;

/// Lowers the title's stream pool to `asked` bytes (`DARNER_STREAM_BUDGET_MB`):
/// a hook on `xmem_pager_init(window_size, pool_size)` runs before it. The
/// title's graphics init sets its budgets by the console it sees (the
/// pool's and one per category) and then calls the pager's init with the
/// pool's size; the pool, physical pages committed whole, is that size.
/// Here the pool's budget and size are lowered to `asked`, and the
/// categories' budgets in the same ratio, so the title's own fit thins the
/// lowest-priority owners of a category over its budget (as the port source's
/// `--stream-budget`). Only lower: one at or above the title's leaves it.
///
/// # Safety
/// The addresses are this build's, in its mapped image, `prologue` the
/// init's first whole instructions, and no title code runs yet.
pub unsafe fn lower_budget(init: usize, prologue: &[u8], budget: usize, categories: usize, asked: u64) -> Result<(), String> {
    BUDGET_AT[0].store(budget, Relaxed);
    BUDGET_AT[1].store(categories, Relaxed);
    ASKED_BUDGET.store(asked & !0xFFFF, Relaxed);
    // SAFETY: by the caller's promise.
    unsafe { darner_loader::callhook::hook_entry(init, prologue, budget_before_init) }.map_err(|e| e.to_string())
}

unsafe extern "C" fn budget_before_init(regs: *mut darner_loader::callhook::Regs) {
    let asked = ASKED_BUDGET.load(Relaxed);
    let (budget, categories) = (BUDGET_AT[0].load(Relaxed), BUDGET_AT[1].load(Relaxed));
    // SAFETY: the saved registers of the call, and the title's globals in
    // its image; its init thread is here and nothing reads them before a hand-out.
    unsafe {
        let r = &mut *regs;
        let pool = r.rdx;
        let own = (budget as *const u64).read_volatile();
        if asked == 0 || own == 0 || asked >= own {
            tracing::warn!(asked_mb = asked >> 20, title_mb = own >> 20, pool_mb = pool >> 20,
                "stream budget: not below the title's, which stays (DARNER_STREAM_BUDGET_MB)");
            return;
        }
        let mut was = Vec::with_capacity(CATEGORIES);
        let mut now = Vec::with_capacity(CATEGORIES);
        for i in 0..CATEGORIES {
            let at = (categories + i * 8) as *mut u64;
            let c = at.read_volatile();
            let lowered = ((u128::from(c) * u128::from(asked) / u128::from(own)) as u64) & !0xFFFF;
            at.write_volatile(lowered);
            was.push(c >> 20);
            now.push(lowered >> 20);
        }
        (budget as *mut u64).write_volatile(asked);
        if pool > asked {
            r.rdx = asked;
        }
        tracing::info!(
            "stream budget: the title's pool lowered from {} MB to {} MB (its pool {} MB -> {} MB), categories {:?} MB -> {:?} MB (DARNER_STREAM_BUDGET_MB)",
            own >> 20, asked >> 20, pool >> 20, r.rdx >> 20, was, now
        );
    }
}
