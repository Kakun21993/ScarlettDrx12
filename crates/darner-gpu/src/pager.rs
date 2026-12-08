//! The layer's allocator of streamed memory, in place of the title's pager.
//!
//! Ported from CNF-Larp (recklessfish, GPL-3.0-or-later),
//! `crates/larp-gpu/src/pager.rs`; adapted: the arena's commit and decommit
//! and the notices to the rest of the layer also go through seams ([`Vm`],
//! [`Callbacks`]; the defaults commit with the system and hear nothing
//! beyond the direct notices below), and the seam tests are new.
//!
//! **What it replaces.** The title's pager hands streamed resources
//! address ranges in two windows (A for the CPU, B for the GPU) and
//! maps pool pages under them with page-mapping calls on its own copy
//! queue. Here the windows are one
//! arena of ordinary title memory, write-watched like any plain reservation
//! (`crate::watch`), and nothing is mapped or unmapped in it: the
//! front end replaces the pager's entry points whole (`apps/darner`
//! `hooks::stream_pager`) and they call this module. `xmem_pager_init`
//! publishes the arena as both windows, so every address the title derives
//! from them (window B to A and back) is the arena address itself; the
//! title's own windows stay reserved and idle.
//!
//! **The arena.** A reservation of the window's size in the title's own
//! window's address range, made by the runtime as the title's plain
//! reservations are (`darner_hle` xmem `XMemVirtualAlloc`, registered in
//! `crate::regions`). Its pages are committed where the title's pager
//! mapped pool pages and decommitted where it unmapped them: a block's
//! first pages, as many as its chunk's size rounded to 64 KiB (the title
//! maps no more of a block), and a small page, at the hand-out; all of them
//! when the block or the emptied small page goes back to the free ones
//! (one a storage read still writes: when it leaves its rest). So what the
//! process has committed of the arena is what is handed out, and a title
//! or layer access to memory given back faults as it would on the console
//! once the unmap ran, where it read whatever the next owner wrote. The
//! layer's own reads of title memory at an address it holds from before a
//! release go through the kernel and fail there (`crate::safecopy`). Two
//! of its accesses come after the recording. The rectangle expansion
//! (`crate::draw`) reads its vertices at the submission: a streamed
//! buffer's only where a pipeline got no rectangle stage and its vertex
//! buffer is a piece (the pieces' line counts those reads). It reads a
//! piece's system copy with a copy that fails instead of faulting
//! (`crate::safecopy` `copy_known`): a page decommitted by then leaves the
//! rectangles zeroed and not drawn (counted in the pieces' line), and one
//! handed out again holds the next owner's bytes, as on the console. A
//! read-back's rows (`crate::host` `read_backs`) are written to the
//! address of the title's buffer object, which for a streamed buffer is
//! its piece's and no memory at all (`crate::pieces`).
//!
//! **The shapes.** As the title's pager hands them out:
//! - A chunk of over 61441 bytes gets a block of its own: 64 KiB pages, a
//!   power of two of them, aligned to the block's size, from a buddy
//!   allocator over the arena's pages ([`Buddy`]); the lowest free address
//!   that fits is taken.
//! - A smaller chunk gets 4 KiB slots in a small page (one 64 KiB page of 16
//!   slots); a chunk of the CPU (a resource map's virtual chunk) and one of
//!   the GPU (a physical chunk) never share a page. The first run of free
//!   slots that fits is taken, in the lowest page that has one.
//! - A map with a page count (`small_pages`, the trim of its last virtual
//!   chunk) gives back all of that chunk but its first slots: its page
//!   becomes a small page whose first `small_pages` slots stay handed out.
//!
//! **The budget.** The title's counter `g_mem_stream_pool_used` is kept as
//! the title's pager keeps it, under the title's own lock
//! (`g_xmem_pager_lock`, through the title's lock functions): a block adds
//! its chunk's size rounded to 64 KiB at the map's success, a new small
//! page adds 64 KiB, a small page emptied takes it back. A map whose
//! estimate does not fit under `g_mem_stream_pool_budget` is refused and
//! sets `g_mem_stream_starved`; a new small page is refused when the
//! counter stands at the budget. The peak is kept. This module keeps its
//! own count from what it holds, for the frame line beside the title's.
//!
//! **The GPU side.** Nothing of the arena is on the card: a buffer whose
//! memory lies in it has a piece of the layer's buffers (`crate::pieces`),
//! made from its bytes there and released when the memory comes back here
//! (a block, a small page's slots), and the ray-tracing structures named
//! in that memory end with it (`crate::rt::released`). Mip levels hold no
//! range of the arena: they are held under handles (`crate::mips`). A
//! loaded texture's bytes come with its chunk and go to the card under a
//! handle at the place; the pages that hold nothing else stay handed out
//! and committed, their content given up (`crate::streamed::placed_with`).
//! Where the title's pager would have unmapped pages of window B, the
//! texture events hear it (`crate::ported_core_tex::unmapped`).
//!
//! **What the rest of the layer hears.** Besides those direct notices,
//! [`Callbacks`]: a range of the arena given back (a block, a small page's
//! slots: whatever the layer holds for memory there ends), a range the
//! title's pager would have unmapped for the GPU, and the arena's opening.
//! None is set by default.
//!
//! **Reads in flight.** The title's pager counts a block's users: a storage
//! read into a block holds it from its enqueue to its batch's poll, so a
//! block released meanwhile is not handed out again until the read is done.
//! Here a block or an emptied small page that a read the layer serves still
//! writes ([`install`]'s question, answered by the storage queue) rests
//! until it does not, and is looked at again before the next block is taken.
//! The title's count leaves at the release, as the title's does.
//!
//! **Checks.** A wrong hand-out corrupts memory silently. Every hand-out is
//! taken from free space only, so two live ones cannot overlap; every
//! release is checked against what is live there (a block of that shape, or
//! slots all handed out), and one that does not match is refused and said
//! loudly ([`breach`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock, RwLock};

/// The pager's page and a small page's slot.
pub const PAGE: usize = 64 << 10;
const SLOT: usize = 4 << 10;
/// The smallest chunk that gets a block of its own (the title's
/// `xmem_pager_alloc_resource_map`: a chunk of 0 to 61441 bytes gets slots).
const BIG: u64 = 61442;
/// Orders of the buddy allocator: blocks of 1 to 2^MAX_ORDER pages.
const MAX_ORDER: usize = 20;

/// Where the title keeps what the allocator works with: offsets resolved to
/// addresses in its image.
#[derive(Clone, Copy, Debug)]
pub struct Title {
    /// `g_xmem_pager_lock` and the title's functions that take and give
    /// it (`extern "system" fn(&lock)`).
    pub lock: usize,
    pub lock_fn: usize,
    pub unlock_fn: usize,
    /// `g_mem_stream_pool_used`, `g_mem_stream_pool_budget` (eight bytes
    /// each), `g_mem_stream_starved` (a byte) and the peak of the used
    /// count (eight bytes).
    pub used: usize,
    pub budget: usize,
    pub starved: usize,
    pub peak: usize,
    /// `g_mem_stream_category_budgets`: [`CATEGORIES`] budgets of eight
    /// bytes each.
    pub categories: usize,
}

/// The title's streaming categories, each with a budget of its own.
const CATEGORIES: usize = 10;

/// What the allocator tells the rest of the layer. All optional; the
/// default hears nothing.
#[derive(Clone, Copy, Default)]
pub struct Callbacks {
    /// `[addr, addr + len)` of the arena went back to the free ones (a
    /// block, or a small page's slots): what is held for memory there ends.
    /// Called with the allocator's lock held: it must not call into this
    /// module.
    pub released: Option<fn(usize, usize)>,
    /// `[addr, addr + len)` is where the title's pager would have unmapped
    /// pages for the GPU (a GPU block given back, an emptied GPU or CPU
    /// small page). Same rule.
    pub unmapped: Option<fn(usize, usize)>,
    /// The arena `[base, base + size)` was opened.
    pub opened: Option<fn(usize, usize)>,
}

static CALLBACKS: RwLock<Callbacks> = RwLock::new(Callbacks { released: None, unmapped: None, opened: None });

/// Installs what the rest of the layer hears (replaces any earlier set).
pub fn set_callbacks(c: Callbacks) {
    *CALLBACKS.write().unwrap_or_else(|e| e.into_inner()) = c;
}

fn callbacks() -> Callbacks {
    *CALLBACKS.read().unwrap_or_else(|e| e.into_inner())
}

/// The system's commit and decommit of the arena's pages: `(address, len)`
/// of whole 64 KiB pages inside the arena's reservation. Replaceable so that
/// tests need no reservation.
#[derive(Clone, Copy)]
pub struct Vm {
    pub commit: fn(usize, usize) -> Result<(), std::io::Error>,
    pub decommit: fn(usize, usize) -> Result<(), std::io::Error>,
}

