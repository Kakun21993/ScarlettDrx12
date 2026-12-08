//! The title's large write-combined memory pool as card memory the CPU maps
//! (`DARNER_REBAR_POOLS=1`; a resizable BAR; experimental, off by default).
//!
//! Off, nothing here runs: [`asked`] is false, `xmem` reserves the pool as
//! before and [`contains`] is one load that finds no pool.
//!
//! On, `XMemVirtualAlloc` asks [`make`] first for a reservation that commits
//! at once, is write-combined (the console's 0x400), picks its own place and
//! is 64 MiB to 3 GiB (the census of 2026-12-05 found one: 2.2 GB at
//! `0xd80400000`, never remapped, the title's CPU touched 1 of 1,439 armed
//! pages in a second and wrote it, 9 MB a frame copied out of it to the card).
//! The pool is a `GPU_UPLOAD` heap (card memory the CPU maps) with one buffer
//! placed over all of it, and the buffer's CPU mapping IS the title's memory:
//! the title writes it where the card reads it. No copy of it exists, so none
//! is tracked, compared, sent up, fetched back or write-watched
//! ([`crate::port::place_in`] places buffers and windows of it in the heap, as
//! for the graphics heap's twin, [`crate::heap_twin`]; nothing syncs).
//!
//! Where the mapping lands: `Map` puts a heap's CPU mapping at the start of the
//! lowest free stretch the system finds (probe item 7, `memprobe_rebar.rs`, one
//! mapping of up to 3 GiB; 4 GiB is refused). So [`steer`] chooses a stretch of
//! the title's window, holds every OTHER free stretch of the whole user
//! address space that could take the mapping (`VirtualAlloc(MEM_RESERVE)`; the
//! stretch's own head and tail too, so that the hole is exactly the pool, 2 MiB
//! aligned), makes the heap and maps it, and lets all of them go again, on every
//! path. Small stretches stay free, so other threads' small allocations go on.
//! A mapping that lands elsewhere is undone and the title's pool is reserved
//! as before.
//!
//! What the pool must not be: read by the CPU. A read of such memory is about
//! 1 us each, whatever the method (probe item 9). The title's CPU reads almost
//! none of it (the census); [`read`] counts what Darner's own code reads of it,
//! by path and by the line asking, for the per-frame line ([`log`]). What cannot be
//! left undone is read through the card ([`read_via_card`]): the card copies the
//! bytes into READBACK memory (26 GB/s, then the CPU reads that at 38.8), one
//! command list and one wait for a whole batch of reads. Today the constant
//! buffers' fills (`host::Batch::fill`) and a read-back's previous bytes
//! (`texback::read_previous`) go that way; textures are detiled by the card from
//! the pool itself (`crate::gpudetile::record_from`).
//!
//! Proper designs for later, which take the round trip away:
//! - Fills: a card copy of the fill's bytes into a card scratch buffer, with the
//!   fill's descriptor pointed there (as `host/card_steps.rs` does for fills), or
//!   descriptors pointed straight at the pool, which the card then reads live
//!   when the list runs (the console's own semantics; no copy at all, but the
//!   host wants a constant buffer view on 256 bytes, which the title's 16-byte
//!   constants do not give: raw views, `DARNER_PORT_CBV`, or the card scratch).
//! - texback: the card retiles its result (the reverse of `gpudetile`: linear to
//!   tiled) straight into the pool, merging with the old bytes where the layout
//!   is not a full overwrite by reading them on the card, with no CPU at all.
//!
//! Assumptions this relies on (a run that breaks one shows a wrong picture):
//! 1. As for the twin and in-place memory: the title does not rewrite bytes a
//!    list it submitted still reads, and what the card writes there the title
//!    reads after the fence the relay signals (the card writes in place).
//! 2. The CPU's write-combined stores are flushed before the card reads them: a
//!    submission goes through locked instructions and a queue signal after the
//!    title's writes; nothing here adds a fence of its own.
//! 3. Card memory: the pool's bytes are counted in the card ledger (as mapped
//!    card memory, `crate::cardledger`), so the textures' budget shrinks by them.
//! 4. VirtualProtect on the mapping: what it does is in the test
//!    `a_pool_on_the_card_is_written_by_the_cpu_and_read_by_the_card`
//!    (ignored, needs the card); `xmem` lets a refusal pass as success.

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows_sys::Win32::System::Memory as vm;

use crate::inplace::{Placed, PlacementBacking};

const K64: usize = 64 << 10;
const MIB: usize = 1 << 20;

/// The least and most bytes of a pool: under the first it is not worth a heap
/// of its own, and the host refuses a mapping of 4 GiB (probe item 7).
pub const LEAST: usize = 64 * MIB;
pub const MOST: usize = 3 << 30;

/// The pools at most (the registry reads them without a lock).
const POOLS: usize = 4;

/// `DARNER_REBAR_POOLS`, on unless `0`, read once.
pub fn asked() -> bool {
    crate::toggled!("DARNER_REBAR_POOLS")
}

/// Makes the host device now, if a pool may be made for an allocation of `size` with protection
/// `protect`. Called by `xmem` BEFORE it takes the title window's gate
/// (`crate::title_window::allocating`): [`make`] needs the host, and making the host loads
/// NVIDIA's libraries, which hold that gate alone (`title_window::hold`); asked under the gate,
/// the allocating thread waited for the host and the host for the gate (run `rebar-1` hung).
pub fn warm(size: usize, protect: u32) {
    if asked() && protect & 0x400 != 0 && (LEAST..=MOST).contains(&size) {
        let _ = crate::host::host();
    }
}

/// The ranges of the live pools, `[start, end)`, for readers that take no lock. A new one is
/// made and published (and the old one left, 72 bytes) whenever a pool is made or freed: a
/// handful of times in a run.
struct Ranges {
    n: usize,
    range: [(u64, u64); POOLS],
}

static RANGES: AtomicPtr<Ranges> = AtomicPtr::new(std::ptr::null_mut());

fn ranges() -> Option<&'static Ranges> {
    // (Acquire, so that the ranges' bytes are there when the pointer is: a plain load on x86.)
    // SAFETY: published pointers are leaked boxes, never freed.
    unsafe { RANGES.load(Ordering::Acquire).as_ref() }
}

/// Whether `[at, at + len)` lies inside one pool. One load, and no pool, when the switch is off.
#[inline]
pub fn contains(at: u64, len: u64) -> bool {
    let Some(r) = ranges() else { return false };
    let Some(end) = at.checked_add(len) else { return false };
    r.range[..r.n].iter().any(|&(s, e)| at >= s && end <= e)
}

/// Whether `[at, at + len)` shares a byte with a pool (a length of 0 counts as one byte).
#[inline]
pub fn overlaps(at: usize, len: usize) -> bool {
    let Some(r) = ranges() else { return false };
    let (at, end) = (at as u64, (at as u64).saturating_add(len.max(1) as u64));
    r.range[..r.n].iter().any(|&(s, e)| at < e && s < end)
}

/// Whether any pool is live (one load; false when the switch is off).
#[inline]
pub(crate) fn any() -> bool {
    ranges().is_some_and(|r| r.n > 0)
}

/// The part of `[at, end)` inside the first pool it meets, if any.
pub(crate) fn clip(at: usize, end: usize) -> Option<(usize, usize)> {
    let r = ranges()?;
    r.range[..r.n].iter().find_map(|&(s, e)| {
        let (a, b) = ((at as u64).max(s), (end as u64).min(e));
        (a < b).then_some((a as usize, b as usize))
    })
}

/// Whether a pool begins at `at`.
pub fn is_base(at: usize) -> bool {
    ranges().is_some_and(|r| r.range[..r.n].iter().any(|&(s, _)| s == at as u64))
}

/// A free stretch of the address space, `[start, end)`, 64 KiB aligned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stretch {
    start: usize,
    end: usize,
}

impl Stretch {
    /// `[start, end)` cut inward to whole 64 KiB, if anything is left.
    fn inward(start: usize, end: usize) -> Option<Stretch> {
        let (start, end) = (start.checked_next_multiple_of(K64)?, end & !(K64 - 1));
        (end > start).then_some(Stretch { start, end })
    }

    fn len(self) -> usize {
        self.end - self.start
    }
}

/// Where a mapping of `size` bytes is to land, and what must be held so that it does.
#[derive(Debug, PartialEq, Eq)]
struct Plan {
    /// The first byte, aligned.
    target: usize,
    /// What is to be held (reserved): every free stretch that could take the mapping, but the
    /// target's own hole `[target, target + hole)`, whose head and tail are held too.
    hold: Vec<Stretch>,
}

