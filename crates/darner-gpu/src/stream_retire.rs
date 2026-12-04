//! Phase 1 & 2 of the discrete CPU/GPU memory allocator:
//! - Post-success 64 KiB virtual-page classification ledger (`PoolClass`,
//!   `allocation_id`, monotonic `generation`, live/peak residency counts).
//! - Generation-based, fence-gated streaming retirement queue (`DARNER_STREAM_RETIRE`,
//!   on by default; `=0` disables for A/B comparison).
//!
//! Only successful mappings/unmaps publish to the ledger. Partial unmaps are
//! handled explicitly: a multi-page placed texture is retired only when every
//! 64 KiB page of its footprint is unmapped in the ledger.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};

/// 64 KiB console streaming page granularity.
pub const STREAM_PAGE: usize = 64 << 10;

/// GDKX memory pool classification. Any unrecognized combination stays in
/// `Unknown` and follows the existing conservative path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PoolClass {
    Unknown = 0,
    CpuOnly = 1,
    GpuPrimary = 2,
    WriteCombined = 3,
    Coherent = 4,
}

impl PoolClass {
    pub const COUNT: usize = 5;

    /// Classifies an Xbox GDKX `XMemVirtualAlloc` `(mem_type, protect)` pair.
    /// Unknown combinations return `PoolClass::Unknown`.
    pub fn from_gdkx(mem_type: u32, protect: u32) -> Self {
        const PAGE_WRITECOMBINE: u32 = 0x0400;
        const PAGE_GRAPHICS_NOACCESS: u32 = 0x0800;
        const PAGE_GRAPHICS_READONLY: u32 = 0x1000;
        const PAGE_GRAPHICS_READWRITE: u32 = 0x2000;
        const PAGE_GRAPHICS_EXECUTE: u32 = 0x4000;
        const PAGE_GRAPHICS_EXECUTE_READ: u32 = 0x8000;
        const PAGE_GRAPHICS_EXECUTE_READWRITE: u32 = 0x1_0000;
        const PAGE_GRAPHICS_COHERENT: u32 = 0x2_0000;
        const ANY_GPU_ACCESS: u32 = PAGE_GRAPHICS_READONLY
            | PAGE_GRAPHICS_READWRITE
            | PAGE_GRAPHICS_EXECUTE
            | PAGE_GRAPHICS_EXECUTE_READ
            | PAGE_GRAPHICS_EXECUTE_READWRITE;

        if protect & PAGE_GRAPHICS_COHERENT != 0 {
            return PoolClass::Coherent;
        }
        if protect & PAGE_WRITECOMBINE != 0 && (protect & ANY_GPU_ACCESS) != 0 {
            return PoolClass::WriteCombined;
        }
        if (protect & ANY_GPU_ACCESS) != 0 {
            return PoolClass::GpuPrimary;
        }
        if mem_type == 0x21 && (protect & (ANY_GPU_ACCESS | PAGE_GRAPHICS_NOACCESS)) == 0 {
            return PoolClass::CpuOnly;
        }
        PoolClass::Unknown
    }
}

/// Whether generation-based streaming retirement is active
/// (`DARNER_STREAM_RETIRE=1`; off until a run of ours checks that no texture the card
/// still reads is let go: #320).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("DARNER_STREAM_RETIRE"))
}

#[derive(Clone, Copy, Debug)]
struct PageEntry {
    class: PoolClass,
    #[allow(dead_code)]
    generation: u64,
    #[allow(dead_code)]
    alloc_id: u64,
}

#[derive(Default)]
struct Ledger {
    /// Live mapped 64 KiB virtual pages: `va / STREAM_PAGE` -> metadata.
    pages: HashMap<usize, PageEntry>,
    /// Current live page count per `PoolClass`.
    live_by_class: [u64; PoolClass::COUNT],
    /// Peak total live pages ever observed.
    peak_live_pages: u64,
    /// Total successful map/unmap events recorded.
    map_events: u64,
    unmap_events: u64,
}

static LEDGER: OnceLock<RwLock<Ledger>> = OnceLock::new();
static GENERATION: AtomicU64 = AtomicU64::new(1);
static NEXT_ALLOC_ID: AtomicU64 = AtomicU64::new(1);

fn ledger() -> &'static RwLock<Ledger> {
    LEDGER.get_or_init(|| RwLock::new(Ledger::default()))
}

/// Pending unmapped address ranges `[from, to)` waiting to be drained by
/// `resource::let_go_idle()`.
static UNMAPPED_QUEUE: OnceLock<Mutex<VecDeque<(u64, u64)>>> = OnceLock::new();
#[derive(Default)]
struct DeferredQueue {
    queue: VecDeque<(u64, u64)>,
    seen: HashSet<(u64, u64)>,
}

/// Deferred `(addr, bytes)` spans whose textures were still held by an active
/// command list when first checked; deduplicated and retried on subsequent ticks.
static DEFERRED_QUEUE: OnceLock<Mutex<DeferredQueue>> = OnceLock::new();