fn win_commit(at: usize, len: usize) -> Result<(), std::io::Error> {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, PAGE_READWRITE, VirtualAlloc};
    // SAFETY: inside the arena's reservation, which is ours.
    let done = unsafe { VirtualAlloc(at as *const _, len, MEM_COMMIT, PAGE_READWRITE) };
    if done.is_null() { Err(std::io::Error::last_os_error()) } else { Ok(()) }
}

fn win_decommit(at: usize, len: usize) -> Result<(), std::io::Error> {
    use windows_sys::Win32::System::Memory::{MEM_DECOMMIT, VirtualFree};
    // SAFETY: pages of the arena's reservation that nothing is handed out in
    // and no storage read writes (`State::give`, `State::settle`).
    if unsafe { VirtualFree(at as *mut _, len, MEM_DECOMMIT) } != 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

static VM: RwLock<Vm> = RwLock::new(Vm { commit: win_commit, decommit: win_decommit });

/// Replaces the system's commit and decommit (tests).
pub fn set_vm(vm: Vm) {
    *VM.write().unwrap_or_else(|e| e.into_inner()) = vm;
}

fn vm() -> Vm {
    *VM.read().unwrap_or_else(|e| e.into_inner())
}

/// Where the title keeps the allocator's lock and counters ([`install`]).
static TITLE: OnceLock<Title> = OnceLock::new();
/// The pool budget the launch asked for, in bytes; 0 for the title's own
/// ([`install`], [`lower_budget`]).
static ASKED: AtomicU64 = AtomicU64::new(0);
/// Whether a storage read the layer serves, not finished, writes `[at, at +
/// len)` (`darner_hle` dstorage `destination_in_flight`).
static IN_FLIGHT: OnceLock<fn(usize, usize) -> bool> = OnceLock::new();
/// The arena's start and length, from [`open`].
static ARENA: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];
/// The length of the reservation [`open`] was given, which the title is told as its windows'
/// size (the arena is its whole 64 KiB pages).
static RESERVED: AtomicUsize = AtomicUsize::new(0);

/// Whether any of `[at, at + len)` lies in the address range of streamed memory: the
/// reservation published as the pager's windows, `[base, base + its size)` as the title tests
/// an address against them (false before [`open`]). No buffer of `crate::rt` that holds
/// ray-tracing structures has a card range that meets it, so a structure's card address is
/// never a prebuilt structure's title address, nor an address the title would rebase as one
/// of its windows'.
pub fn meets_window(at: u64, len: u64) -> bool {
    let (base, size) = (ARENA[0].load(Relaxed) as u64, RESERVED.load(Relaxed) as u64);
    size != 0 && at < base + size && base < at.saturating_add(len.max(1))
}

/// Whether `[at, at + len)` lies in the arena (none before [`open`]).
pub fn in_arena(at: usize, len: usize) -> bool {
    let (base, size) = (ARENA[0].load(Relaxed), ARENA[1].load(Relaxed));
    size != 0 && at >= base && at.checked_add(len).is_some_and(|end| end <= base + size)
}

/// `DARNER_PORTED_CORE_PAGER_TELL=1` (off by default): the arena's commits and decommits are told
/// to the rest of the layer as Darner's own stream arena tells them (`darner_hle::pager`): a
/// commit by `crate::title_memory_allocated` after it, a decommit by `crate::title_memory_freed`
/// before it. Without it, what the write watch noted of a block (guarded and clean, read as
/// absent), what the GPU owned there, the reservation probes' cached spans and the protections
/// and host textures over the range outlive the decommit and are taken for true of the next
/// hand-out at the address: its writes go unseen where the old pages were guarded (the new
/// pages come back writable), and its bytes read as the zeros of an absent block.
fn tells() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("DARNER_PORTED_CORE_PAGER_TELL").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "streamed memory: the arena's commits and decommits are told to the write watch and the host copies \
                 (DARNER_PORTED_CORE_PAGER_TELL=1)"
            );
        }
        on
    })
}

/// The front end replaced the pager's entry points; `title` is where the
/// title keeps its lock and counters, `in_flight` whether a storage read
/// still writes a range (`destination_in_flight`), `budget` the pool budget
/// the launch asked for in place of the title's ([`lower_budget`]). Call
/// before the title runs.
pub fn install(title: Title, in_flight: fn(usize, usize) -> bool, budget: Option<u64>) {
    let _ = TITLE.set(title);
    let _ = IN_FLIGHT.set(in_flight);
    ASKED.store(budget.unwrap_or(0), Relaxed);
}

/// The pool budget to lower the title's to: the launch's own where it asked
/// for one, else — on a card whose dedicated memory is under 10 GiB — a
/// third of the smaller of that and the process's current card budget,
/// else none (the title's stands). The classification is by the adapter's
/// physical memory, not the process budget (which moves with other
/// processes and `--card-budget`): a large card under pressure is not a
/// small card. The title's budgets are sized for a console's memory and
/// it asks the system nothing, so on an 8 GB card the unasked-for budget
/// streams past what the card can hold beside the title's other memory
/// and the layer's own heaps; a third leaves that memory its room while
/// staying near the 2500 MB the setup guide recommends there.
/// [`lower_budget`] still only ever lowers.
fn auto_stream_budget(asked: u64, process_budget: u64, physical: u64) -> u64 {
    if asked != 0 {
        return asked;
    }
    if physical == 0 || physical >= (10 << 30) {
        return 0;
    }
    (process_budget.min(physical) / 3) & !0xFFFF
}

/// The budget the launch asked for (`darner run --stream-budget`) takes
/// the place of the title's, with the category budgets lowered in its
/// ratio. Where the launch asked for none and the adapter's dedicated
/// memory is under 10 GiB, a third of the smaller of that and the
/// process's card budget is asked for instead ([`auto_stream_budget`]).
///
/// The title's budgets are constants its graphics init sets by the console
/// it sees (`xmem_set_stream_budgets`: the pool's and one for each
/// category), sized for a console's memory; it asks the system nothing.
/// The card's memory the layer takes for streamed textures and buffers
/// follows what the title streams, so a card with less memory than the
/// console needs the title to stream less, and the budgets are the title's
/// own means for that: its fit lowers the level caps of the lowest
/// priority owners of a category that is over its budget, and a hand-out
/// past the pool's is refused. Lowering the pool's alone would refuse
/// loads without telling the fit what to thin, hence the categories.
///
/// Called from [`open`]: the title's init calls the pager's init right
/// after it has set the budgets and has read the pool's for nothing but
/// that call's arguments, and no hand-out comes before it. A budget is a
/// multiple of 64 KiB, as the title counts its use (a small page is
/// refused where the use equals the budget). Only lower: one at or above
/// the title's leaves the title's.
fn lower_budget() {
    let asked = ASKED.load(Relaxed) & !0xFFFF;
    let source = if asked != 0 { "--stream-budget" } else { "auto for this card's memory" };
    let physical = crate::host::host().map_or(0, |h| h.adapter_memory());
    let process = crate::cardmem::figures().map_or(0, |f| f.budget);
    let asked = auto_stream_budget(asked, process, physical);
    if asked == 0 {
        return;
    }
    let t = title();
    // SAFETY: the title's pool budget, eight bytes in its mapped image.
    let own = unsafe { (t.budget as *const u64).read_volatile() };
    if own == 0 || asked >= own {
        tracing::warn!(
            asked_mb = asked >> 20,
            title_mb = own >> 20,
            "streamed memory: the budget asked for ({}) is not below the title's, which stays",
            source
        );
        return;
    }
    let mut categories = [[0u64; 2]; CATEGORIES];
    for (i, c) in categories.iter_mut().enumerate() {
        let at = (t.categories + i * 8) as *mut u64;
        // SAFETY: the title's ten budgets, eight bytes each, in its mapped
        // image; its init thread is in the pager's init and nothing reads
        // them before a hand-out.
        unsafe {
            c[0] = at.read_volatile();
            c[1] = ((u128::from(c[0]) * u128::from(asked) / u128::from(own)) as u64) & !0xFFFF;
            at.write_volatile(c[1]);
        }
    }
    // SAFETY: the title's pool budget, as above.
    unsafe { (t.budget as *mut u64).write_volatile(asked) };
    let mb = |i: usize| categories.iter().map(|c| format!("{:.1}", c[i] as f64 / 1048576.0)).collect::<Vec<_>>().join(", ");
    tracing::info!(
        "streamed memory: the title's pool budget lowered from {} MB to {} MB ({}), its category budgets from {} MB to {} MB",
        own >> 20,
        asked >> 20,
        source,
        mb(0),
        mb(1)
    );
}

/// The arena `[base, base + len)` was reserved (in place of
/// `xmem_pager_init`): hand-outs come from it from now on.
pub fn open(base: usize, len: usize) {
    let pages = (len / PAGE) as u32;
    RESERVED.store(len, Relaxed);
    ARENA[0].store(base, Relaxed);
    ARENA[1].store(pages as usize * PAGE, Relaxed);
    *state() = Some(State::new(base, pages));
    lower_budget();
    tracing::debug!(
        base = format_args!("{base:#x}"),
        len = format_args!("{:#x}", pages as usize * PAGE),
        "streamed memory: the layer's allocator serves the pager's hand-outs from this arena (both of the pager's \
         windows)"
    );
    // A structure buffer made before the range was known may meet it (counted).
    crate::rt::window_opened(base as u64, len as u64);
    if let Some(f) = callbacks().opened {
        f(base, len);
    }
}