/// The plan for a mapping of `size` bytes aligned to `align` (at least 2 MiB) from `lowest`, ending
/// by `limit` (exclusive), among the free stretches `free` (in address order): the first stretch
/// that holds it takes it. `None` if none does.
fn plan(free: &[Stretch], lowest: usize, limit: usize, size: usize, align: usize) -> Option<Plan> {
    let align = align.max(2 * MIB).next_power_of_two();
    // (The hole is whole 2 MiB, in case the host rounds a mapping up.)
    let hole = size.next_multiple_of(2 * MIB);
    // Stretches smaller than this cannot take it; the 4 MiB are the host's own rounding, held
    // against.
    let big = size.saturating_sub(4 * MIB).max(K64);
    let (chosen, target) = free.iter().enumerate().find_map(|(i, s)| {
        let at = s.start.max(lowest).checked_next_multiple_of(align)?;
        (at.checked_add(size)? <= limit && at.checked_add(hole)? <= s.end).then_some((i, at))
    })?;
    let mut hold = Vec::new();
    for (i, &s) in free.iter().enumerate() {
        if i == chosen {
            hold.extend((target > s.start).then_some(Stretch { start: s.start, end: target }));
            hold.extend((s.end > target + hole).then_some(Stretch { start: target + hole, end: s.end }));
        } else if s.len() >= big {
            hold.push(s);
        }
    }
    Some(Plan { target, hold })
}

/// The free stretches of `[from, to)`, in address order.
fn walk(from: usize, to: usize) -> Vec<Stretch> {
    let mut free = Vec::new();
    let mut at = from;
    while at < to {
        // SAFETY: plain data, filled by the call.
        let mut info: vm::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a plain query of our own address space into a sized structure.
        if unsafe { vm::VirtualQuery(at as *const c_void, &mut info, size_of::<vm::MEMORY_BASIC_INFORMATION>()) } == 0 {
            break;
        }
        let base = info.BaseAddress as usize;
        let end = base.saturating_add(info.RegionSize);
        if info.State == vm::MEM_FREE {
            free.extend(Stretch::inward(base.max(from), end.min(to)));
        }
        if end <= at {
            break;
        }
        at = end;
    }
    free
}

/// The first address past the user address space.
fn user_end() -> usize {
    // SAFETY: plain data, filled by the call.
    let mut info: windows_sys::Win32::System::SystemInformation::SYSTEM_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: an out parameter of the right size.
    unsafe { windows_sys::Win32::System::SystemInformation::GetSystemInfo(&mut info) };
    info.lpMaximumApplicationAddress as usize & !(K64 - 1)
}

/// Stretches held by `VirtualAlloc(MEM_RESERVE)`, released when it drops (on every path, a
/// panic too).
struct Held {
    pieces: Vec<Stretch>,
    refused: usize,
}

impl Held {
    fn take(hold: &[Stretch]) -> Held {
        let mut held = Held { pieces: Vec::with_capacity(hold.len()), refused: 0 };
        for &s in hold {
            // SAFETY: free address space of our own as the walk found it; released by the drop.
            let got = unsafe { vm::VirtualAlloc(s.start as *const c_void, s.len(), vm::MEM_RESERVE, vm::PAGE_NOACCESS) };
            if got.is_null() {
                // (Taken by another thread since the walk.)
                held.refused += 1;
            } else {
                held.pieces.push(s);
            }
        }
        held
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        for s in &self.pieces {
            // SAFETY: a reservation of ours.
            unsafe { vm::VirtualFree(s.start as *mut c_void, 0, vm::MEM_RELEASE) };
        }
    }
}

/// Why a steered mapping was not made.
#[derive(Debug)]
enum Missed {
    /// No free stretch of the window holds it.
    NoRoom,
    /// `map` made nothing.
    Refused,
    /// It landed at `at`, not at the target.
    Landed { target: usize, at: usize },
}

/// What a steering did: the mapping's address and what `map` gave with it, or why not; and the
/// stretches that were held meanwhile and are let go again.
struct Steered<T> {
    result: Result<(usize, T), Missed>,
    held: Vec<Stretch>,
    refused: usize,
}

/// Calls `map`, which makes a mapping of `size` bytes and returns its address and something that
/// ends it when dropped, with every other stretch that could take it held, so that it lands where
/// [`plan`] chose in `[lowest, highest]` (`highest` is the last address). Holds are released
/// before this returns, on every path; a mapping that did not land at the target is dropped.
fn steer<T>(lowest: usize, highest: usize, size: usize, align: usize, map: impl FnOnce() -> Option<(usize, T)>) -> Steered<T> {
    let free = walk(K64, user_end());
    let Some(plan) = plan(&free, lowest, highest.saturating_add(1), size, align) else {
        return Steered { result: Err(Missed::NoRoom), held: Vec::new(), refused: 0 };
    };
    drop(free);
    // (Nothing below allocates: the PC's allocator and the driver find their memory in the small
    // stretches left free.)
    let held = Held::take(&plan.hold);
    let made = map();
    let (pieces, refused) = (held.pieces.clone(), held.refused);
    drop(held);
    let result = match made {
        None => Err(Missed::Refused),
        Some((at, made)) if at == plan.target => Ok((at, made)),
        Some((at, made)) => {
            drop(made);
            Err(Missed::Landed { target: plan.target, at })
        }
    };
    Steered { result, held: pieces, refused }
}

/// The heap, the buffer over all of it and its CPU mapping; unmapped when dropped.
struct Built {
    heap: ID3D12Heap,
    buffer: ID3D12Resource,
    /// A second buffer over all of the same heap, never mapped: the destination of the card's
    /// copies into the pool ([`dest_buffer_of`]), so that `buffer` stays a copy source and the
    /// two never change state against each other in one list.
    dest: ID3D12Resource,
    /// The buffer's host GPU address.
    gpu: u64,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Built {}

impl Drop for Built {
    fn drop(&mut self) {
        // SAFETY: mapped once when it was made.
        unsafe { self.buffer.Unmap(0, None) };
    }
}

/// A heap of `len` bytes of card memory the CPU maps, a buffer placed over all of it and mapped:
/// its address and the objects.
fn build(device: &ID3D12Device, len: usize) -> Option<(usize, Built)> {
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: len as u64,
        Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_GPU_UPLOAD, ..Default::default() },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
        tracing::warn!(mb = len >> 20, error = %e, "ReBAR pool: no GPU upload heap of that size (DARNER_REBAR_POOLS)");
        return None;
    }
    let heap = heap?;
    // (`DARNER_RESIDENCY_PRIORITY`: card memory the CPU maps.)
    crate::host::prioritise(device, &heap);
    let buffer = match crate::heap_twin::place_plain(device, &heap, 0, len as u64) {
        Ok(buffer) => buffer,
        Err(e) => {
            tracing::warn!(mb = len >> 20, error = %e, "ReBAR pool: no buffer over the heap (DARNER_REBAR_POOLS)");
            return None;
        }
    };
    let mut data: *mut c_void = std::ptr::null_mut();
    // SAFETY: a live buffer in a CPU-visible heap.
    if let Err(e) = unsafe { buffer.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }), Some(&mut data)) } {
        tracing::warn!(mb = len >> 20, error = %e, "ReBAR pool: not mapped (DARNER_REBAR_POOLS)");
        return None;
    }
    // (Made after the mapping: a failure above leaves nothing to unmap.)
    let dest = match crate::heap_twin::place_plain(device, &heap, 0, len as u64) {
        Ok(dest) => dest,
        Err(e) => {
            tracing::warn!(mb = len >> 20, error = %e, "ReBAR pool: no destination buffer over the heap (DARNER_REBAR_POOLS)");
            // SAFETY: mapped just above.
            unsafe { buffer.Unmap(0, None) };
            return None;
        }
    };
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    Some((data as usize, Built { heap, buffer, dest, gpu }))
}

struct Pool {
    base: usize,
    len: usize,
    built: Built,
}

static REGISTRY: Mutex<Vec<Pool>> = Mutex::new(Vec::new());

/// Since the start: pools made, missed (not made), freed; buffers and windows placed in them,
/// their bytes, refused.
static STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
const MADE: usize = 0;
const MISSED: usize = 1;
const FREED: usize = 2;
const PLACED: usize = 3;
const PLACED_BYTES: usize = 4;
const REFUSED: usize = 5;

/// Publishes the ranges of `pools` to the readers that take no lock.
fn publish(pools: &[Pool]) {
    let mut r = Ranges { n: pools.len().min(POOLS), range: [(0, 0); POOLS] };
    for (slot, pool) in r.range.iter_mut().zip(pools) {
        *slot = (pool.base as u64, (pool.base + pool.len) as u64);
    }
    RANGES.store(Box::into_raw(Box::new(r)), Ordering::Release);
}