const MAX_QUEUE_LEN: usize = 16_384;

fn unmapped_queue() -> &'static Mutex<VecDeque<(u64, u64)>> {
    UNMAPPED_QUEUE.get_or_init(|| Mutex::new(VecDeque::with_capacity(1024)))
}

fn deferred_queue() -> &'static Mutex<DeferredQueue> {
    DEFERRED_QUEUE.get_or_init(|| Mutex::new(DeferredQueue::default()))
}

/// Telemetry counters:
/// [0] retired textures count
/// [1] retired textures bytes
/// [2] deferred (in-flight / referenced) checks
/// [3] partial-unmap textures kept live
/// [4] cumulative drain microseconds
/// [5] drain ticks
pub(crate) static STATS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Allocates a unique `allocation_id` for a new mapping or virtual allocation.
pub fn next_alloc_id() -> u64 {
    NEXT_ALLOC_ID.fetch_add(1, Ordering::Relaxed)
}

/// Records a **successful** mapping or commit of `[base, base + len)` in the
/// post-success ledger.
pub fn record_mapped(base: usize, len: usize, class: PoolClass, alloc_id: u64) {
    // (Kept only with the switch on: a lock and an entry per 64 KiB page mapped.)
    if enabled() {
        note_mapped(base, len, class, alloc_id);
    }
}

fn note_mapped(base: usize, len: usize, class: PoolClass, alloc_id: u64) {
    if base == 0 || len == 0 {
        return;
    }
    let first = base / STREAM_PAGE;
    let last = base.saturating_add(len).div_ceil(STREAM_PAGE);
    let generation = GENERATION.fetch_add(1, Ordering::Relaxed);
    let mut g = ledger().write().unwrap_or_else(|e| e.into_inner());
    g.map_events += 1;
    for page in first..last {
        if let Some(prev) = g.pages.insert(page, PageEntry { class, generation, alloc_id }) {
            let idx = prev.class as usize;
            g.live_by_class[idx] = g.live_by_class[idx].saturating_sub(1);
        }
        g.live_by_class[class as usize] += 1;
    }
    let total = g.pages.len() as u64;
    if total > g.peak_live_pages {
        g.peak_live_pages = total;
    }
}

/// Records a **successful** unmap or free of `[base, base + len)`, bumping the
/// mapping generation and queuing the range for fence-gated GPU retirement.
pub fn record_unmapped(base: usize, len: usize) {
    if enabled() {
        note_unmapped(base, len);
    }
}

fn note_unmapped(base: usize, len: usize) {
    if base == 0 || len == 0 {
        return;
    }
    let first = base / STREAM_PAGE;
    let last = base.saturating_add(len).div_ceil(STREAM_PAGE);
    let _gen = GENERATION.fetch_add(1, Ordering::Relaxed);
    {
        let mut g = ledger().write().unwrap_or_else(|e| e.into_inner());
        g.unmap_events += 1;
        for page in first..last {
            if let Some(prev) = g.pages.remove(&page) {
                let idx = prev.class as usize;
                g.live_by_class[idx] = g.live_by_class[idx].saturating_sub(1);
            }
        }
    }
    if !enabled() {
        return;
    }
    let from = (first * STREAM_PAGE) as u64;
    let to = (last * STREAM_PAGE) as u64;
    let mut q = unmapped_queue().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(back) = q.back_mut()
        && back.1 == from
        && to.saturating_sub(back.0) <= (64 << 20)
    {
        back.1 = to;
        return;
    }
    if q.len() >= MAX_QUEUE_LEN {
        q.pop_front();
    }
    q.push_back((from, to));
}

/// Returns `true` only if **no** 64 KiB page covering `[addr, addr + bytes)` is
/// currently live in the post-success mapping ledger. Explicitly preserves
/// partially unmapped multi-page resources.
pub(crate) fn is_wholly_unmapped(addr: u64, bytes: u64) -> bool {
    let len = bytes.max(1) as usize;
    let base = addr as usize;
    let first = base / STREAM_PAGE;
    let last = base.saturating_add(len).div_ceil(STREAM_PAGE);
    let g = ledger().read().unwrap_or_else(|e| e.into_inner());
    // If the ledger has never observed any mappings (e.g. unit tests or
    // synthetic hosts), be conservative and report mapped.
    if g.map_events == 0 {
        return false;
    }
    for page in first..last {
        if g.pages.contains_key(&page) {
            return false;
        }
    }
    true
}

/// Drains up to `max_ranges` unmapped `[from, to)` ranges (plus deferred retry
/// ranges) for bounded retirement on `darner-submit`.
pub(crate) fn drain_unmapped(max_ranges: usize) -> Vec<(u64, u64)> {
    let mut out = Vec::with_capacity(max_ranges.min(256));
    {
        let mut dq = deferred_queue().lock().unwrap_or_else(|e| e.into_inner());
        let take = dq.queue.len().min(max_ranges / 2);
        for _ in 0..take {
            if let Some((addr, bytes)) = dq.queue.pop_front() {
                dq.seen.remove(&(addr, bytes));
                out.push((addr, addr.saturating_add(bytes.max(1))));
            }
        }
    }
    {
        let mut uq = unmapped_queue().lock().unwrap_or_else(|e| e.into_inner());
        while out.len() < max_ranges {
            let Some(range) = uq.pop_front() else {
                break;
            };
            out.push(range);
        }
    }
    out
}