/// The arena of `len` bytes could not be reserved: the pager's windows
/// stay unset (said).
pub fn not_reserved(len: usize) {
    tracing::error!(
        len = format_args!("{len:#x}"),
        "streamed memory: the arena could not be reserved; the pager's windows stay unset"
    );
}

fn title() -> &'static Title {
    TITLE.get().expect("the allocator is installed before the title runs")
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
}

impl Drop for Locked {
    fn drop(&mut self) {
        // SAFETY: as above.
        let unlock: extern "system" fn(usize) = unsafe { std::mem::transmute(self.0.unlock_fn) };
        unlock(self.0.lock);
    }
}

impl Locked {
    fn used(&self) -> u64 {
        // SAFETY: the title's counter, eight bytes in its image; written
        // under the lock this holds.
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

/// The longest run of free slots in a small page's bitmap: its start and
/// length.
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
                .find(|&k| at.is_multiple_of(1 << k) && at as u64 + (1u64 << k) <= pages as u64)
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

/// The order of the block for `bytes`: the power of two of pages that holds
/// them.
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
    /// Blocks given back while a storage read still wrote them (first
    /// page, order and committed pages): free again once it does not
    /// ([`State::settle`]).
    resting: Vec<(u32, usize, u32)>,
    /// What is handed out, by the allocator's own count: blocks of chunks
    /// (their chunks' bytes rounded to 64 KiB), small pages (64 KiB each).
    counted: u64,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state() -> std::sync::MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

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
            counted: 0,
        }
    }

    fn address(&self, page: u32) -> usize {
        self.base + page as usize * PAGE
    }

    /// The arena page of `address`, if it lies in the arena.
    fn page_of(&self, address: usize) -> Option<u32> {
        let off = address.checked_sub(self.base)?;
        let page = (off / PAGE) as u32;
        (page < self.pages).then_some(page)
    }

    /// Whether a storage read still writes the block of 2^`order` pages at
    /// `page`. Each ask walks the storage requests under the scheduler's
    /// lock, with this allocator's held: counted, with its time.
    fn written(&self, page: u32, order: usize) -> bool {
        let Some(f) = IN_FLIGHT.get() else { return false };
        let started = std::time::Instant::now();
        let written = f(self.address(page), PAGE << order);
        add(IN_FLIGHT_ASKS, 1);
        add(IN_FLIGHT_NS, started.elapsed().as_nanos() as u64);
        written
    }

    /// A block nothing holds any more, its first `committed` pages
    /// committed, goes back to the free ones and its pages to the system,
    /// unless a storage read still writes it: then it rests as it is.
    fn give(&mut self, page: u32, order: usize, committed: u32) {
        if self.written(page, order) {
            self.resting.push((page, order, committed));
            add(RESTED, 1);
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
        let resting = std::mem::take(&mut self.resting);
        for (page, order, committed) in resting {
            if self.written(page, order) {
                self.resting.push((page, order, committed));
            } else {
                self.decommit(page, committed);
                self.buddy.give(page, order);
            }
        }
    }

    /// Commits `pages` pages from `page`, which a hand-out takes from the
    /// free ones (none of them committed); false if the host refused.
    fn commit(&self, page: u32, pages: u32) -> bool {
        let _zone = darner_tracy::zone_fine!("streamed: arena pages committed");
        let started = std::time::Instant::now();
        let (at, len) = (self.address(page), pages as usize * PAGE);
        let done = (vm().commit)(at, len);
        add(SYSTEM_NS, started.elapsed().as_nanos() as u64);
        if let Err(e) = done {
            tracing::error!(
                at = format_args!("{at:#x}"),
                len = format_args!("{len:#x}"),
                error = e.to_string(),
                "streamed memory: the host refused to commit pages of the arena; the hand-out is refused"
            );
            return false;
        }
        add(COMMITS, 1);
        COMMITTED.fetch_add(len as u64, Relaxed);
        if tells() {
            crate::title_memory_allocated(at, len);
        }
        // Told as a mapping too with `DARNER_ARENA_FIX=1` (counted either way).
        crate::arena_fix::committed(at, len, tells());
        true
    }

    /// The `pages` committed pages from `page`, of a block that goes back
    /// to the free ones, go back to the system. Refused (said): they stay
    /// committed and counted, a later hand-out's commit finds them so, and
    /// the count of committed bytes runs high by them from then on.
    fn decommit(&self, page: u32, pages: u32) {
        let _zone = darner_tracy::zone_fine!("streamed: arena pages decommitted");
        let started = std::time::Instant::now();
        let (at, len) = (self.address(page), pages as usize * PAGE);
        // Told as an unmapping first with `DARNER_ARENA_FIX=1` (counted either way).
        crate::arena_fix::decommitting(at, len, tells());
        if tells() {
            crate::title_memory_freed(at, len);
        }
        let done = (vm().decommit)(at, len);
        add(SYSTEM_NS, started.elapsed().as_nanos() as u64);
        if let Err(e) = done {
            tracing::error!(
                at = format_args!("{at:#x}"),
                len = format_args!("{len:#x}"),
                error = e.to_string(),
                "streamed memory: the host refused to decommit pages of the arena; they stay committed"
            );
            return;
        }
        add(DECOMMITS, 1);
        COMMITTED.fetch_sub(len as u64, Relaxed);
    }

    /// A block that holds `bytes`, handed out as `kind`: it counts `bytes`
    /// (a multiple of 64 KiB).
    fn block(&mut self, bytes: u64, kind: Kind) -> Option<usize> {
        let order = order_for(bytes);
        self.settle();
        let Some(page) = self.buddy.take(order) else {
            add(REFUSED_ROOM, 1);
            return None;
        };
        let committed = (round64k(bytes) / PAGE as u64) as u32;
        if !self.commit(page, committed) {
            self.buddy.give(page, order);
            add(REFUSED_ROOM, 1);
            return None;
        }
        self.blocks.insert(page, Block { order: order as u8, kind, committed });
        self.counted += round64k(bytes);
        Some(self.address(page))
    }

    /// Gives back the block at `address` that was handed out as `kind` for
    /// `bytes`: its bytes counted, or None (said) if no such block is live.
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
        self.counted = self.counted.saturating_sub(round64k(bytes));
        // The buffers whose memory lies in it have their pieces released, and the
        // ray-tracing structures named in it end; so does whatever else the
        // layer holds for memory there ([`Callbacks::released`]).
        crate::pieces::released(address, PAGE << b.order);
        crate::rt::released(address, PAGE << b.order);
        if let Some(f) = callbacks().released {
            f(address, PAGE << b.order);
        }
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
            let found = (n as usize..=16)
                .filter_map(|run| self.runs[usize::from(gpu)][run].first().copied())
                .min();
            if let Some(page) = found {
                let mut s = self.small[&page];
                let slot = first_fit(s.used, n).expect("a page indexed by its longest free run has it");
                s.used |= (((1u32 << n) - 1) as u16) << slot;
                self.set_small(page, s);
                return Some(self.address(page) + slot as usize * SLOT);
            }
        }
        if t.used() == t.budget() {
            add(REFUSED_BUDGET, 1);
            return None;
        }
        self.settle();
        let Some(page) = self.buddy.take(0) else {
            add(REFUSED_ROOM, 1);
            return None;
        };
        if !self.commit(page, 1) {
            self.buddy.give(page, 0);
            add(REFUSED_ROOM, 1);
            return None;
        }
        t.set_used(t.used() + PAGE as u64);
        self.counted += PAGE as u64;
        self.set_small(page, Small { gpu, used: ((1u32 << n) - 1) as u16 });
        add(SMALL_PAGES, 1);
        Some(self.address(page))
    }

    /// Gives back `n` slots from `address` (the title's
    /// `xmem_pager_free_small`): a page handed out as a one-page block
    /// becomes a small page first, all of its slots handed out; a small page
    /// emptied goes back, and takes 64 KiB from the title's count.
    fn unslot(&mut self, t: &Locked, address: usize, n: u32, what: &str) {
        let Some(page) = self.page_of(address) else {
            breach(format_args!("{what}: {address:#x} is outside the arena; nothing is given back"));
            return;
        };
        let slot = ((address - self.address(page)) / SLOT) as u32;
        if n == 0 || slot + n > 16 || !address.is_multiple_of(SLOT) {
            breach(format_args!(
                "{what}: {n} slots from {address:#x} do not lie in one small page; nothing is given back"
            ));
            return;
        }
        if !self.small.contains_key(&page) {
            match self.blocks.get(&page) {
                Some(b) if b.order == 0 => {
                    let gpu = b.kind == Kind::Gpu;
                    self.blocks.remove(&page);
                    // Its 64 KiB stay counted, as the small page's.
                    self.set_small(page, Small { gpu, used: u16::MAX });
                    add(MADE_SMALL, 1);
                }
                _ => {
                    breach(format_args!(
                        "{what}: {n} slots from {address:#x}, a page that is no small page; nothing is given back"
                    ));
                    return;
                }
            }
        }
        let mut s = self.small[&page];
        let mask = (((1u32 << n) - 1) as u16) << slot;
        if s.used & mask != mask {
            breach(format_args!(
                "{what}: {n} slots from {address:#x}, of which some were not handed out (page {:#06x}); nothing is \
                 given back",
                s.used
            ));
            return;
        }
        s.used &= !mask;
        // The buffers whose memory lies in the slots have their pieces
        // released, and the ray-tracing structures named in them end; so does
        // whatever else the layer holds for memory there.
        crate::pieces::released(address, (n as usize) << 12);
        crate::rt::released(address, (n as usize) << 12);
        if let Some(f) = callbacks().released {
            f(address, (n as usize) << 12);
        }
        if s.used != 0 {
            self.set_small(page, s);
            return;
        }
        self.index(page, self.small[&page], false);
        self.small.remove(&page);
        self.give(page, 0, 1);
        t.set_used(t.used().wrapping_sub(PAGE as u64));
        self.counted = self.counted.saturating_sub(PAGE as u64);
        add(SMALL_EMPTIED, 1);
        // The title's pager unmaps it for both processors: the registry is told
        // (`DARNER_PORTED_CORE_TEX=1`; nothing otherwise), and the callback.
        let at = self.address(page);
        crate::ported_core_tex::unmapped(at, PAGE);
        if let Some(f) = callbacks().unmapped {
            f(at, PAGE);
        }
    }
}