/// A pool of `size` bytes (to 64 KiB) in card memory the CPU maps, at an address in
/// `[lowest, highest]` (`highest` the last address) aligned to `align` (2 MiB at least), for the
/// title's reservation: the address, or `None` (the caller reserves as before). Needs the host
/// device (made if it is not yet).
pub fn make(lowest: usize, highest: usize, size: usize, align: usize) -> Option<usize> {
    if !asked() || !(LEAST..=MOST).contains(&size) {
        return None;
    }
    let host = crate::host::host()?;
    if !host.mapped_card_memory() {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            if crate::barcap::forced_off() {
                tracing::warn!("ReBAR pool: GPU upload heaps taken away for testing (DARNER_GPU_UPLOAD=0; DARNER_REBAR_POOLS)");
            } else {
                tracing::warn!("ReBAR pool: the driver has no GPU upload heaps (DARNER_REBAR_POOLS)");
            }
        });
        return None;
    }
    let base = make_on(&host.device, lowest, highest, size, align)?;
    let pools = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pool) = pools.iter().find(|p| p.base == base) {
        // The pool's bytes are card memory: the textures' budget must not count them as free.
        crate::cardledger::made(&host.device, &pool.built.buffer, crate::cardledger::Kind::OtherMapped);
    }
    Some(base)
}

/// [`make`] on `device`.
pub(crate) fn make_on(device: &ID3D12Device, lowest: usize, highest: usize, size: usize, align: usize) -> Option<usize> {
    let len = size.next_multiple_of(K64);
    if REGISTRY.lock().unwrap_or_else(|e| e.into_inner()).len() >= POOLS {
        STATS[MISSED].fetch_add(1, Ordering::Relaxed);
        return None;
    }
    // (`DARNER_GPU_UPLOAD_MB`, for testing: past the budget, the title's pool is reserved as
    // before. Taken here, not in `build`: nothing allocates while `steer` holds the stretches.)
    if !crate::barcap::take(len as u64) {
        STATS[MISSED].fetch_add(1, Ordering::Relaxed);
        return None;
    }
    let started = std::time::Instant::now();
    let steered = steer(lowest, highest, len, align, || build(device, len));
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    match &steered.result {
        Ok((_, built)) => crate::barcap::hang(&built.heap, len as u64),
        Err(_) => crate::barcap::give_back(len as u64),
    }
    match steered.result {
        Ok((base, built)) => {
            let mut pools = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
            tracing::info!(
                start = format_args!("{base:#x}"),
                mb = len >> 20,
                gpu = format_args!("{:#x}", built.gpu),
                held = steered.held.len(),
                refused = steered.refused,
                ms,
                "the title's write-combined pool is card memory the CPU maps: the title writes it where the card reads it, nothing copied or watched (DARNER_REBAR_POOLS)"
            );
            // The table buffers' rows view the pool (`DARNER_TABLE_BUFFERS=rows`).
            crate::table_buffers::rows::pool_made(base as u64, len as u64, &built.buffer);
            pools.push(Pool { base, len, built });
            // (Published before the caller hands the address on.)
            publish(&pools);
            STATS[MADE].fetch_add(1, Ordering::Relaxed);
            Some(base)
        }
        Err(why) => {
            let n = STATS[MISSED].fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 4 {
                let (target, landed) = match &why {
                    Missed::Landed { target, at } => (*target, *at),
                    _ => (0, 0),
                };
                tracing::warn!(
                    mb = len >> 20,
                    ?why,
                    target = format_args!("{target:#x}"),
                    landed = format_args!("{landed:#x}"),
                    held = steered.held.len(),
                    refused = steered.refused,
                    ms,
                    "ReBAR pool not made: the title's pool is reserved as before (DARNER_REBAR_POOLS)"
                );
            }
            None
        }
    }
}

/// The title let go of the pool at `at` (`xmem`, after the GPU side forgot the memory): its
/// mapping and heap are let go, as far as no list or copy holds them. False if none begins there.
pub fn free(at: usize) -> bool {
    let mut pools = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let Some(i) = pools.iter().position(|p| p.base == at) else { return false };
    let pool = pools.remove(i);
    // (No placement is made in it from now on.)
    publish(&pools);
    // Its rows turn HOST before the next submission (`DARNER_TABLE_BUFFERS=rows`).
    crate::table_buffers::rows::pool_freed(at as u64);
    drop(pools);
    STATS[FREED].fetch_add(1, Ordering::Relaxed);
    tracing::info!(start = format_args!("{at:#x}"), mb = pool.len >> 20, "the title freed its pool in card memory (DARNER_REBAR_POOLS)");
    drop(pool);
    true
}

/// A buffer placed in the pool that holds title memory `[at, end)` (64 KiB aligned), for the
/// memory from `start` (`crate::port::place_in`): the card reads and writes the pool's bytes
/// where the title has them.
pub(crate) fn place(device: &ID3D12Device, at: u64, end: u64, start: u64) -> windows::core::Result<Placed> {
    let pools = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let pool = pools
        .iter()
        .find(|p| p.base as u64 <= at && end <= (p.base + p.len) as u64)
        .ok_or_else(windows::core::Error::empty)?;
    let buffer = crate::heap_twin::place_plain(device, &pool.built.heap, at - pool.base as u64, end - at)?;
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() } + (start - at);
    STATS[PLACED].fetch_add(1, Ordering::Relaxed);
    STATS[PLACED_BYTES].fetch_add(end - at, Ordering::Relaxed);
    Ok(Placed { buffer, heap: pool.built.heap.clone(), backing: PlacementBacking::RebarPool, gpu, bias: start - at, keep: None })
}

/// A buffer or window was left to a copy because the pool refused it: how many so far.
pub(crate) fn refused() -> u64 {
    STATS[REFUSED].fetch_add(1, Ordering::Relaxed) + 1
}

/// Where Darner's own code reads title memory on the CPU (a read of the pool is about 1 us).
#[derive(Clone, Copy)]
pub(crate) enum Read {
    /// Copies of buffers (`copy_mapped` called from `shadow.rs`).
    Buffers,
    /// Texture refreshes (`texture.rs`: reading the tiled bytes to hash and detile them).
    Textures,
    /// Page buffers (`pagebuf.rs`).
    Pages,
    /// Any other `copy_mapped` read.
    Copies,
    /// Fills of constant buffers and the like, out of title memory into upload memory.
    Fills,
    /// What shaders wrote, merged into title memory (reads 32 bytes before each store).
    Landings,
    /// Records of descriptors compared with what was seen.
    Descriptors,
    /// Two ranges compared.
    Compares,
    /// `host::read_into` and `read_there`: the title's records, tables and small things, by many
    /// callers (texture memory too, in the refresh's side paths).
    ReadInto,
    /// A direct `safecopy::copy` out of title memory (a probe of one byte, a descriptor record).
    Safecopy,
    /// Texture memory hashed or detiled in place, as a slice (the refresh of a texture that the
    /// card does not detile from the pool).
    Slices,
}

const READS: usize = 11;
const READ_NAMES: [&str; READS] = [
    "buffer copies",
    "texture reads",
    "page buffers",
    "other copies",
    "fills",
    "landings",
    "descriptor records",
    "compares",
    "read_into",
    "safecopy",
    "texture slices",
];

/// Where a texture's tiled bytes lie in a pool, for the card to read.
pub(crate) struct Source {
    /// The pool's whole buffer: what the list holds until it has run.
    _buffer: ID3D12Resource,
    /// The host GPU address of the texture's first byte.
    pub(crate) gpu: u64,
}

/// The pool that holds title memory `[at, at + len)`, as a source for the card.
pub(crate) fn source(at: usize, len: usize) -> Option<Source> {
    let pools = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let pool = pools.iter().find(|p| p.base <= at && at.checked_add(len).is_some_and(|e| e <= p.base + p.len))?;
    Some(Source { _buffer: pool.built.buffer.clone(), gpu: pool.built.gpu + (at - pool.base) as u64 })
}

/// The pool's whole buffer and the title address its first byte is, for the pool that holds
/// `[at, at + len)`: card steps (`host/card_steps.rs`) copy fills out of it on the card.
pub(crate) fn buffer_of(at: usize, len: usize) -> Option<(ID3D12Resource, usize)> {
    let pools = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let pool = pools.iter().find(|p| p.base <= at && at.checked_add(len).is_some_and(|e| e <= p.base + p.len))?;
    Some((pool.built.buffer.clone(), pool.base))
}

/// Whether `buffer` is a pool's whole buffer (by identity).
pub(crate) fn is_buffer(buffer: &ID3D12Resource) -> bool {
    use windows::core::Interface;
    any() && REGISTRY.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|p| p.built.buffer.as_raw() == buffer.as_raw())
}

/// The pool's second whole buffer and the title address its first byte is, for the pool that
/// holds `[at, at + len)`: the destination of the card's copies into the pool
/// (`host/card_steps.rs`). It aliases [`buffer_of`]'s buffer byte for byte (offset `address -
/// base` in both), is used for nothing but copy destinations, and is promoted from the common
/// state to a copy destination by its first use in a list, as the whole buffer is to a copy
/// source: between a level that wrote through it and any later one that touches the pool the list
/// records an aliasing barrier.
pub(crate) fn dest_buffer_of(at: usize, len: usize) -> Option<(ID3D12Resource, usize)> {
    let pools = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let pool = pools.iter().find(|p| p.base <= at && at.checked_add(len).is_some_and(|e| e <= p.base + p.len))?;
    Some((pool.built.dest.clone(), pool.base))
}