/// Re-queues an unmapped texture span that was still referenced by an active
/// command list so it can be retired once its GPU fence lands.
pub(crate) fn requeue_deferred(addr: u64, bytes: u64) {
    let mut dq = deferred_queue().lock().unwrap_or_else(|e| e.into_inner());
    if dq.queue.len() < MAX_QUEUE_LEN / 2 && dq.seen.insert((addr, bytes)) {
        dq.queue.push_back((addr, bytes));
    }
}

/// Snapshot of current live residency (in MiB) by `PoolClass`, plus peak MiB.
pub(crate) fn ledger_snapshot_mib() -> ([f64; PoolClass::COUNT], f64, u64, u64) {
    let g = ledger().read().unwrap_or_else(|e| e.into_inner());
    let to_mib = |pages: u64| (pages as f64 * STREAM_PAGE as f64) / (1024.0 * 1024.0);
    let mut by_class = [0.0; PoolClass::COUNT];
    for i in 0..PoolClass::COUNT {
        by_class[i] = to_mib(g.live_by_class[i]);
    }
    (by_class, to_mib(g.peak_live_pages), g.map_events, g.unmap_events)
}

/// Logs a concise telemetry line at most once every 5 seconds when active.
pub(crate) fn log_summary_if_due() {
    static LAST_MS: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    let prev = LAST_MS.load(Ordering::Relaxed);
    if now < prev + 5000
        || LAST_MS
            .compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    let (by_class, peak_mib, maps, unmaps) = ledger_snapshot_mib();
    if maps == 0 && unmaps == 0 {
        return;
    }
    let retired = STATS[0].load(Ordering::Relaxed);
    let retired_mb = STATS[1].load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    let deferred = STATS[2].load(Ordering::Relaxed);
    let partial = STATS[3].load(Ordering::Relaxed);
    let drain_us = STATS[4].load(Ordering::Relaxed);
    let ticks = STATS[5].load(Ordering::Relaxed).max(1);
    tracing::info!(
        "stream_retire (DARNER_STREAM_RETIRE={}): live MiB [gpu={:.1}, wc={:.1}, coherent={:.1}, cpu={:.1}, unknown={:.1}] peak={:.1} MiB (maps={maps}, unmaps={unmaps}); retired={retired} ({retired_mb:.1} MiB), deferred_in_flight={deferred}, partial_kept={partial}, avg_drain_us={:.1}",
        u8::from(enabled()),
        by_class[PoolClass::GpuPrimary as usize],
        by_class[PoolClass::WriteCombined as usize],
        by_class[PoolClass::Coherent as usize],
        by_class[PoolClass::CpuOnly as usize],
        by_class[PoolClass::Unknown as usize],
        peak_mib,
        drain_us as f64 / ticks as f64,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_observed_gdkx_pools() {
        assert_eq!(PoolClass::from_gdkx(0x21, 0x4), PoolClass::CpuOnly);
        assert_eq!(PoolClass::from_gdkx(0x03, 0x801), PoolClass::Unknown);
        assert_eq!(PoolClass::from_gdkx(0x183, 0x22004), PoolClass::Coherent);
        assert_eq!(PoolClass::from_gdkx(0x283, 0x2404), PoolClass::WriteCombined);
        assert_eq!(PoolClass::from_gdkx(0x23, 0x2004), PoolClass::GpuPrimary);
        assert_eq!(PoolClass::from_gdkx(0x27, 0x8404), PoolClass::WriteCombined);
        assert_eq!(PoolClass::from_gdkx(0x27, 0x1004), PoolClass::GpuPrimary);
        assert_eq!(PoolClass::from_gdkx(0x0, 0x4), PoolClass::Unknown);
    }

    #[test]
    fn partial_unmap_keeps_multi_page_resource_live() {
        let base = 0x5000_0000usize;
        let id = next_alloc_id();
        note_mapped(base, 3 * STREAM_PAGE, PoolClass::GpuPrimary, id);
        assert!(!is_wholly_unmapped(base as u64, (3 * STREAM_PAGE) as u64));

        // Unmap only the first page: resource must remain live (partial unmap).
        note_unmapped(base, STREAM_PAGE);
        assert!(!is_wholly_unmapped(base as u64, (3 * STREAM_PAGE) as u64));
        assert!(is_wholly_unmapped(base as u64, STREAM_PAGE as u64));

        // Unmap remaining two pages: resource is now wholly unmapped.
        note_unmapped(base + STREAM_PAGE, 2 * STREAM_PAGE);
        assert!(is_wholly_unmapped(base as u64, (3 * STREAM_PAGE) as u64));
    }
}