/// A chunk of a resource map, 24 bytes from +16: `{source, destination,
/// size}`; the virtual chunks first.
///
/// # Safety
/// `map` is a live resource map with at least `i + 1` chunks.
unsafe fn chunk(map: *mut u8, i: usize) -> *mut u64 {
    // SAFETY: by the contract.
    unsafe { map.add(16 + 24 * i).cast::<u64>() }
}

/// In place of `xmem_pager_alloc_resource_map(cmds, map)`: every chunk of
/// the map gets its memory (the destination of each written in the map,
/// the map's base the first chunk's), or none does. True if they did.
///
/// # Safety
/// `map` is the title's resource map (`virtual_count` at +0,
/// `physical_count` at +1, the base at +8, the chunks from +16), alive and
/// the caller's for the call.
pub unsafe fn alloc_map(map: *mut u8) -> bool {
    let t = Locked::take();
    // SAFETY: the map's header and chunks, by the contract.
    let (virtuals, physicals) = unsafe { (usize::from(map.read()), usize::from(map.add(1).read())) };
    let count = virtuals + physicals;
    // SAFETY: as above.
    let size = |i: usize| unsafe { chunk(map, i).add(2).read_unaligned() };
    // The title's estimate before any hand-out: blocks by their 64 KiB, the
    // slots of the small chunks (4 KiB each, summed in 32 bits) by the 64
    // KiB pages they would fill together.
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
        add(REFUSED_BUDGET, 1);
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
        let at = if s < BIG {
            st.slots(&t, slots_for(s), gpu)
        } else {
            st.block(round64k(s), if gpu { Kind::Gpu } else { Kind::Cpu })
        };
        let Some(at) = at else { break };
        // SAFETY: as above.
        unsafe { chunk(map, i).add(1).write_unaligned(at as u64) };
        done += 1;
    }
    if done < count {
        // What was handed out goes back, the last first; the title's count
        // keeps only what its small pages did.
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
        add(REFUSED_MAPS, 1);
        return false;
    }
    for i in 0..count {
        let s = size(i);
        let gpu = i >= virtuals;
        if s >= BIG {
            t.set_used(t.used().wrapping_add(round64k(s)));
            add(if gpu { BLOCKS_GPU } else { BLOCKS_CPU }, 1);
        } else {
            add(if gpu { SLOTS_GPU } else { SLOTS_CPU }, 1);
        }
    }
    t.peak();
    // SAFETY: as above; the title's map takes its first chunk's address as
    // its base (whatever +24 holds when the map is empty).
    unsafe { map.add(8).cast::<u64>().write_unaligned(map.add(24).cast::<u64>().read_unaligned()) };
    true
}

/// The slots of a small chunk of `size` bytes; a chunk of no bytes takes
/// one, so that its address is its own.
fn slots_for(size: u64) -> u32 {
    (size.wrapping_add(4095) >> 12).clamp(1, 16) as u32
}

/// In place of `xmem_pager_free_resource_map(cmds, map)`: the map's chunks
/// go back, but with a page count at +2 (`small_pages`) the last virtual
/// chunk keeps its first `small_pages` slots (as a small page), and the
/// title's loop then walks one chunk fewer from the first.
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
    // The first physical chunk, as the header says.
    let first_physical = virtuals;
    if kept != 0 && virtuals != 0 {
        let i = virtuals - 1;
        let (at, size) = (field(i, 1) as usize, field(i, 2));
        trim(st, &t, at, size, kept);
        virtuals -= 1;
    } else if kept != 0 {
        breach(format_args!("a map with a page count and no virtual chunk; the count is not read"));
    }
    if kept != 0 && physicals != 0 {
        breach(format_args!(
            "a map with a page count and {physicals} physical chunks: the title's release walks its chunks from the \
             first to one before the last, as here"
        ));
    }
    for i in 0..virtuals + physicals {
        let (at, size) = (field(i, 1) as usize, field(i, 2));
        let gpu = i >= first_physical;
        if size < BIG {
            st.unslot(&t, at, slots_for(size), "a map's small chunk");
            add(if gpu { FREED_SLOTS_GPU } else { FREED_SLOTS_CPU }, 1);
            continue;
        }
        let bytes = round64k(size);
        if st.unblock(at, bytes, if gpu { Kind::Gpu } else { Kind::Cpu }, "a map's chunk").is_none() {
            continue;
        }
        t.set_used(t.used().wrapping_sub(bytes));
        add(if gpu { FREED_GPU } else { FREED_CPU }, 1);
        // A GPU chunk unmapped: the registry is told (`DARNER_PORTED_CORE_TEX=1`;
        // nothing otherwise), and the callback.
        if gpu {
            crate::ported_core_tex::unmapped(at, bytes as usize);
        }
        if let (true, Some(f)) = (gpu, callbacks().unmapped) {
            f(at, bytes as usize);
        }
    }
}

/// The trim of the chunk at `at`, `size` bytes, to its first `kept` slots
/// (the title's release of a map with a page count): the 64 KiB pages past
/// the kept slots' go back (and leave the title's count), and the kept
/// slots' last page becomes a small page whose slots past them go back.
fn trim(st: &mut State, t: &Locked, at: usize, size: u64, kept: u16) {
    add(TRIMS, 1);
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
            // The title's trim writer trims chunks of at most 64 KiB, which
            // are one page.
            breach(format_args!(
                "a trim of {at:#x}+{size:#x} to {kept} slots, a block of {} pages: not a shape the title makes; the \
                 chunk is kept whole",
                1u32 << b.order
            ));
            return;
        }
        if kept & 0xF != 0 {
            st.unslot(t, at + (usize::from(kept) << 12), 16 - u32::from(kept & 0xF), "a trim");
        }
        return;
    }
    // A chunk of slots: the slots past the kept ones go back. Under 61441
    // bytes the title's own arithmetic would also give back a range of
    // pages that is not there (its 64 KiB rounding of the size is 0 and of
    // the kept slots is not).
    if gone != 0 {
        breach(format_args!(
            "a trim of the small chunk {at:#x}+{size:#x} to {kept} slots, which the title's release would mishandle; \
             its slots past those go back"
        ));
    }
    let n = slots_for(size);
    if u32::from(kept) < n {
        st.unslot(t, at + (usize::from(kept) << 12), n - u32::from(kept), "a trim of a small chunk");
    }
}

/// Something the allocator was asked that does not match what it holds:
/// said loudly (the first [`SAID`] of them), counted for the report.
fn breach(what: std::fmt::Arguments) {
    const SAID: u64 = 64;
    let n = BREACHES.fetch_add(1, Relaxed);
    if n < SAID {
        tracing::error!("streamed memory: {what} (an invariant of the allocator broken; {} so far)", n + 1);
    } else if n == SAID {
        tracing::error!("streamed memory: further broken invariants are counted in the report only");
    }
}