/// Whether `buffer` is a pool's destination buffer ([`dest_buffer_of`]; by identity).
pub(crate) fn is_dest_buffer(buffer: &ID3D12Resource) -> bool {
    use windows::core::Interface;
    any() && REGISTRY.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|p| p.built.dest.as_raw() == buffer.as_raw())
}

/// Since the last line: title buffer copies into a pool that card steps looked at, those it took
/// (done on the card: no CPU write, no host copy), their bytes; submissions that waited for such a
/// copy not landed yet, for a step left to the CPU that reads or writes its bytes
/// ([`copy_waited`]).
static COPIES: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Since the last line: pool copies card steps left to the CPU, by why.
static COPIES_LOST: Mutex<Vec<(&'static str, u64)>> = Mutex::new(Vec::new());

/// `n` title buffer copies into a pool were looked at by card steps.
pub(crate) fn copies_seen(n: u64) {
    COPIES[0].fetch_add(n, Ordering::Relaxed);
}

/// `n` title buffer copies into a pool, `bytes` in all, were done on the card.
pub(crate) fn copies_taken(n: u64, bytes: u64) {
    COPIES[1].fetch_add(n, Ordering::Relaxed);
    COPIES[2].fetch_add(bytes, Ordering::Relaxed);
}

/// A submission waits for flights because a step of it left to the CPU reads or writes what a
/// copy into a pool done on the card, not landed yet, writes (`host/card_steps.rs`
/// `pool_copy_read`, the roadmap's open problem 4).
pub(crate) fn copy_waited() {
    COPIES[3].fetch_add(1, Ordering::Relaxed);
}

/// `n` title buffer copies into a pool that card steps looked at were left to the CPU, for `why`
/// (`n` of 0 is nothing).
pub(crate) fn copies_lost(why: &'static str, n: u64) {
    if n == 0 {
        return;
    }
    let mut all = COPIES_LOST.lock().unwrap_or_else(|e| e.into_inner());
    match all.iter_mut().find(|(w, _)| std::ptr::eq(*w, why) || *w == why) {
        Some((_, count)) => *count += n,
        None => all.push((why, n)),
    }
}

/// Since the last line: fills of a submission whose source lies wholly in a pool, by where their
/// bytes go (a descriptor slot of their own, a buffer, plain upload memory), and those card steps
/// took (calls, bytes): done on the card, no CPU read, no wait.
static FILLS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// A fill of `len` bytes out of a pool, as card steps saw it: `0` slot, `1` buffer, `2` upload
/// memory with no target (the card cannot do it).
pub(crate) fn fill_seen(kind: usize) {
    FILLS[kind].fetch_add(1, Ordering::Relaxed);
}

/// Since the last line: pool fills (with a target) card steps did not take, by why.
static LOST: Mutex<Vec<(&'static str, u64)>> = Mutex::new(Vec::new());

/// `n` fills out of a pool that card steps looked at were left to the CPU, for `why` (`n` of 0 is
/// nothing).
pub(crate) fn fills_lost(why: &'static str, n: u64) {
    if n == 0 {
        return;
    }
    let mut all = LOST.lock().unwrap_or_else(|e| e.into_inner());
    match all.iter_mut().find(|(w, _)| std::ptr::eq(*w, why) || *w == why) {
        Some((_, count)) => *count += n,
        None => all.push((why, n)),
    }
}

/// Pool fills that reached `Batch::fill` (done through the card, [`read_via_card`], or on the CPU):
/// those card steps did not take, or never saw.
pub(crate) fn fills_reached(n: u64) {
    FILLS[5].fetch_add(n, Ordering::Relaxed);
}

/// Pool fills taken by card steps, `bytes` in all.
pub(crate) fn fills_taken(n: u64, bytes: u64) {
    FILLS[3].fetch_add(n, Ordering::Relaxed);
    FILLS[4].fetch_add(bytes, Ordering::Relaxed);
}

/// A queue of ours that copies pool bytes into READBACK memory ([`read_via_card`]).
struct Reader {
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    /// The event of `fence`, as a handle number.
    event: usize,
    done: u64,
    ring: Option<Ring>,
    /// A wait ran out: the card may still be copying into the ring, which is not used again.
    broken: bool,
}

// SAFETY: D3D12 objects are free-threaded; the event is a handle number.
unsafe impl Send for Reader {}

impl Drop for Reader {
    fn drop(&mut self) {
        // SAFETY: our event.
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(windows::Win32::Foundation::HANDLE(self.event as *mut c_void));
        }
    }
}

/// READBACK memory, mapped for good, that the card copies pool bytes into.
struct Ring {
    buffer: ID3D12Resource,
    cap: usize,
    data: usize,
}

impl Ring {
    fn new(device: &ID3D12Device, cap: usize) -> Option<Ring> {
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: cap as u64,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation.
        unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut buffer) }.ok()?;
        let buffer = buffer?;
        let mut data: *mut c_void = std::ptr::null_mut();
        // SAFETY: a live read-back buffer, mapped until it is dropped.
        unsafe { buffer.Map(0, None, Some(&mut data)) }.ok()?;
        Some(Ring { buffer, cap, data: data as usize })
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        // SAFETY: mapped once when it was made.
        unsafe { self.buffer.Unmap(0, None) };
    }
}

impl Reader {
    fn new(device: &ID3D12Device) -> windows::core::Result<Reader> {
        // SAFETY: plain creation of objects of our own: a copy queue (the card's copy engine: it
        // does not wait behind the title's lists on the graphics engine).
        unsafe {
            let queue: ID3D12CommandQueue =
                // `DARNER_REBAR_READ_HIGH=1`: high priority, so the copy engine serves these round
                // trips ahead of streaming uploads (test of the long phase: `crit-rebar-2`, the
                // round trips 5.7 ms a frame in it against 3.3 outside).
                device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_COPY,
                    Priority: if crate::asked_for!("DARNER_REBAR_READ_HIGH") { D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0 } else { 0 },
                    ..Default::default()
                })?;
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
            list.Close()?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            let event = windows::Win32::System::Threading::CreateEventW(None, false, false, None)?;
            Ok(Reader { queue, allocator, list, fence, event: event.0 as usize, done: 0, ring: None, broken: false })
        }
    }
}

static READER: Mutex<Option<Reader>> = Mutex::new(None);

/// The most bytes one round trip of [`read_via_card`] takes (a read of more goes in several), and
/// the most of one copy.
const RING_MOST: usize = 64 * MIB;
const PIECE_MOST: usize = 16 * MIB;

/// Since the last line: calls of [`read_via_card`] (round trips), reads, bytes, microseconds.
static VIA: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// The device a buffer was made on.
fn device_of(buffer: &ID3D12Resource) -> Option<ID3D12Device> {
    let mut device: Option<ID3D12Device> = None;
    // SAFETY: a live buffer; the out pointer is ours.
    unsafe { buffer.GetDevice(&mut device) }.ok()?;
    device
}

/// The bytes of a pool the card copies for a read of `len` bytes at `off`: from `off` rounded down
/// to 4 (the copy's own unit) for as many bytes, rounded up to 4; each is placed at a multiple of 16
/// in the ring.
fn rounded(off: usize, len: usize) -> (usize, usize) {
    let from = off & !3;
    (from, (off + len).next_multiple_of(4) - from)
}

/// Reads `(src, len, dst)`, each of title memory wholly in a pool, into `dst` through the card:
/// one command list copies each from the pool's whole buffer into READBACK memory, one wait for
/// the lot (more only for more than 64 MiB), then each piece is copied to its `dst`. The CPU never
/// reads the pool (a read of it is about 1 us a load, the card's copy 26 GB/s). It reads what the
/// title's CPU wrote, as a CPU read would (the write-combined stores are flushed by the
/// submission's locked instructions before the queue is told); it does not wait for flights of
/// ours that write the pool, which is what the CPU read assumes too. False, with nothing
/// promised about any `dst`, if some read is not wholly in a pool or the card could not do it:
/// the caller reads on the CPU then.
///
/// # Safety
/// Each `dst` is writable for its `len` bytes and not touched by anything else meanwhile.
pub(crate) unsafe fn read_via_card(reads: &[(usize, usize, *mut u8)]) -> bool {
    // Pieces: (buffer, offset in it, bytes, dst), cut at PIECE_MOST.
    let mut pieces: Vec<(ID3D12Resource, usize, usize, *mut u8)> = Vec::with_capacity(reads.len());
    {
        let pools = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        for &(src, len, dst) in reads {
            if len == 0 {
                continue;
            }
            let Some(pool) = pools.iter().find(|p| p.base <= src && src.checked_add(len).is_some_and(|e| e <= p.base + p.len)) else {
                return false;
            };
            let mut done = 0;
            while done < len {
                let n = (len - done).min(PIECE_MOST);
                // SAFETY: inside `dst`'s `len` bytes, by the caller's word.
                pieces.push((pool.built.buffer.clone(), src - pool.base + done, n, unsafe { dst.add(done) }));
                done += n;
            }
        }
    }
    if pieces.is_empty() {
        return true;
    }
    let started = std::time::Instant::now();
    let mut guard = READER.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        let Some(device) = device_of(&pieces[0].0) else { return false };
        match Reader::new(&device) {
            Ok(reader) => *guard = Some(reader),
            Err(e) => {
                tracing::warn!(error = %e, "ReBAR pool: no copy queue to read the pool through the card (DARNER_REBAR_POOLS)");
                return false;
            }
        }
    }
    let Some(reader) = guard.as_mut().filter(|r| !r.broken) else { return false };
    let slot = rounded;
    let mut at = 0;
    while at < pieces.len() {
        let mut end = at;
        let mut total = 0usize;
        while end < pieces.len() {
            let (_, off, len, _) = &pieces[end];
            let (_, n) = slot(*off, *len);
            if end > at && total + n.next_multiple_of(16) > RING_MOST {
                break;
            }
            total += n.next_multiple_of(16);
            end += 1;
        }
        let group = &pieces[at..end];
        if reader.ring.as_ref().is_none_or(|r| r.cap < total) {
            // (Nothing is in flight: every call waits for its own copies.)
            reader.ring = None;
            let Some(device) = device_of(&group[0].0) else { return false };
            let Some(ring) = Ring::new(&device, total.next_power_of_two().max(MIB)) else {
                tracing::warn!(mb = total >> 20, "ReBAR pool: no read-back memory to read the pool through the card (DARNER_REBAR_POOLS)");
                return false;
            };
            reader.ring = Some(ring);
        }
        let ring = reader.ring.as_ref().expect("a ring");
        // SAFETY: our allocator and list, one call at a time (the lock), the card done with them
        // (every call waits); the buffers are live and the ranges inside them and the ring.
        let ok = unsafe {
            reader.allocator.Reset().is_ok()
                && reader.list.Reset(&reader.allocator, None).is_ok()
                && {
                    let mut place = 0u64;
                    for (buffer, off, len, _) in group {
                        let (from, n) = slot(*off, *len);
                        reader.list.CopyBufferRegion(&ring.buffer, place, buffer, from as u64, n as u64);
                        place += (n as u64).next_multiple_of(16);
                    }
                    true
                }
                && reader.list.Close().is_ok()
                && {
                    use windows::core::Interface;
                    match reader.list.cast::<ID3D12CommandList>() {
                        Ok(list) => {
                            reader.queue.ExecuteCommandLists(&[Some(list)]);
                            reader.done += 1;
                            reader.queue.Signal(&reader.fence, reader.done).is_ok()
                                && reader.fence.SetEventOnCompletion(reader.done, windows::Win32::Foundation::HANDLE(reader.event as *mut c_void)).is_ok()
                        }
                        Err(_) => false,
                    }
                }
        };
        if !ok {
            reader.broken = true;
            tracing::warn!("ReBAR pool: the card's copy of pool bytes failed to start: reads of the pool go on the CPU (DARNER_REBAR_POOLS)");
            return false;
        }
        // SAFETY: our event, set by the fence.
        let waited = unsafe { windows::Win32::System::Threading::WaitForSingleObject(windows::Win32::Foundation::HANDLE(reader.event as *mut c_void), 10_000) };
        if waited.0 != 0 {
            reader.broken = true;
            tracing::warn!("ReBAR pool: the card did not finish copying pool bytes in 10 s: reads of the pool go on the CPU (DARNER_REBAR_POOLS)");
            return false;
        }
        let mut place = 0usize;
        for (_, off, len, dst) in group {
            let (from, n) = slot(*off, *len);
            // SAFETY: the ring holds the copied bytes at `place`; `dst` is the caller's for `len`.
            unsafe { std::ptr::copy_nonoverlapping((ring.data + place + (off - from)) as *const u8, *dst, *len) };
            place += n.next_multiple_of(16);
        }
        at = end;
    }
    VIA[0].fetch_add(1, Ordering::Relaxed);
    VIA[1].fetch_add(reads.len() as u64, Ordering::Relaxed);
    VIA[2].fetch_add(reads.iter().map(|r| r.1 as u64).sum(), Ordering::Relaxed);
    VIA[3].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
    true
}

/// Per frame: textures detiled on the card from a pool and their bytes; fingerprints answered
/// without a read; since the start: textures that could not be (their layout or levels) and their
/// bytes, buffers and windows that lie across a pool's edge and their bytes.
///
/// Also per frame: texture read-backs into a pool the card retiled into it itself ([`back_card`]),
/// their bytes, and those left to the CPU ([`back_left`]).
static CARD: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// A texture read-back of `bytes` (its title allocation) is landed by the card, in the list that
/// writes it: no read of the pool, no CPU merge or write.
pub(crate) fn back_card(bytes: u64) {
    CARD[3].fetch_add(1, Ordering::Relaxed);
    CARD[4].fetch_add(bytes, Ordering::Relaxed);
}

/// A texture read-back into a pool could not be (its layout, no shader, no buffer): the CPU lands
/// it, as before.
pub(crate) fn back_left(_bytes: u64) {
    CARD[5].fetch_add(1, Ordering::Relaxed);
}

/// `n` landings on the card of texture read-backs not run yet were called off: their ticket was
/// invalidated, and their retile is skipped by the card if it has not begun (`crate::texback`).
pub(crate) fn back_called_off(n: u64) {
    CARD[6].fetch_add(n, Ordering::Relaxed);
}
static ELSE: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// A texture of `bytes` in a pool is detiled on the card from it (instead of read).
#[inline]
pub(crate) fn detiled(bytes: u64) {
    CARD[0].fetch_add(1, Ordering::Relaxed);
    CARD[1].fetch_add(bytes, Ordering::Relaxed);
}

/// A fingerprint of a texture in a pool was made up, not read.
#[inline]
pub(crate) fn fingerprint() -> u64 {
    // (Never the same twice: the texture is looked at as changed, which detiles it again.)
    CARD[2].fetch_add(1, Ordering::Relaxed);
    static NEXT: AtomicU64 = AtomicU64::new(1);
    (NEXT.fetch_add(1, Ordering::Relaxed) << 1) | 1
}

/// A texture of `bytes` in a pool cannot be detiled on the card (its layout, or it holds only
/// some levels): it is read on the CPU, as before.
pub(crate) fn texture_left(bytes: u64) {
    ELSE[0].fetch_add(1, Ordering::Relaxed);
    ELSE[1].fetch_add(bytes, Ordering::Relaxed);
}

/// A buffer or window of `len` bytes at `at` that was not placed because it crosses a pool's
/// edge (counted when its copy is made; the copy then reads the pool on the CPU).
pub(crate) fn straddling(at: u64, len: u64) {
    if overlaps(at as usize, len as usize) && !contains(at, len) {
        ELSE[2].fetch_add(1, Ordering::Relaxed);
        ELSE[3].fetch_add(len, Ordering::Relaxed);
    }
}

/// Of fills (`host::Batch::fill`): those split by a pool's edge go to the CPU, as before.
pub(crate) fn fill_straddling(at: usize, len: usize) {
    if overlaps(at, len) && !contains(at as u64, len as u64) {
        ELSE[4].fetch_add(1, Ordering::Relaxed);
        ELSE[5].fetch_add(len as u64, Ordering::Relaxed);
    }
}

/// Calls and bytes read, by [`Read`]; since the last line.
static READ_STATS: [[AtomicU64; 2]; READS] = [const { [const { AtomicU64::new(0) }; 2] }; READS];
/// Copies of ours into a pool: calls, bytes (writes are fine); since the last line.
static WRITE_STATS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// How many bytes of `[at, at + len)` lie in a pool.
fn inside(at: usize, len: usize) -> u64 {
    let Some(r) = ranges() else { return 0 };
    let (at, end) = (at as u64, (at as u64).saturating_add(len as u64));
    r.range[..r.n].iter().map(|&(s, e)| e.min(end).saturating_sub(s.max(at))).sum()
}

/// Darner's CPU reads `len` bytes at `at` (counted if they are in a pool; one load otherwise).
#[inline]
#[track_caller]
pub(crate) fn read(path: Read, at: usize, len: usize) {
    if ranges().is_none() {
        return;
    }
    let bytes = inside(at, len);
    if bytes != 0 {
        READ_STATS[path as usize][0].fetch_add(1, Ordering::Relaxed);
        READ_STATS[path as usize][1].fetch_add(bytes, Ordering::Relaxed);
        by_site(std::panic::Location::caller(), bytes);
    }
}

/// Reads of pool memory by the source line that asked (through `#[track_caller]` callers):
/// slots claimed by a compare-exchange on the location's address, never freed.
const SITES: usize = 64;
static SITE_KEY: [AtomicUsize; SITES] = [const { AtomicUsize::new(0) }; SITES];
static SITE_STATS: [[AtomicU64; 2]; SITES] = [const { [const { AtomicU64::new(0) }; 2] }; SITES];