// Per-frame counts.
const BLOCKS_CPU: usize = 0;
const BLOCKS_GPU: usize = 1;
const SLOTS_CPU: usize = 2;
const SLOTS_GPU: usize = 3;
const FREED_CPU: usize = 5;
const FREED_GPU: usize = 6;
const FREED_SLOTS_CPU: usize = 7;
const FREED_SLOTS_GPU: usize = 8;
const SMALL_PAGES: usize = 10;
const SMALL_EMPTIED: usize = 11;
const MADE_SMALL: usize = 12;
const TRIMS: usize = 13;
const REFUSED_BUDGET: usize = 14;
const REFUSED_MAPS: usize = 15;
const REFUSED_ROOM: usize = 16;
const RESTED: usize = 21;
const COMMITS: usize = 22;
const DECOMMITS: usize = 23;
/// Nanoseconds in the system's commits and decommits.
const SYSTEM_NS: usize = 24;
/// Asks whether a storage read writes a block ([`State::written`]), and
/// the nanoseconds in them.
const IN_FLIGHT_ASKS: usize = 25;
const IN_FLIGHT_NS: usize = 26;
const COUNTS: usize = 27;

static FRAME: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];
static BREACHES: AtomicU64 = AtomicU64::new(0);
/// Bytes of the arena committed now.
static COMMITTED: AtomicU64 = AtomicU64::new(0);

fn add(i: usize, n: u64) {
    FRAME[i].fetch_add(n, Relaxed);
}

/// The allocator's frame line (the counts since the last line, per frame),
/// in every build, beside the line of changes of title memory's mapping
/// (`crate::host`), or from [`tick`].
pub fn line(frames: f64) {
    if ARENA[1].load(Relaxed) == 0 {
        return;
    }
    let c: [f64; COUNTS] = std::array::from_fn(|i| FRAME[i].swap(0, Relaxed) as f64 / frames);
    // The registry walk and allocator lock below are only for the debug
    // line. Do not stop a title present or streaming worker for a hidden line.
    if !tracing::enabled!(tracing::Level::DEBUG) {
        return;
    }
    let (counted, resting) = state().as_ref().map_or((0, 0), |s| (s.counted, s.resting.len()));
    let t = title();
    // SAFETY: the title's counters, eight bytes each in its image; read
    // without its lock, for the log.
    let (used, budget) =
        unsafe { ((t.used as *const u64).read_volatile(), (t.budget as *const u64).read_volatile()) };
    let mb = |b: u64| b as f64 / (1 << 20) as f64;
    // (the port source's figures of the textures placed in the arena and of the pages
    // given up, `crate::texevents` and `crate::mips`, are cut by the merge.)
    tracing::debug!(
        "streamed memory per frame (the layer's allocator): handed out {:.1} CPU blocks, {:.1} GPU blocks, {:.1} CPU \
         slot runs, {:.1} GPU slot runs ({:.1} new small pages); given back {:.1} CPU blocks, {:.1} GPU blocks, \
         {:.1} CPU slot runs, {:.1} GPU slot runs ({:.1} small pages emptied, {:.2} trims, {:.2} blocks made small \
         pages); refused {:.2} for the budget, {:.2} maps undone, {:.2} for room in the arena; blocks given back \
         under a read {:.2} (resting now {}); now in use {:.1} MB by its count, {:.1} MB by the title's \
         (g_mem_stream_pool_used, budget {:.1} MB), arena committed {:.1} MB ({:.1} commits and {:.1} decommits a \
         frame, {:.3} ms in them); {:.1} asks whether a storage read writes a block, {:.3} ms in them; \
         broken invariants since the start {}",
        c[BLOCKS_CPU],
        c[BLOCKS_GPU],
        c[SLOTS_CPU],
        c[SLOTS_GPU],
        c[SMALL_PAGES],
        c[FREED_CPU],
        c[FREED_GPU],
        c[FREED_SLOTS_CPU],
        c[FREED_SLOTS_GPU],
        c[SMALL_EMPTIED],
        c[TRIMS],
        c[MADE_SMALL],
        c[REFUSED_BUDGET],
        c[REFUSED_MAPS],
        c[REFUSED_ROOM],
        c[RESTED],
        resting,
        mb(counted),
        mb(used),
        mb(budget),
        mb(COMMITTED.load(Relaxed)),
        c[COMMITS],
        c[DECOMMITS],
        c[SYSTEM_NS] / 1e6,
        c[IN_FLIGHT_ASKS],
        c[IN_FLIGHT_NS] / 1e6,
        BREACHES.load(Relaxed),
    );
}

/// Frames counted by [`tick`] since its last line, and when that was.
static TICKS: AtomicU64 = AtomicU64::new(0);
static LAST_LINE: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// Called once a frame: writes the frame line about once a second, with
/// the counts per frame over the frames since the last one.
pub fn tick() {
    let frames = TICKS.fetch_add(1, Relaxed) + 1;
    let now = std::time::Instant::now();
    let mut last = LAST_LINE.lock().unwrap_or_else(|e| e.into_inner());
    let since = *last.get_or_insert(now);
    if now.duration_since(since) < std::time::Duration::from_secs(1) {
        return;
    }
    *last = Some(now);
    drop(last);
    TICKS.store(0, Relaxed);
    line(frames as f64);
}