fn by_site(site: &'static std::panic::Location<'static>, bytes: u64) {
    let key = site as *const _ as usize;
    let start = (key >> 3) % SITES;
    for k in 0..SITES {
        let i = (start + k) % SITES;
        let now = SITE_KEY[i].load(Ordering::Relaxed);
        if now == key
            || now == 0 && SITE_KEY[i].compare_exchange(0, key, Ordering::Relaxed, Ordering::Relaxed).map_or_else(|v| v == key, |_| true)
        {
            SITE_STATS[i][0].fetch_add(1, Ordering::Relaxed);
            SITE_STATS[i][1].fetch_add(bytes, Ordering::Relaxed);
            return;
        }
    }
}

/// The sites that read most since the last line, by bytes.
fn top_sites(frames: f64) -> String {
    let mut rows: Vec<(u64, u64, String)> = (0..SITES)
        .filter_map(|i| {
            let key = SITE_KEY[i].load(Ordering::Relaxed);
            let calls = SITE_STATS[i][0].swap(0, Ordering::Relaxed);
            let bytes = SITE_STATS[i][1].swap(0, Ordering::Relaxed);
            // SAFETY: keys are addresses of `&'static Location`s stored by `by_site`.
            let site = (key != 0 && bytes != 0).then(|| unsafe { &*(key as *const std::panic::Location<'static>) })?;
            Some((bytes, calls, format!("{}:{}", site.file().rsplit(['\\', '/']).next().unwrap_or(""), site.line())))
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    rows.iter()
        .take(6)
        .map(|(b, c, s)| format!("{s} {:.1} calls {:.1} KB", *c as f64 / frames, *b as f64 / frames / 1024.0))
        .collect::<Vec<_>>()
        .join(", ")
}

/// [`read`] of a `copy_mapped` whose caller is in source file `file` (which says what it is for).
#[inline]
#[track_caller]
pub(crate) fn read_by(file: &str, at: usize, len: usize) {
    if ranges().is_none() {
        return;
    }
    let path = if file.ends_with("shadow.rs") {
        Read::Buffers
    } else if file.ends_with("texture.rs") {
        Read::Textures
    } else if file.ends_with("pagebuf.rs") {
        Read::Pages
    } else {
        Read::Copies
    };
    read(path, at, len);
}

/// A copy of ours wrote `len` bytes at `at`.
#[inline]
pub(crate) fn wrote(at: usize, len: usize) {
    if ranges().is_none() {
        return;
    }
    let bytes = inside(at, len);
    if bytes != 0 {
        WRITE_STATS[0].fetch_add(1, Ordering::Relaxed);
        WRITE_STATS[1].fetch_add(bytes, Ordering::Relaxed);
    }
}

/// For the frame-rate line: the pools, what is placed in them, and what Darner's CPU read of them
/// per frame.
pub(crate) fn log(frames: f64) {
    if !asked() || STATS[MADE].load(Ordering::Relaxed) + STATS[MISSED].load(Ordering::Relaxed) == 0 {
        return;
    }
    let live = ranges().map_or((0, 0), |r| (r.n, r.range[..r.n].iter().map(|&(s, e)| e - s).sum::<u64>()));
    let reads: Vec<String> = (0..READS)
        .map(|i| {
            let calls = READ_STATS[i][0].swap(0, Ordering::Relaxed) as f64 / frames;
            let kb = READ_STATS[i][1].swap(0, Ordering::Relaxed) as f64 / frames / 1024.0;
            format!("{} {calls:.1} ({kb:.1} KB)", READ_NAMES[i])
        })
        .collect();
    let put = (WRITE_STATS[0].swap(0, Ordering::Relaxed) as f64 / frames, WRITE_STATS[1].swap(0, Ordering::Relaxed) as f64 / frames / 1024.0);
    let s: Vec<u64> = STATS.iter().map(|s| s.load(Ordering::Relaxed)).collect();
    let card = (
        CARD[0].swap(0, Ordering::Relaxed) as f64 / frames,
        CARD[1].swap(0, Ordering::Relaxed) as f64 / frames / (1 << 20) as f64,
        CARD[2].swap(0, Ordering::Relaxed) as f64 / frames,
    );
    let backs: Vec<f64> = (3..7).map(|i| CARD[i].swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "ReBAR pools (DARNER_REBAR_POOLS=1): texture read-backs into a pool, per frame: {:.1} landed by the card itself ({:.2} MB; no CPU read, merge or write), {:.1} left to the CPU, \
         {:.2} called off before they ran (the allocation changed)",
        backs[0],
        backs[1] / (1 << 20) as f64,
        backs[2],
        backs[3],
    );
    let left: Vec<u64> = ELSE.iter().map(|s| s.load(Ordering::Relaxed)).collect();
    tracing::info!(
        "ReBAR pools (DARNER_REBAR_POOLS=1): per frame, textures in them detiled on the card from them (never read): {:.1} ({:.2} MB), {:.1} fingerprints made up unread; \
         since the start: textures they cannot (layout or levels), read on the CPU: {} ({} MB); buffers and windows across a pool's edge, copied on the CPU (straddling): {} ({} MB)",
        card.0,
        card.1,
        card.2,
        left[0],
        left[1] >> 20,
        left[2],
        left[3] >> 20,
    );
    let fills: Vec<f64> = FILLS.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "ReBAR pools (DARNER_REBAR_POOLS=1): fills out of a pool, per frame, by where they go: {:.1} into a descriptor slot, {:.1} into a buffer, {:.1} into plain upload memory (the card cannot take those); \
         taken by card steps (done on the card, no CPU read and no wait): {:.1} fills, {:.1} KB",
        fills[0],
        fills[1],
        fills[2],
        fills[3],
        fills[4] / 1024.0,
    );
    let lost: Vec<String> = std::mem::take(&mut *LOST.lock().unwrap_or_else(|e| e.into_inner()))
        .iter()
        .map(|(why, n)| format!("{:.1} {why}", *n as f64 / frames))
        .collect();
    tracing::info!(
        "ReBAR pools (DARNER_REBAR_POOLS=1): pool fills with a target left to the CPU by card steps, per frame, by why: {}; reached Batch::fill (read through the card): {:.1} (the rest of those, if any, never reached card steps)",
        if lost.is_empty() { "none".to_owned() } else { lost.join("; ") },
        fills[5],
    );
    let copies: Vec<f64> = COPIES.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    let copies_left: Vec<String> = std::mem::take(&mut *COPIES_LOST.lock().unwrap_or_else(|e| e.into_inner()))
        .iter()
        .map(|(why, n)| format!("{:.2} {why}", *n as f64 / frames))
        .collect();
    tracing::info!(
        "ReBAR pools (DARNER_REBAR_POOLS=1): title buffer copies into a pool, per frame: {:.2} looked at by card steps, {:.2} done on the card ({:.1} KB; \
         no CPU write, no host copy), left to the CPU by why: {}; submissions that waited for one not landed: {:.2}",
        copies[0],
        copies[1],
        copies[2] / 1024.0,
        if copies_left.is_empty() { "none".to_owned() } else { copies_left.join("; ") },
        copies[3],
    );
    let via: Vec<f64> = VIA.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "ReBAR pools (DARNER_REBAR_POOLS=1): read through the card instead of by the CPU, per frame: {:.2} round trips, {:.1} reads, {:.1} KB, {:.2} ms; \
         fills split by a pool's edge, read on the CPU, since the start: {} ({} KB)",
        via[0],
        via[1],
        via[2] / 1024.0,
        via[3] / 1000.0,
        left[4],
        left[5] >> 10,
    );
    tracing::info!(
        "ReBAR pools (DARNER_REBAR_POOLS=1): {} live ({} MB); since the start {} made, {} missed, {} freed, {} buffers and windows placed in them ({} MB), {} refused; \
         per frame, reads of their memory on the CPU (calls, bytes): {}; copies of ours into them: {:.1} ({:.1} KB)",
        live.0,
        live.1 >> 20,
        s[MADE],
        s[MISSED],
        s[FREED],
        s[PLACED],
        s[PLACED_BYTES] >> 20,
        s[REFUSED],
        reads.join(", "),
        put.0,
        put.1,
    );
    tracing::info!("ReBAR pools (DARNER_REBAR_POOLS=1): reads of their memory on the CPU per frame by the line asking: {}", top_sites(frames));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(start: usize, end: usize) -> Stretch {
        Stretch { start, end }
    }

    const G: usize = 1 << 30;

    /// Whether the reservation [`Held`] made of `h` is still there: a reserved, no-access
    /// allocation of exactly that range. (Not "is free": other tests allocate beside this one, and
    /// may have taken the address since.)
    fn still_held(h: Stretch) -> bool {
        // SAFETY: plain data, filled by the call.
        let mut info: vm::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a plain query.
        unsafe { vm::VirtualQuery(h.start as *const c_void, &mut info, size_of_val(&info)) };
        info.State == vm::MEM_RESERVE && info.AllocationBase as usize == h.start && info.AllocationProtect == vm::PAGE_NOACCESS && info.RegionSize == h.len()
    }

    /// The first stretch that holds the pool takes it, at an aligned start; every other stretch big
    /// enough is held, the small ones are left, and the target's head and tail are held so that the
    /// hole is the pool.
    #[test]
    fn the_plan_holds_every_other_stretch_that_could_take_it() {
        let free = [s(0x1_0000, 0x1000_0000), s(4 * G + 0x3_0000, 8 * G), s(10 * G, 14 * G), s(20 * G, 20 * G + 256 * MIB)];
        let p = plan(&free, 4 * G, 1 << 40, G, 0).unwrap();
        // The first stretch from 4 GiB with room: its start rounded up to 2 MiB.
        assert_eq!(p.target, 4 * G + 2 * MIB);
        assert_eq!(
            p.hold,
            vec![
                // (The first stretch is below the window and too small to take 1 GiB: left free.)
                s(4 * G + 0x3_0000, 4 * G + 2 * MIB),
                s(5 * G + 2 * MIB, 8 * G),
                s(10 * G, 14 * G),
            ]
        );
    }

    #[test]
    fn the_plan_aligns_and_ends_inside_the_window() {
        let free = [s(0x1_0000, 3 * G), s(5 * G + 0x1_0000, 9 * G)];
        // Aligned to 256 MiB: the first such start in the first stretch is 256 MiB.
        let p = plan(&free, 0x1_0000, 1 << 40, G, 256 * MIB).unwrap();
        assert_eq!(p.target, 256 * MIB);
        // Not before `lowest`: 2 GiB, whose hole ends where the stretch does.
        let p = plan(&free, 2 * G, 1 << 40, G, 256 * MIB).unwrap();
        assert_eq!(p.target, 2 * G);
        assert_eq!(p.hold, vec![s(0x1_0000, 2 * G), s(5 * G + 0x1_0000, 9 * G)]);
        // A window that ends before any stretch could hold it.
        assert!(plan(&free, 2 * G, 2 * G + G / 2, G, 0).is_none());
        // Nothing big enough.
        assert!(plan(&[s(0x1_0000, G / 2)], 0, 1 << 40, G, 0).is_none());
    }

    #[test]
    fn the_hole_is_the_pool_and_its_alignment_whole() {
        let free = [s(6 * G, 10 * G)];
        let p = plan(&free, 0, 1 << 40, 100 * MIB + 5 * K64, 0).unwrap();
        assert_eq!(p.target, 6 * G);
        let hole = (100 * MIB + 5 * K64).next_multiple_of(2 * MIB);
        assert_eq!(p.hold, vec![s(6 * G + hole, 10 * G)]);
    }

    #[test]
    fn stretches_are_cut_inward_to_64_kib() {
        assert_eq!(Stretch::inward(0x1000, 0x30000), Some(s(0x1_0000, 0x3_0000)));
        assert_eq!(Stretch::inward(0x1_0000, 0x1_8000), None);
        assert_eq!(Stretch::inward(0x1_0000, 0x2_0000), Some(s(0x1_0000, 0x2_0000)));
    }

    /// The card's copy covers a read, rounded out to 4 bytes either side.
    #[test]
    fn a_read_is_rounded_out_to_whole_dwords() {
        assert_eq!(rounded(0, 4), (0, 4));
        assert_eq!(rounded(1, 1), (0, 4));
        assert_eq!(rounded(3, 2), (0, 8));
        assert_eq!(rounded(7, 9), (4, 12));
        assert_eq!(rounded(8, 0), (8, 0));
        for off in 0..9usize {
            for len in 1..9usize {
                let (from, n) = rounded(off, len);
                assert!(from <= off && off + len <= from + n && from % 4 == 0 && n % 4 == 0 && off - from < 4 && from + n - (off + len) < 4);
            }
        }
    }

    /// Reads through the card with nothing to read from are refused (the caller reads on the CPU).
    #[test]
    fn a_read_outside_any_pool_is_refused() {
        let mut out = [0u8; 8];
        // SAFETY: `out` is ours.
        assert!(!unsafe { read_via_card(&[(0x1000_0000, 8, out.as_mut_ptr())]) });
        // SAFETY: nothing to write.
        assert!(unsafe { read_via_card(&[]) });
        // And one of no bytes needs no pool.
        // SAFETY: nothing is written.
        assert!(unsafe { read_via_card(&[(0x1000_0000, 0, out.as_mut_ptr())]) });
    }

    /// Ranges that wrap or lie outside are no pool's.
    #[test]
    fn no_pool_holds_what_wraps() {
        assert!(!contains(u64::MAX, 2));
        assert!(!contains(0x1000, u64::MAX));
        assert!(!is_base(0));
    }

    /// The steering on the real address space with a stub mapping (an ordinary `VirtualAlloc`, which
    /// the system puts at the lowest free stretch that holds it): it lands at the target, and
    /// afterwards every stretch that was held is free again.
    ///
    /// Ignored in the parallel suite: for its few seconds it holds every big free stretch of the
    /// process, so that tests that reserve memory beside it fail (some watch and gpu_owned tests did,
    /// in 4 of 4 full runs), and another thread's allocation may take the target and fail it too. Run
    /// alone: `cargo test --release --locked --offline -p darner-gpu --lib rebar_pool -- --ignored --test-threads=1`.
    #[test]
    #[ignore = "holds the process's free address space for seconds: run alone with --test-threads=1"]
    fn steering_lands_at_the_target_and_lets_every_hold_go() {
        const SIZE: usize = 80 * MIB;
        let before = walk(K64, user_end()).len();
        let steered = steer(K64, user_end(), SIZE, 0, || {
            // SAFETY: a new allocation of our own, released by the guard below.
            let p = unsafe { vm::VirtualAlloc(std::ptr::null(), SIZE, vm::MEM_RESERVE | vm::MEM_COMMIT, vm::PAGE_READWRITE) } as usize;
            (p != 0).then(|| (p, Guard(p)))
        });
        struct Guard(usize);
        impl Drop for Guard {
            fn drop(&mut self) {
                // SAFETY: the allocation of the stub.
                unsafe { vm::VirtualFree(self.0 as *mut c_void, 0, vm::MEM_RELEASE) };
            }
        }
        let (at, guard) = steered.result.unwrap_or_else(|why| panic!("not landed: {why:?}"));
        assert_eq!(at % (2 * MIB), 0);
        assert!(!steered.held.is_empty(), "other stretches that could take it are held while it is made");
        for h in &steered.held {
            assert!(!still_held(*h), "a hold at {:#x} was left (landed at {at:#x})", h.start);
        }
        drop(guard);
        let after = walk(K64, user_end()).len();
        // (Other tests allocate beside this one: a few stretches more or less, not all of them held.)
        assert!(after + 8 >= before && before + 8 >= after, "stretches before {before} after {after}");
    }

    /// A mapping the stub puts elsewhere is dropped, holds released. (Ignored as the one above.)
    #[test]
    #[ignore = "holds the process's free address space for seconds: run alone with --test-threads=1"]
    fn a_mapping_that_lands_elsewhere_is_dropped_and_the_holds_are_released() {
        let dropped = std::sync::atomic::AtomicBool::new(false);
        struct Mark<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for Mark<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let steered = steer(K64, user_end(), 80 * MIB, 0, || Some((K64, Mark(&dropped))));
        assert!(matches!(steered.result, Err(Missed::Landed { .. })));
        assert!(dropped.load(Ordering::Relaxed));
        for h in &steered.held {
            assert!(!still_held(*h), "a hold at {:#x} was left", h.start);
        }
        // And one that is refused.
        let steered = steer::<()>(K64, user_end(), 80 * MIB, 0, || None);
        assert!(matches!(steered.result, Err(Missed::Refused)));
    }

    fn hardware_device() -> Option<ID3D12Device> {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::Graphics::Dxgi::*;
        // SAFETY: plain DXGI enumeration and device creation on the card.
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).ok()?;
            let mut i = 0;
            while let Ok(adapter) = factory.EnumAdapters1(i) {
                i += 1;
                let Ok(desc) = adapter.GetDesc1() else { continue };
                if desc.VendorId != 0x10DE || desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                    continue;
                }
                let mut device: Option<ID3D12Device> = None;
                if D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).is_ok() {
                    return device;
                }
            }
            None
        }
    }

    /// A pool of 256 MiB on the card (ignored: it needs the card and a free PC): the pointer is where
    /// it was chosen, a CPU write is read by a compute shader and a copy through a placed buffer,
    /// the card's write shows in the CPU's mapping, VirtualProtect on the mapping is tried (its
    /// answers are printed), and `free` releases it.
    /// `cargo test --release --locked --offline -p darner-gpu --lib rebar_pool -- --ignored --nocapture`
    #[test]
    #[ignore = "needs the card; the game must not be running"]
    fn a_pool_on_the_card_is_written_by_the_cpu_and_read_by_the_card() {
        let Some(device) = hardware_device() else { return };
        let _turn = crate::indirect::tests::warp_turn();
        const SIZE: usize = 256 * MIB;
        // Where the title's pools go: from 4 GiB up to 2^37.
        let (lowest, highest) = (4usize << 30, (1usize << 37) - 1);
        let free_before = walk(K64, user_end());
        let base = make_on(&device, lowest, highest, SIZE, 0).expect("the pool is made");
        assert!(base >= lowest && base + SIZE <= highest + 1 && base % (2 * MIB) == 0, "{base:#x}");
        assert!(contains(base as u64, SIZE as u64) && overlaps(base + SIZE - 1, 8) && !contains(base as u64, SIZE as u64 + 1));
        assert!(is_base(base) && !is_base(base + K64));
        // Nothing held is left: the free stretches are as they were, but for the pool's own.
        let free_after = walk(K64, user_end());
        println!("free stretches before {} after {}", free_before.len(), free_after.len());
        assert!(free_after.len() <= free_before.len() + 1);
        // SAFETY (the whole test): the pool is ours, mapped, 256 MiB, until `free`.
        unsafe {
            let mut info: vm::MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            vm::VirtualQuery(base as *const c_void, &mut info, size_of_val(&info));
            println!("VirtualQuery of the mapping: type {:#x} state {:#x} protect {:#x} region {} MB", info.Type, info.State, info.Protect, info.RegionSize >> 20);
            // The CPU writes; a compute shader through a placed buffer adds the first two words into
            // the third; the CPU reads the answer (a few words: reads cost about 1 us each).
            let (start, len) = (base as u64 + 3 * K64 as u64 + 0x40, 4 * K64 as u64);
            let placed = place(&device, start & !(K64 as u64 - 1), (start + len).next_multiple_of(K64 as u64), start).expect("placed");
            assert_eq!(placed.bias, 0x40);
            let words = start as *mut u32;
            words.write_volatile(1000);
            words.add(1).write_volatile(234);
            for i in 3..64 {
                words.add(i).write_volatile(i as u32 * 7 + 1);
            }
            let mut rig = crate::inplace::Rig::new(&device).unwrap();
            let got = rig.fetch(&placed.buffer, placed.bias, 256).unwrap();
            let want: Vec<u8> = (0..64u32).flat_map(|i| match i {
                0 => 1000u32,
                1 => 234,
                2 => 0,
                _ => i * 7 + 1,
            }.to_le_bytes()).collect();
            assert!(got == want, "the card reads what the CPU wrote");
            rig.shade(placed.gpu).unwrap();
            assert_eq!(words.add(2).read_volatile(), 1234, "a compute shader read the CPU's words and the CPU reads its store");
            // The card (a copy) writes; the CPU's mapping shows it.
            rig.store(&placed.buffer, placed.bias + 0x400, &[0x5a; 256]).unwrap();
            assert!((0..64).all(|i| ((start + 0x400) as *const u32).add(i).read_volatile() == 0x5a5a_5a5a), "the card's write shows in the CPU's mapping");
            // VirtualProtect on the mapping.
            let mut old = 0;
            let ro = vm::VirtualProtect(base as *const c_void, K64, vm::PAGE_READONLY, &mut old);
            println!("VirtualProtect(PAGE_READONLY) on the mapping: {ro} (error {}), old protection {old:#x}", std::io::Error::last_os_error());
            if ro != 0 {
                assert_ne!(vm::VirtualProtect(base as *const c_void, K64, vm::PAGE_READWRITE, &mut old), 0);
            }
            let nx = vm::VirtualProtect(base as *const c_void, K64, vm::PAGE_NOACCESS, &mut old);
            println!("VirtualProtect(PAGE_NOACCESS) on the mapping: {nx} (error {})", std::io::Error::last_os_error());
            if nx != 0 {
                assert_ne!(vm::VirtualProtect(base as *const c_void, K64, vm::PAGE_READWRITE, &mut old), 0);
            }
            // And a decommit of part of it.
            let de = vm::VirtualFree((base + K64) as *mut c_void, K64, vm::MEM_DECOMMIT);
            println!("VirtualFree(MEM_DECOMMIT) of a page of the mapping: {de} (error {})", std::io::Error::last_os_error());
            // The counters see a read of the pool.
            read(Read::Fills, base + 16, 100);
            wrote(base, 10);
            assert_eq!(READ_STATS[Read::Fills as usize][1].load(Ordering::Relaxed), 100);
            drop((rig, placed));
        }
        assert!(free(base));
        assert!(!contains(base as u64, 1) && !is_base(base) && !free(base));
        // SAFETY: a plain query.
        let state = unsafe {
            let mut info: vm::MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            vm::VirtualQuery(base as *const c_void, &mut info, size_of_val(&info));
            info.State
        };
        assert_eq!(state, vm::MEM_FREE, "the address is free again");
    }
    /// What the title's CPU wrote at pool offset `i` in the test below.
    fn pattern(i: usize) -> u8 {
        (i.wrapping_mul(31) ^ (i >> 9) ^ (i >> 17)) as u8
    }

    /// `read_via_card` against bytes the CPU wrote (ignored: it needs the card and a free PC): many
    /// small reads at odd offsets and lengths in one batch, a read of one byte, one that ends at the
    /// pool's last byte, one of 70 MiB (cut into pieces and into more than one round trip), all in one
    /// pool of 256 MiB; each equals what was written. The pool is only read through the card.
    /// `cargo test --release --locked --offline -p darner-gpu --lib rebar_pool -- --ignored --nocapture --test-threads=1`
    #[test]
    #[ignore = "needs the card; the game must not be running"]
    fn the_card_reads_what_the_cpu_wrote_in_a_pool() {
        let Some(device) = hardware_device() else { return };
        let _turn = crate::indirect::tests::warp_turn();
        const SIZE: usize = 256 * MIB;
        const WRITTEN: usize = 80 * MIB;
        let base = make_on(&device, 4usize << 30, (1usize << 37) - 1, SIZE, 0).expect("the pool is made");
        // The CPU writes (it never reads the pool here).
        for k in 0..WRITTEN / (4 * MIB) {
            let part: Vec<u8> = (0..4 * MIB).map(|i| pattern(k * 4 * MIB + i)).collect();
            // SAFETY: inside the pool, mapped; `part` is ours.
            unsafe { std::ptr::copy_nonoverlapping(part.as_ptr(), (base + k * 4 * MIB) as *mut u8, part.len()) };
        }
        // The tail: the last 64 bytes of the pool.
        let tail: Vec<u8> = (0..64).map(|i| pattern(SIZE - 64 + i)).collect();
        // SAFETY: inside the pool.
        unsafe { std::ptr::copy_nonoverlapping(tail.as_ptr(), (base + SIZE - 64) as *mut u8, 64) };
        // Many small reads, odd offsets and lengths, deterministic.
        let mut seed = 0x1234_5678_9ABC_DEF1u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut specs: Vec<(usize, usize)> = (0..600).map(|_| ((next() as usize) % (WRITTEN - 10_000), 1 + (next() as usize) % 9_000)).collect();
        specs.push((1, 1));
        specs.push((WRITTEN / 2 + 3, 3));
        specs.push((SIZE - 61, 61));
        let mut outs: Vec<Vec<u8>> = specs.iter().map(|&(_, len)| vec![0xEE; len]).collect();
        let reads: Vec<(usize, usize, *mut u8)> = specs.iter().zip(&mut outs).map(|(&(off, len), out)| (base + off, len, out.as_mut_ptr())).collect();
        let before = VIA[0].load(Ordering::Relaxed);
        // SAFETY: each `out` is its own vector of `len` bytes.
        assert!(unsafe { read_via_card(&reads) }, "the card read them");
        assert_eq!(VIA[0].load(Ordering::Relaxed), before + 1, "one call, one round trip");
        for (&(off, len), out) in specs.iter().zip(&outs) {
            let want: Vec<u8> = (0..len).map(|i| pattern(off + i)).collect();
            assert!(*out == want, "read of {len} bytes at offset {off:#x}");
        }
        // One very long read: pieces of 16 MiB, groups of up to 64 MiB.
        let long = 70 * MIB + 5;
        let mut out = vec![0u8; long];
        // SAFETY: `out` is ours.
        assert!(unsafe { read_via_card(&[(base + 3, long, out.as_mut_ptr())]) });
        assert!(out.iter().enumerate().all(|(i, &b)| b == pattern(3 + i)), "the long read");
        // A read that is not wholly in the pool is refused whole.
        let mut one = [0u8; 4];
        // SAFETY: `one` is ours.
        assert!(!unsafe { read_via_card(&[(base + SIZE - 2, 4, one.as_mut_ptr())]) });
        assert!(free(base));
    }
}