/// One line for Darner's stream memory log (`apps/*/src/mips.rs`): what the arena has
/// committed of what it reserved, when it is open.
pub fn summary() -> Option<String> {
    let reserved = ARENA[1].load(Relaxed);
    (reserved != 0).then(|| {
        format!(
            "stream arena (ported pager): {} MB committed of {} MB reserved, {} broken invariants",
            COMMITTED.load(Relaxed) >> 20,
            reserved >> 20,
            BREACHES.load(Relaxed)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    use std::sync::{Once, OnceLock};

    // The allocator is global state: the tests that use it take this first.
    static SERIAL: Mutex<()> = Mutex::new(());

    /// The fake arena: never touched, only addressed.
    const BASE: usize = 0x10_0000_0000;

    /// The memory the "title" keeps its counters in.
    #[repr(C)]
    struct TitleMem {
        used: u64,
        budget: u64,
        peak: u64,
        categories: [u64; CATEGORIES],
        starved: u8,
    }

    static TITLE_MEM: OnceLock<usize> = OnceLock::new();
    static LOCKS: AtomicU64 = AtomicU64::new(0);
    static UNLOCKS: AtomicU64 = AtomicU64::new(0);

    extern "system" fn fake_lock(_: usize) {
        LOCKS.fetch_add(1, SeqCst);
    }
    extern "system" fn fake_unlock(_: usize) {
        UNLOCKS.fetch_add(1, SeqCst);
    }

    /// The range a "storage read" writes: (start, len), len 0 for none.
    static READ: Mutex<(usize, usize)> = Mutex::new((0, 0));
    fn fake_in_flight(at: usize, len: usize) -> bool {
        let (s, l) = *READ.lock().unwrap();
        l != 0 && at < s + l && s < at + len
    }

    /// What the stub commit holds: committed pages by address, and whether
    /// to refuse.
    static COMMITTED_PAGES: Mutex<BTreeSet<usize>> = Mutex::new(BTreeSet::new());
    static REFUSE: AtomicBool = AtomicBool::new(false);
    fn stub_commit(at: usize, len: usize) -> Result<(), std::io::Error> {
        if REFUSE.load(SeqCst) {
            return Err(std::io::Error::other("refused by the test"));
        }
        let mut set = COMMITTED_PAGES.lock().unwrap_or_else(|e| e.into_inner());
        for p in (at..at + len).step_by(PAGE) {
            assert!(set.insert(p), "page {p:#x} committed twice: a hand-out took a page that was not free");
        }
        Ok(())
    }
    fn stub_decommit(at: usize, len: usize) -> Result<(), std::io::Error> {
        let mut set = COMMITTED_PAGES.lock().unwrap_or_else(|e| e.into_inner());
        for p in (at..at + len).step_by(PAGE) {
            assert!(set.remove(&p), "page {p:#x} decommitted but not committed");
        }
        Ok(())
    }
    fn committed() -> usize {
        COMMITTED_PAGES.lock().unwrap().len()
    }

    static EVENTS: Mutex<Vec<(&'static str, usize, usize)>> = Mutex::new(Vec::new());
    fn on_released(a: usize, l: usize) {
        EVENTS.lock().unwrap().push(("released", a, l));
    }
    fn on_unmapped(a: usize, l: usize) {
        EVENTS.lock().unwrap().push(("unmapped", a, l));
    }
    fn on_opened(a: usize, l: usize) {
        EVENTS.lock().unwrap().push(("opened", a, l));
    }

    fn mem() -> &'static mut TitleMem {
        // SAFETY: a leaked allocation, used by one test at a time (SERIAL).
        unsafe { &mut *(*TITLE_MEM.get().unwrap() as *mut TitleMem) }
    }

    /// The test arena of `pages` pages, an empty title count with a budget
    /// of `budget_pages` pages, the stubs in place.
    fn setup(pages: u32, budget_pages: u64) -> std::sync::MutexGuard<'static, ()> {
        let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            let m = Box::leak(Box::new(TitleMem { used: 0, budget: 0, peak: 0, categories: [0; CATEGORIES], starved: 0 }));
            let at = m as *mut TitleMem as usize;
            TITLE_MEM.set(at).unwrap();
            install(
                Title {
                    lock: 0,
                    lock_fn: fake_lock as extern "system" fn(usize) as usize,
                    unlock_fn: fake_unlock as extern "system" fn(usize) as usize,
                    used: at + std::mem::offset_of!(TitleMem, used),
                    budget: at + std::mem::offset_of!(TitleMem, budget),
                    starved: at + std::mem::offset_of!(TitleMem, starved),
                    peak: at + std::mem::offset_of!(TitleMem, peak),
                    categories: at + std::mem::offset_of!(TitleMem, categories),
                },
                fake_in_flight,
                None,
            );
        });
        set_vm(Vm { commit: stub_commit, decommit: stub_decommit });
        set_callbacks(Callbacks::default());
        *READ.lock().unwrap() = (0, 0);
        COMMITTED_PAGES.lock().unwrap().clear();
        COMMITTED.store(0, Relaxed);
        REFUSE.store(false, SeqCst);
        EVENTS.lock().unwrap().clear();
        let m = mem();
        m.used = 0;
        m.budget = budget_pages * PAGE as u64;
        m.peak = 0;
        m.starved = 0;
        open(BASE, pages as usize * PAGE);
        guard
    }

    /// A resource map in memory: `virtuals` and `physicals` chunk sizes,
    /// `kept` the page count at +2.
    struct Map(Vec<u64>);

    impl Map {
        fn new(virtuals: &[u64], physicals: &[u64], kept: u16) -> Map {
            let mut m = Map(vec![0u64; 2 + 3 * (virtuals.len() + physicals.len())]);
            let p = m.ptr();
            // SAFETY: the vector holds the header and the chunks.
            unsafe {
                p.write(virtuals.len() as u8);
                p.add(1).write(physicals.len() as u8);
                p.add(2).cast::<u16>().write_unaligned(kept);
            }
            for (i, &s) in virtuals.iter().chain(physicals).enumerate() {
                m.0[2 + 3 * i + 2] = s;
            }
            m
        }
        fn ptr(&mut self) -> *mut u8 {
            self.0.as_mut_ptr().cast()
        }
        fn at(&self, i: usize) -> usize {
            self.0[2 + 3 * i + 1] as usize
        }
        fn size(&self, i: usize) -> u64 {
            self.0[2 + 3 * i + 2]
        }
        fn alloc(&mut self) -> bool {
            // SAFETY: a map made above.
            unsafe { alloc_map(self.ptr()) }
        }
        fn free(&mut self) {
            // SAFETY: as above.
            unsafe { free_map(self.ptr()) }
        }
    }

    fn breaches() -> u64 {
        BREACHES.load(Relaxed)
    }
    fn st<R>(f: impl FnOnce(&State) -> R) -> R {
        f(state().as_ref().unwrap())
    }

    #[test]
    fn slot_helpers() {
        assert_eq!(longest_free(0), (0, 16));
        assert_eq!(longest_free(0b0000_0000_0000_0111), (3, 13));
        assert_eq!(longest_free(0b0000_1111_0000_0000), (0, 8));
        assert_eq!(longest_free(u16::MAX).1, 0);
        assert_eq!(first_fit(0, 16), Some(0));
        assert_eq!(first_fit(0b0011, 2), Some(2));
        assert_eq!(first_fit(0b0101, 2), Some(3));
        assert_eq!(first_fit(0x00FF, 9), None);
        assert_eq!(first_fit(0x00FF, 8), Some(8));
        assert_eq!(slots_for(0), 1);
        assert_eq!(slots_for(1), 1);
        assert_eq!(slots_for(4096), 1);
        assert_eq!(slots_for(4097), 2);
        assert_eq!(slots_for(61440), 15);
        assert_eq!(order_for(1), 0);
        assert_eq!(order_for(PAGE as u64), 0);
        assert_eq!(order_for(PAGE as u64 + 1), 1);
        assert_eq!(order_for(5 * PAGE as u64), 3);
    }

    #[test]
    fn buddy_takes_lowest_and_coalesces() {
        // 11 pages: 8 + 2 + 1.
        let mut b = Buddy::new(11);
        assert_eq!(b.free[3], BTreeSet::from([0]));
        assert_eq!(b.free[1], BTreeSet::from([8]));
        assert_eq!(b.free[0], BTreeSet::from([10]));
        // The lowest free page that fits, split from the 8.
        assert_eq!(b.take(0), Some(0));
        assert_eq!(b.take(0), Some(1));
        assert_eq!(b.take(1), Some(2));
        assert_eq!(b.take(2), Some(4));
        // 8..10 and 10 remain; a block of 4 does not fit.
        assert_eq!(b.take(2), None);
        assert_eq!(b.take(1), Some(8));
        assert_eq!(b.take(0), Some(10));
        assert_eq!(b.take(0), None);
        for (at, order) in [(4, 2), (2, 1), (1, 0), (0, 0), (8, 1), (10, 0)] {
            b.give(at, order);
        }
        // All of it coalesced again, as at the start.
        let fresh = Buddy::new(11);
        assert_eq!(b.free, fresh.free);
    }

    #[test]
    fn blocks_are_aligned_and_never_overlap() {
        let _g = setup(256, 1 << 20);
        let mut live: Vec<(Map, usize)> = Vec::new();
        let mut rng = 0x1234_5678_9ABC_DEF0u64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for step in 0..600 {
            if live.len() > 12 || (!live.is_empty() && next() % 3 == 0) {
                let i = next() as usize % live.len();
                let (mut m, _) = live.swap_remove(i);
                m.free();
            } else {
                let size = BIG + next() % (9 * PAGE as u64);
                let mut m = if next() % 2 == 0 { Map::new(&[size], &[], 0) } else { Map::new(&[], &[size], 0) };
                if m.alloc() {
                    let at = m.at(0);
                    let order = order_for(round64k(size));
                    let len = PAGE << order;
                    assert_eq!((at - BASE) % len, 0, "step {step}: block of {len:#x} at {at:#x} not aligned to its size");
                    for (o, _) in &live {
                        let (oa, ol) = (o.at(0), PAGE << order_for(round64k(o.size(0))));
                        assert!(at + len <= oa || oa + ol <= at, "step {step}: {at:#x}+{len:#x} overlaps {oa:#x}+{ol:#x}");
                    }
                    assert!(at >= BASE && at + len <= BASE + 256 * PAGE);
                    live.push((m, len));
                }
            }
            // What the stub holds committed is what is live, its chunk's pages only.
            let want: usize = live.iter().map(|(m, _)| (round64k(m.size(0)) / PAGE as u64) as usize).sum();
            assert_eq!(committed(), want, "step {step}");
        }
        for (mut m, _) in live {
            m.free();
        }
        assert_eq!(committed(), 0);
        assert_eq!(mem().used, 0);
        st(|s| {
            assert_eq!(s.counted, 0);
            assert!(s.blocks.is_empty() && s.small.is_empty() && s.resting.is_empty());
            assert_eq!(s.buddy.free, Buddy::new(256).free, "everything coalesced again");
        });
    }

    #[test]
    fn small_chunks_take_slot_runs_first_fit() {
        let _g = setup(8, 1 << 20);
        // Chunks of 1, 2 and 3 slots, then the rest of the page.
        let mut a = Map::new(&[100, 5000, 12288], &[], 0);
        assert!(a.alloc());
        assert_eq!(a.at(0), BASE);
        assert_eq!(a.at(1), BASE + SLOT);
        assert_eq!(a.at(2), BASE + 3 * SLOT);
        assert_eq!(mem().used, PAGE as u64, "one small page counted");
        // 10 slots left in page 0 (6..16): a 10-slot chunk takes them all.
        let mut b = Map::new(&[10 * 4096], &[], 0);
        assert!(b.alloc());
        assert_eq!(b.at(0), BASE + 6 * SLOT);
        // The page is full: one more slot opens page 1.
        let mut c = Map::new(&[4096], &[], 0);
        assert!(c.alloc());
        assert_eq!(c.at(0), BASE + PAGE);
        assert_eq!(mem().used, 2 * PAGE as u64);
        // Free the 2-slot chunk: its hole is the first run that fits 2 slots, ahead of page 1.
        let mut a2 = Map::new(&[5000], &[], 0);
        a2.0[2 + 1] = a.at(1) as u64;
        a2.free();
        let mut e = Map::new(&[8192], &[], 0);
        assert!(e.alloc());
        assert_eq!(e.at(0), BASE + SLOT, "the freed hole, not page 1");
        // A chunk of no bytes still takes a slot of its own.
        let mut z = Map::new(&[0], &[], 0);
        assert!(z.alloc());
        assert_eq!(z.at(0), BASE + PAGE + SLOT);
        // Emptying page 1 (its two slots) gives its 64 KiB back, decommitted.
        assert_eq!(committed(), 2);
        let (mut z2, mut c2) = (Map::new(&[0], &[], 0), Map::new(&[4096], &[], 0));
        z2.0[2 + 1] = z.at(0) as u64;
        c2.0[2 + 1] = c.at(0) as u64;
        z2.free();
        c2.free();
        assert_eq!(committed(), 1);
        assert_eq!(mem().used, PAGE as u64);
        st(|s| assert!(!s.small.contains_key(&1)));
    }

    #[test]
    fn cpu_and_gpu_chunks_never_share_a_small_page() {
        let _g = setup(8, 1 << 20);
        let mut m = Map::new(&[4096], &[4096], 0);
        assert!(m.alloc());
        assert_eq!(m.at(0), BASE);
        assert_eq!(m.at(1), BASE + PAGE, "the GPU's chunk takes a page of its own");
        let mut m2 = Map::new(&[4096, 4096], &[4096, 4096], 0);
        assert!(m2.alloc());
        assert_eq!(m2.at(0), BASE + SLOT);
        assert_eq!(m2.at(1), BASE + 2 * SLOT);
        assert_eq!(m2.at(2), BASE + PAGE + SLOT);
        assert_eq!(m2.at(3), BASE + PAGE + 2 * SLOT);
        st(|s| {
            assert!(!s.small[&0].gpu);
            assert!(s.small[&1].gpu);
        });
        // A map's base is its first chunk's address.
        assert_eq!(m2.0[1] as usize, m2.at(0));
    }

    #[test]
    fn trim_keeps_the_first_slots() {
        let _g = setup(8, 1 << 20);
        // A one-page chunk (64 KiB: a block) trimmed to 3 slots at its map's release.
        let mut m = Map::new(&[PAGE as u64], &[], 3);
        assert!(m.alloc());
        assert_eq!(m.at(0), BASE);
        assert_eq!(mem().used, PAGE as u64);
        let before = breaches();
        m.free();
        assert_eq!(breaches(), before, "the shape the title makes is no breach");
        // The page is a small page now, its first 3 slots still out, the title's count unchanged.
        st(|s| {
            assert!(s.blocks.is_empty());
            assert_eq!(s.small[&0].used, 0b111);
            assert!(!s.small[&0].gpu);
        });
        assert_eq!(mem().used, PAGE as u64);
        assert_eq!(committed(), 1);
        // The next slot of the CPU's class is slot 3 of that page.
        let mut n = Map::new(&[4096], &[], 0);
        assert!(n.alloc());
        assert_eq!(n.at(0), BASE + 3 * SLOT);
        // Giving the kept slots back (a map whose chunk is those 3 slots) empties and frees the page.
        let mut k = Map::new(&[3 * 4096], &[], 0);
        k.0[2 + 1] = BASE as u64;
        k.free();
        let mut n2 = Map::new(&[4096], &[], 0);
        n2.0[2 + 1] = (BASE + 3 * SLOT) as u64;
        n2.free();
        assert_eq!(committed(), 0);
        assert_eq!(mem().used, 0);
    }

    #[test]
    fn trim_of_a_small_chunk_is_said_and_keeps_its_first_slots() {
        let _g = setup(8, 1 << 20);
        let mut m = Map::new(&[8 * 4096], &[], 3);
        assert!(m.alloc());
        let before = breaches();
        m.free();
        // The port source's own check: the title's arithmetic would mishandle this shape.
        assert_eq!(breaches(), before + 1);
        st(|s| assert_eq!(s.small[&0].used, 0b111));
    }

    #[test]
    fn releases_of_a_wrong_shape_are_refused() {
        let _g = setup(16, 1 << 20);
        let mut m = Map::new(&[3 * PAGE as u64], &[], 0);
        assert!(m.alloc());
        let at = m.at(0);
        let used = mem().used;
        let held = |label: &str| {
            st(|s| assert_eq!(s.blocks.len(), 1, "{label}: the block is still live"));
            assert_eq!(mem().used, used, "{label}");
            assert_eq!(committed(), 3, "{label}");
        };
        let release = |at: usize, size: u64, gpu: bool| {
            let (v, p): (&[u64], &[u64]) = if gpu { (&[], &[size]) } else { (&[size], &[]) };
            let mut w = Map::new(v, p, 0);
            w.0[2 + 1] = at as u64;
            let before = breaches();
            w.free();
            assert_eq!(breaches(), before + 1);
        };
        // Not the block's first page.
        release(at + PAGE, 3 * PAGE as u64, false);
        held("inside");
        // A page nobody holds.
        release(at + 8 * PAGE, 3 * PAGE as u64, false);
        held("free page");
        // The other processor's kind.
        release(at, 3 * PAGE as u64, true);
        held("wrong kind");
        // More than the block holds (the block is 4 pages).
        release(at, 5 * PAGE as u64, false);
        held("too large");
        // Outside the arena.
        release(BASE - PAGE, 3 * PAGE as u64, false);
        held("outside");
        // Slots: of a page that is no small page, of a free page, misaligned, past the page's end.
        let small = |at: usize, size: u64| {
            let mut w = Map::new(&[size], &[], 0);
            w.0[2 + 1] = at as u64;
            let before = breaches();
            w.free();
            assert_eq!(breaches(), before + 1, "small chunk at {at:#x}");
        };
        small(at, 4096);
        small(BASE + 10 * PAGE, 4096);
        held("slots of a block");
        let mut s = Map::new(&[2 * 4096], &[], 0);
        assert!(s.alloc());
        let page = s.at(0) & !(PAGE - 1);
        small(s.at(0) + 4096, 2 * 4096); // slot 1..3 where only 0..2 are out
        small(s.at(0) + 100, 4096); // not on a slot
        small(page + 15 * 4096, 2 * 4096); // slots 15 and 16
        st(|st| assert_eq!(st.small[&((page - BASE) as u32 / PAGE as u32)].used, 0b11));
        // The right release still works.
        s.free();
        let before = breaches();
        let mut w = Map::new(&[3 * PAGE as u64], &[], 0);
        w.0[2 + 1] = at as u64;
        w.free();
        assert_eq!(breaches(), before);
        assert_eq!(committed(), 0);
        assert_eq!(mem().used, 0);
    }

    #[test]
    fn a_block_under_a_read_rests_until_it_is_done() {
        let _g = setup(4, 1 << 20);
        let mut m = Map::new(&[PAGE as u64 * 2], &[], 0);
        assert!(m.alloc());
        assert_eq!(m.at(0), BASE);
        assert_eq!(committed(), 2);
        // A read writes the second page of it.
        *READ.lock().unwrap() = (BASE + PAGE, 4096);
        m.free();
        st(|s| assert_eq!(s.resting.len(), 1));
        assert_eq!(committed(), 2, "it stays committed while it rests");
        assert_eq!(mem().used, 0, "the title's count leaves at the release");
        // The arena has 4 pages; the resting block's two are not offered: a 4-page block does not fit...
        let mut big = Map::new(&[PAGE as u64 * 4], &[], 0);
        assert!(!big.alloc());
        // ... and a 2-page block comes from the pages after it.
        let mut next = Map::new(&[PAGE as u64 * 2], &[], 0);
        assert!(next.alloc());
        assert_eq!(next.at(0), BASE + 2 * PAGE);
        st(|s| assert_eq!(s.resting.len(), 1, "still under its read"));
        next.free();
        // The read ends: the next hand-out settles it, decommits it and takes the lowest block again.
        *READ.lock().unwrap() = (0, 0);
        let mut again = Map::new(&[PAGE as u64 * 4], &[], 0);
        assert!(again.alloc());
        assert_eq!(again.at(0), BASE);
        st(|s| assert!(s.resting.is_empty()));
        assert_eq!(committed(), 4);
        again.free();
        assert_eq!(committed(), 0);
    }

    #[test]
    fn an_emptied_small_page_under_a_read_rests() {
        let _g = setup(2, 1 << 20);
        let mut m = Map::new(&[4096], &[], 0);
        assert!(m.alloc());
        *READ.lock().unwrap() = (BASE, PAGE);
        m.free();
        st(|s| assert_eq!(s.resting.len(), 1));
        assert_eq!(mem().used, 0);
        // A new small page comes from the other page, not the resting one.
        let mut n = Map::new(&[4096], &[], 0);
        assert!(n.alloc());
        assert_eq!(n.at(0), BASE + PAGE);
        *READ.lock().unwrap() = (0, 0);
        n.free();
        let mut o = Map::new(&[4096], &[], 0);
        assert!(o.alloc());
        assert_eq!(o.at(0), BASE);
    }

    #[test]
    fn the_budget_counter_and_refusals() {
        let _g = setup(32, 6);
        // Blocks add their chunk's size rounded to 64 KiB, at the map's success.
        let mut a = Map::new(&[2 * PAGE as u64 + 1], &[PAGE as u64 * 2], 0);
        assert!(a.alloc());
        assert_eq!(mem().used, 5 * PAGE as u64);
        assert_eq!(mem().peak, 5 * PAGE as u64);
        assert_eq!(mem().starved, 0);
        // The estimate of the next does not fit under the budget: refused, the flag set, nothing taken.
        let before = st(|s| s.counted);
        let mut b = Map::new(&[2 * PAGE as u64], &[], 0);
        assert!(!b.alloc());
        assert_eq!(mem().starved, 1);
        assert_eq!(mem().used, 5 * PAGE as u64);
        assert_eq!(st(|s| s.counted), before);
        assert_eq!(committed(), 5);
        // Slots: a new small page is 64 KiB more; the sixth page is the last.
        mem().starved = 0;
        let mut s = Map::new(&[4096], &[], 0);
        assert!(s.alloc());
        assert_eq!(mem().used, 6 * PAGE as u64);
        // A chunk of no bytes passes the title's estimate (no slots counted), but the new small page
        // it needs (no GPU one exists yet) is refused where the count equals the budget.
        let refused = FRAME[REFUSED_BUDGET].load(Relaxed);
        let mut zero = Map::new(&[], &[0], 0);
        assert!(!zero.alloc());
        assert!(FRAME[REFUSED_BUDGET].load(Relaxed) > refused);
        assert_eq!(mem().used, 6 * PAGE as u64);
        // Standing at the budget: the title's estimate (a 64 KiB page for any slots) refuses even a
        // chunk that would fit in the existing small page.
        let mut s2 = Map::new(&[4096], &[], 0);
        let refused = FRAME[REFUSED_BUDGET].load(Relaxed);
        assert!(!s2.alloc());
        assert_eq!(mem().starved, 1);
        assert!(FRAME[REFUSED_BUDGET].load(Relaxed) > refused);
        // Freeing gives the counts back, the peak stays.
        a.free();
        assert_eq!(mem().used, PAGE as u64);
        // Room again: the slot comes from the existing page, and a GPU slot takes a page of its own.
        assert!(s2.alloc());
        assert_eq!(s2.at(0), s.at(0) + SLOT);
        assert_eq!(mem().used, PAGE as u64);
        let mut gpu = Map::new(&[], &[4096], 0);
        assert!(gpu.alloc());
        assert_eq!(gpu.at(0) & (PAGE - 1), 0);
        assert_ne!(gpu.at(0) & !(PAGE - 1), s.at(0) & !(PAGE - 1));
        assert_eq!(mem().used, 2 * PAGE as u64);
        assert_eq!(mem().peak, 6 * PAGE as u64);
    }

    #[test]
    fn a_map_that_fails_part_way_is_undone() {
        // 4 pages: the first chunk (2 pages) fits, the second (4) does not.
        let _g = setup(4, 1 << 20);
        let mut m = Map::new(&[2 * PAGE as u64], &[4 * PAGE as u64], 0);
        let refused = FRAME[REFUSED_MAPS].load(Relaxed);
        assert!(!m.alloc());
        assert!(FRAME[REFUSED_MAPS].load(Relaxed) > refused);
        assert_eq!(committed(), 0);
        assert_eq!(mem().used, 0);
        st(|s| {
            assert!(s.blocks.is_empty());
            assert_eq!(s.counted, 0);
            assert_eq!(s.buddy.free, Buddy::new(4).free);
        });
        // Small chunks of a failed map go back too.
        let mut n = Map::new(&[4096, 3 * 4096], &[4 * PAGE as u64], 0);
        assert!(!n.alloc());
        assert_eq!(committed(), 0);
        assert_eq!(mem().used, 0);
    }

    #[test]
    fn the_hosts_refusal_to_commit_refuses_the_hand_out() {
        let _g = setup(4, 1 << 20);
        REFUSE.store(true, SeqCst);
        let mut m = Map::new(&[2 * PAGE as u64], &[], 0);
        assert!(!m.alloc());
        let mut s = Map::new(&[4096], &[], 0);
        assert!(!s.alloc());
        REFUSE.store(false, SeqCst);
        st(|s| assert_eq!(s.buddy.free, Buddy::new(4).free, "the pages went back"));
        assert_eq!(mem().used, 0);
        assert!(m.alloc());
    }

    #[test]
    fn callbacks_hear_releases_and_the_opening() {
        let _g = setup(8, 1 << 20);
        set_callbacks(Callbacks { released: Some(on_released), unmapped: Some(on_unmapped), opened: Some(on_opened) });
        open(BASE, 8 * PAGE);
        assert_eq!(EVENTS.lock().unwrap().as_slice(), &[("opened", BASE, 8 * PAGE)]);
        EVENTS.lock().unwrap().clear();
        let mut m = Map::new(&[PAGE as u64 * 3], &[PAGE as u64, 4096], 0);
        assert!(m.alloc());
        m.free();
        let ev = EVENTS.lock().unwrap().clone();
        // The CPU block (4 pages) is released; the GPU block is released and unmapped;
        // the GPU's small page is released by slot, emptied and unmapped.
        assert!(ev.contains(&("released", m.at(0), 4 * PAGE)));
        assert!(ev.contains(&("released", m.at(1), PAGE)));
        assert!(ev.contains(&("unmapped", m.at(1), PAGE)));
        assert!(ev.contains(&("released", m.at(2), 4096)));
        assert!(ev.contains(&("unmapped", m.at(2) & !(PAGE - 1), PAGE)));
        assert!(!ev.iter().any(|e| e.0 == "unmapped" && e.1 == m.at(0)), "a CPU block is not unmapped");
    }

    #[test]
    fn arena_queries_and_the_lock_is_balanced() {
        let _g = setup(8, 1 << 20);
        assert!(in_arena(BASE, PAGE));
        assert!(in_arena(BASE, 8 * PAGE));
        assert!(!in_arena(BASE, 8 * PAGE + 1));
        assert!(!in_arena(BASE - 1, 2));
        assert!(!in_arena(usize::MAX - 1, 8));
        assert!(meets_window(BASE as u64 - 10, 11));
        assert!(!meets_window(BASE as u64 - 10, 10));
        assert!(meets_window(BASE as u64 + 8 * PAGE as u64 - 1, 100));
        assert!(!meets_window(BASE as u64 + 8 * PAGE as u64, 100));
        let (l, u) = (LOCKS.load(SeqCst), UNLOCKS.load(SeqCst));
        let mut m = Map::new(&[PAGE as u64, 4096], &[], 0);
        assert!(m.alloc());
        m.free();
        let mut big = Map::new(&[100 * PAGE as u64], &[], 0);
        assert!(!big.alloc());
        assert_eq!(LOCKS.load(SeqCst) - l, UNLOCKS.load(SeqCst) - u);
        assert_eq!(LOCKS.load(SeqCst) - l, 3);
    }

    #[test]
    fn the_frame_line_resets_the_counts() {
        let _g = setup(8, 1 << 20);
        let mut m = Map::new(&[PAGE as u64], &[], 0);
        assert!(m.alloc());
        line(1.0);
        assert_eq!(FRAME[BLOCKS_CPU].load(Relaxed), 0);
        m.free();
        assert_eq!(FRAME[FREED_CPU].load(Relaxed), 1);
        line(2.0);
        assert_eq!(FRAME[FREED_CPU].load(Relaxed), 0);
    }

    #[test]
    fn the_budget_asked_for_lowers_the_titles() {
        let _g = setup(4, 100);
        let m = mem();
        m.categories = [10 * PAGE as u64; CATEGORIES];
        ASKED.store(50 * PAGE as u64 + 123, Relaxed);
        open(BASE, 4 * PAGE);
        ASKED.store(0, Relaxed);
        assert_eq!(m.budget, 50 * PAGE as u64);
        assert_eq!(m.categories[0], 5 * PAGE as u64);
        // One at or above the title's leaves the title's.
        ASKED.store(200 * PAGE as u64, Relaxed);
        open(BASE, 4 * PAGE);
        ASKED.store(0, Relaxed);
        assert_eq!(m.budget, 50 * PAGE as u64);
    }

    #[test]
    fn auto_stream_budget_only_lowers_small_cards_without_an_asked_budget() {
        const MIB: u64 = 1 << 20;
        // An asked-for budget always stands, whatever the card.
        assert_eq!(auto_stream_budget(2000 * MIB, 8 << 30, 8 << 30), 2000 * MIB);
        assert_eq!(auto_stream_budget(2000 * MIB, 16 << 30, 16 << 30), 2000 * MIB);
        // No ask: a third of the smaller of process budget and the adapter's
        // physical memory, gated on the physical size being under 10 GiB.
        assert_eq!(auto_stream_budget(0, 8 << 30, 8 << 30), ((8 << 30) / 3) & !0xFFFF);
        assert_eq!(auto_stream_budget(0, 6 << 30, 8 << 30), 2 << 30);
        // A larger adapter whose process budget currently sits below the
        // gate (pressure, or a low --card-budget) is not a small card.
        assert_eq!(auto_stream_budget(0, 8 << 30, 16 << 30), 0);
        assert_eq!(auto_stream_budget(0, 4 << 30, 16 << 30), 0);
        // At and above the physical gate, and with either figure unknown,
        // nothing is asked for.
        assert_eq!(auto_stream_budget(0, 10 << 30, 10 << 30), 0);
        assert_eq!(auto_stream_budget(0, 16 << 30, 16 << 30), 0);
        assert_eq!(auto_stream_budget(0, 0, 0), 0);
        assert_eq!(auto_stream_budget(0, 8 << 30, 0), 0);
    }
}
