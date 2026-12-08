//! `DARNER_PORTED_CORE_RTMEM=1` (off by default): the hardware module's structure memory as the
//! port source keeps it.
//!
//! In the port source (`crate::rt` here, which runs only with its builder hooks) the title's
//! structure memory is the layer's buffers: a structure the title allocates is built at its own
//! card address, in place, so when the title's allocator hands that range to another structure
//! the old one is simply written over; a compaction copy is a real host compaction to the size
//! the card wrote at the build; and nothing is kept for a build's scratch past the title's own
//! scratch range. Its panel's "ray tracing" figure counts the bytes structures, positions and
//! scratch take, not the free room of the heaps they are cut from.
//!
//! This module (`hwrt`) keys a host structure by the title's address instead, and learns nothing
//! of the title's allocator: a structure whose range the title gave to another stayed until the
//! budget's least-recently-used walk took it, every structure kept the prebuild's largest size
//! (a compaction copy was an alias of the uncompacted one), each top-level build took a new
//! buffer of 4 MiB or more, and up to 256 MiB of freed scratch pieces were kept.
//!
//! With the switch:
//! - **ranges**: every bottom-level build, and every copy, is placed in the title's address
//!   space at the size the title was told for it ([`Ranges`]); a structure whose range a newer
//!   one meets is ended, as the title's own write over its memory ends it in the port source
//!   (out of the lookup table, the top levels' table and the eviction's requests, as when the
//!   title frees the memory: `title_memory_freed_many`);
//! - **compaction**: a full build the title asks a compacted size of, made without
//!   `ALLOW_UPDATE`, has the card write its compacted size into a mapped qword
//!   ([`SizeSlot`]); a compaction copy (mode 1) whose source's size has been written is a host
//!   compaction into a buffer of that size, not an alias. The title is still told the prebuild
//!   size (its own placement is unchanged);
//! - **top levels**: with a buffer per build (`DARNER_HW_RT_TLAS_FRESH`, on), the buffer is the
//!   size the build needs on 64 KiB, not a power of two of 4 MiB or more;
//! - **scratch**: at most [`SPARE_MOST`] of freed scratch pieces are kept.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::{AsKind, HostAs, HwRtManager, OwnedBuild, ReadyBlas};
use crate::host::HostList;

/// The switch, read once.
pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = asked(std::env::var_os("DARNER_PORTED_CORE_RTMEM").as_deref());
        if on {
            tracing::info!(
                "DARNER_PORTED_CORE_RTMEM=1: hardware RT structures end where the title places another, compaction \
                 copies compact, top levels take the size they need, at most {} MB of scratch pieces kept",
                SPARE_MOST >> 20
            );
        }
        on
    })
}

fn asked(value: Option<&std::ffi::OsStr>) -> bool {
    value.and_then(std::ffi::OsStr::to_str).is_some_and(|v| v.trim() == "1")
}

/// Freed scratch pieces kept for the next builds, at most, with the switch.
pub(super) const SPARE_MOST: u64 = 64 << 20;

/// The most bytes of freed scratch pieces kept (`default` without the switch).
pub(super) fn lease_spare(default: u64) -> u64 {
    lease_spare_for(on(), default)
}

fn lease_spare_for(on: bool, default: u64) -> u64 {
    if on { default.min(SPARE_MOST) } else { default }
}

/// A placed buffer's step.
const STEP: u64 = 64 << 10;

/// The bytes of a top level's buffer that needs `need` (`default` without the switch, or when
/// a build may be made again in the same buffer: then a little room keeps it there).
pub(super) fn top_level_bytes(need: u64, fresh: bool, default: u64) -> u64 {
    top_level_bytes_for(on(), need, fresh, default)
}

fn top_level_bytes_for(on: bool, need: u64, fresh: bool, default: u64) -> u64 {
    if on && fresh { need.max(1).next_multiple_of(STEP) } else { default }
}

// ---- ranges ----

/// The title's address ranges of the bottom levels placed so far, each at the size the title was
/// told for it: never two that meet (a newer one ends those it meets). An entry may name a
/// structure that has gone since (evicted, freed with the title's memory): it only ends what is
/// there when a newer one meets it.
#[derive(Default)]
struct Ranges {
    by_start: BTreeMap<u64, u64>,
}

/// The most ranges kept; past it they are forgotten (a forgotten range only ends nothing).
const RANGES_MOST: usize = 1 << 20;

impl Ranges {
    /// `len` bytes at `at` are one structure's from now on: the starts of the ranges it meets
    /// (other than `at` itself), which end.
    fn place(&mut self, at: u64, len: u64) -> Vec<u64> {
        let end = at.saturating_add(len.max(1));
        let mut ended = Vec::new();
        // The ranges never meet, so only the last one before `at` can reach into it.
        if let Some((&start, &l)) = self.by_start.range(..at).next_back()
            && start.saturating_add(l) > at
        {
            ended.push(start);
        }
        ended.extend(self.by_start.range(at.saturating_add(1)..end).map(|(&start, _)| start));
        for start in &ended {
            self.by_start.remove(start);
        }
        if self.by_start.len() >= RANGES_MOST {
            self.by_start.clear();
        }
        self.by_start.insert(at, len.max(1));
        ended
    }

    fn len_at(&self, at: u64) -> Option<u64> {
        self.by_start.get(&at).copied()
    }
}

fn ranges() -> std::sync::MutexGuard<'static, Ranges> {
    static RANGES: OnceLock<Mutex<Ranges>> = OnceLock::new();
    RANGES.get_or_init(|| Mutex::new(Ranges::default())).lock().unwrap_or_else(|e| e.into_inner())
}

/// Since the start: 0 structures ended where the title placed another, 1 of them in the lookup
/// table then, 2 their bytes; 3 compaction copies made, 4 their sources' bytes, 5 theirs;
/// 6 compaction copies left aliases (no size written yet, or a source that cannot be
/// compacted); 7 size slots written by builds; 8 builds placed with no size known.
static COUNTS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];

const PERFORM_UPDATE: u32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0 as u32;
const ALLOW_UPDATE: i32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0;
const ALLOW_COMPACTION: i32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION.0;
/// D3D12's (and the title's) compacting copy mode.
const COPY_COMPACT: u32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT.0 as u32;

// ---- compacted sizes ----

/// Qwords of one block of size slots.
const BLOCK_QWORDS: usize = 8192;

/// A mapped buffer the card writes compacted sizes into, a qword a structure (the port source's
/// `PostBuild`), in runs that a wave of builds takes ([`Run`]).
struct SizeBlock {
    resource: ID3D12Resource,
    gpu: u64,
    data: *mut u64,
    /// Bit set: the qword is in a run.
    used: Mutex<[u64; BLOCK_QWORDS / 64]>,
}

// SAFETY: a D3D12 resource and its persistent mapping; a run's qwords are written by the card
// alone (zeroed by the CPU before any list names them) and read by the CPU.
unsafe impl Send for SizeBlock {}
// SAFETY: as above.
unsafe impl Sync for SizeBlock {}

/// Consecutive qwords of a [`SizeBlock`]: held by the structures whose sizes they are and by the
/// list that writes them (until it is reset after its last execution); given back when all
/// have let go, so the card never writes one that is taken again.
pub(super) struct Run {
    block: Arc<SizeBlock>,
    first: usize,
    count: usize,
}

impl Drop for Run {
    fn drop(&mut self) {
        let mut used = self.block.used.lock().unwrap_or_else(|e| e.into_inner());
        super::mark_units(&mut used[..], self.first, self.count, false);
    }
}

/// The qword of a [`Run`] that one structure's compacted size is written into.
pub(super) struct SizeSlot {
    run: Arc<Run>,
    index: usize,
}

impl SizeSlot {
    /// The size the card wrote; 0 until it has.
    fn written(&self) -> u64 {
        // SAFETY: a qword of the block's mapping, inside the run, alive while the run is; the
        // card writes it whole.
        unsafe { std::ptr::read_volatile(self.run.block.data.add(self.run.first + self.index)) }
    }
}

fn blocks() -> std::sync::MutexGuard<'static, Vec<Arc<SizeBlock>>> {
    static BLOCKS: OnceLock<Mutex<Vec<Arc<SizeBlock>>>> = OnceLock::new();
    BLOCKS.get_or_init(|| Mutex::new(Vec::new())).lock().unwrap_or_else(|e| e.into_inner())
}

/// `count` consecutive qwords, zeroed; `None` when no block can be made.
fn take_run(count: usize) -> Option<Arc<Run>> {
    if count == 0 || count > BLOCK_QWORDS {
        return None;
    }
    let mut all = blocks();
    for block in all.iter() {
        let mut used = block.used.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(first) = super::first_free_run(&used[..], count) {
            super::mark_units(&mut used[..], first, count, true);
            drop(used);
            return Some(zeroed(Arc::new(Run { block: block.clone(), first, count })));
        }
    }
    let (resource, data) = crate::host::host()?.shared_buffer((BLOCK_QWORDS * 8) as u64)?;
    super::name(&resource, || "hwrt compacted sizes".to_owned());
    // SAFETY: a live resource.
    let gpu = unsafe { resource.GetGPUVirtualAddress() };
    let block = Arc::new(SizeBlock { resource, gpu, data: data.cast(), used: Mutex::new([0; BLOCK_QWORDS / 64]) });
    super::mark_units(&mut block.used.lock().unwrap_or_else(|e| e.into_inner())[..], 0, count, true);
    all.push(block.clone());
    Some(zeroed(Arc::new(Run { block, first: 0, count })))
}

fn zeroed(run: Arc<Run>) -> Arc<Run> {
    // SAFETY: the run's qwords, in the block's mapping; no list names them yet.
    unsafe { std::ptr::write_bytes(run.block.data.add(run.first), 0, run.count) };
    run
}

/// Whether a wave's build may be compacted: a full build (no update) with `ALLOW_COMPACTION`,
/// without `ALLOW_UPDATE` (a compacted structure is not updated here), whose title asks its
/// compacted size (post-build kind 0: only then does the title copy it in mode 1).
fn compactable(is_refit: bool, flags: i32, postbuild: &[(u64, u32)]) -> bool {
    !is_refit && flags & ALLOW_UPDATE == 0 && flags & ALLOW_COMPACTION != 0 && postbuild.iter().any(|&(_, kind)| kind == 0)
}

impl HwRtManager {
    /// After a wave's builds (their UAV barrier recorded): those that may be compacted have the
    /// card write their compacted sizes into a run of qwords of ours; every other structure of
    /// the wave forgets the size it had (it was built anew, or updated).
    pub(super) fn compacted_sizes(&self, list: &HostList, list4: &ID3D12GraphicsCommandList4, wave: &[ReadyBlas<'_>]) {
        let want: Vec<&ReadyBlas<'_>> = wave.iter().filter(|r| compactable(r.is_refit, r.flags.0, r.postbuild)).collect();
        for r in wave {
            *r.dest_as.compact.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        if want.is_empty() {
            return;
        }
        let Some(run) = take_run(want.len()) else { return };
        let addresses: Vec<u64> = want.iter().map(|r| r.dest_as.gpu_va).collect();
        let desc = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC {
            DestBuffer: run.block.gpu + run.first as u64 * 8,
            InfoType: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_COMPACTED_SIZE,
        };
        // SAFETY: an open list; the structures were built behind the barrier before this, and
        // are kept on the list; the run's qwords are this list's alone (a buffer, promoted to
        // unordered access).
        unsafe { list4.EmitRaytracingAccelerationStructurePostbuildInfo(&desc, &addresses) };
        list.keep(&run.block.resource);
        list.hold(Box::new(run.clone()));
        for (index, r) in want.iter().enumerate() {
            *r.dest_as.compact.lock().unwrap_or_else(|e| e.into_inner()) = Some(SizeSlot { run: run.clone(), index });
        }
        COUNTS[7].fetch_add(want.len() as u64, Ordering::Relaxed);
    }

    /// A compaction copy as the port source makes it: the source's host structure compacted into
    /// a buffer of its own at `dest`, of the size the card wrote at its build. `false` (the
    /// caller makes an alias, as before) when the copy does not compact, the source is no bottom
    /// level of ours that may be compacted, or its size has not been written yet.
    pub(super) fn compact_copy(&self, list: &HostList, dest: u64, src: u64, mode: u32) -> bool {
        if mode != COPY_COMPACT {
            return false;
        }
        let from = {
            let map = self.as_map.read().unwrap_or_else(|e| e.into_inner());
            map.get(&src).filter(|e| e.kind == AsKind::Blas && !e.allow_update).cloned()
        };
        let size = from.as_ref().and_then(|f| {
            let n = f.compact.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(SizeSlot::written)?;
            (n != 0 && n <= f.size).then_some(n)
        });
        let (Some(from), Some(size)) = (from, size) else {
            COUNTS[6].fetch_add(1, Ordering::Relaxed);
            return false;
        };
        let Ok(list4) = list.list.cast::<ID3D12GraphicsCommandList4>() else {
            return false;
        };
        let Some(to) = self.alloc_or_reuse_as(
            dest,
            AsKind::Blas,
            size,
            false,
            from.base_flags & !ALLOW_COMPACTION,
            0,
            from.geom_keys.clone(),
            from.num_descs,
            true,
        ) else {
            COUNTS[6].fetch_add(1, Ordering::Relaxed);
            return false;
        };
        list.keep(&from.buffer);
        list.keep(&to.buffer);
        let uav = D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, ..Default::default() };
        // SAFETY: an open list; both structures are kept on it; the destination holds at least
        // the compacted size the card wrote for the source's build.
        unsafe {
            list4.ResourceBarrier(std::slice::from_ref(&uav));
            list4.CopyRaytracingAccelerationStructure(
                to.gpu_va,
                from.gpu_va,
                D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT,
            );
            list4.ResourceBarrier(std::slice::from_ref(&uav));
        }
        let built = to.built.clone();
        list.at_submit(move || built.store(true, Ordering::Release));
        self.show(list, vec![(dest, to.shown())]);
        self.lru.lock().unwrap_or_else(|e| e.into_inner()).copied(dest, src, crate::frame::current());
        super::STATS[4].fetch_add(1, Ordering::Relaxed);
        let n = COUNTS[3].fetch_add(1, Ordering::Relaxed) + 1;
        COUNTS[4].fetch_add(from.size, Ordering::Relaxed);
        COUNTS[5].fetch_add(to.size, Ordering::Relaxed);
        if n <= 3 {
            tracing::info!(
                dest = format_args!("{dest:#x}"),
                src = format_args!("{src:#x}"),
                from = from.size,
                to = to.size,
                "hardware RT: compaction copy made as a host compaction (DARNER_PORTED_CORE_RTMEM)"
            );
        }
        true
    }

    /// The title's bottom-level builds in its order: each is placed at the size the title was
    /// told for it ([`Ranges`]), and the structures it meets end. An update into its own source
    /// changes nothing; one into another address takes its source's range.
    pub(super) fn builds_placed(&self, builds: &[OwnedBuild]) {
        let mut ended = Vec::new();
        for b in builds.iter().filter(|b| !b.is_tlas && !b.is_rehydrate && b.dest_va != 0) {
            let update = b.flags & PERFORM_UPDATE != 0;
            if update && b.source_va == b.dest_va {
                continue;
            }
            let len = if update { ranges().len_at(b.source_va) } else { self.told_len(b) };
            let Some(len) = len else {
                COUNTS[8].fetch_add(1, Ordering::Relaxed);
                continue;
            };
            ended.extend(ranges().place(b.dest_va, len));
        }
        self.end(&ended, &[]);
    }

    /// A copy to `dest`: placed at the size the title was told its source's copy takes (the
    /// size it was told at the source's build, which is what it is told for a compacted size).
    pub(super) fn copy_placed(&self, dest: u64, src: u64) {
        if dest == 0 || src == 0 || dest == src {
            return;
        }
        let len = {
            let map = self.as_map.read().unwrap_or_else(|e| e.into_inner());
            map.get(&src).filter(|e| e.kind == AsKind::Blas).map(|e| e.size)
        };
        let Some(len) = len.or_else(|| ranges().len_at(src)) else {
            return;
        };
        let ended = ranges().place(dest, len);
        self.end(&ended, &[src]);
    }

    /// The size the title was told for `b` at its prebuild (`prebuild_info`, the same inputs).
    fn told_len(&self, b: &OwnedBuild) -> Option<u64> {
        let geoms = super::prebuild_geoms(b.geometries.clone());
        if geoms.is_empty() {
            return None;
        }
        let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
            Flags: super::pc_build_flags(b.flags & !PERFORM_UPDATE, false),
            NumDescs: geoms.len() as u32,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 { pGeometryDescs: geoms.as_ptr() },
        };
        let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        // SAFETY: valid inputs (`geoms` alive) and out pointer.
        unsafe { self.device5.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
        (info.ResultDataMaxSizeInBytes != 0).then(|| super::told_size(info.ResultDataMaxSizeInBytes))
    }

    /// The bottom levels at `ended` end, as when the title frees their memory: out of the lookup
    /// table and the top levels' table, their waiting builds dropped, not built again after an
    /// eviction. `keep`: never ended (a copy's source).
    fn end(&self, ended: &[u64], keep: &[u64]) {
        let gone: HashSet<u64> = ended.iter().copied().filter(|k| !keep.contains(k)).collect();
        if gone.is_empty() {
            return;
        }
        let dropped: Vec<Arc<HostAs>> = {
            let mut map = self.as_map.write().unwrap_or_else(|e| e.into_inner());
            gone.iter()
                .filter_map(|k| match map.get(k) {
                    Some(e) if e.kind == AsKind::Blas => map.remove(k),
                    _ => None,
                })
                .collect()
        };
        let is_gone = |va: u64| gone.contains(&va);
        self.hide(is_gone);
        let waited = self.queue.lock().unwrap_or_else(|e| e.into_inner()).waiting.retain(|va| !is_gone(va));
        self.lru.lock().unwrap_or_else(|e| e.into_inner()).forget(is_gone);
        COUNTS[0].fetch_add(gone.len() as u64, Ordering::Relaxed);
        COUNTS[1].fetch_add(dropped.len() as u64, Ordering::Relaxed);
        COUNTS[2].fetch_add(dropped.iter().map(|e| e.size).sum::<u64>(), Ordering::Relaxed);
        if !dropped.is_empty() || waited > 0 {
            self.as_map_version.fetch_add(1, Ordering::Release);
        }
        // (Dropped out of the locks: each structure retires past the fences.)
        drop(dropped);
    }
}

/// The switch's line with the hardware module's report.
pub(super) fn report() {
    if !on() {
        return;
    }
    let c = |i: usize| COUNTS[i].load(Ordering::Relaxed);
    let (ranges_n, blocks_n) = (ranges().by_start.len(), blocks().len());
    tracing::info!(
        "hardware RT memory (DARNER_PORTED_CORE_RTMEM): structures ended where the title placed another {} ({} in the \
         table, {} MB); compaction copies made {} ({} MB to {} MB), left aliases {}; sizes asked of the card {}; \
         builds placed with no size {}; ranges {ranges_n}, size blocks {blocks_n}",
        c(0),
        c(1),
        c(2) >> 20,
        c(3),
        c(4) >> 20,
        c(5) >> 20,
        c(6),
        c(7),
        c(8),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn the_switch_is_off_unless_it_is_one() {
        assert!(!asked(None));
        assert!(!asked(Some(OsStr::new("0"))));
        assert!(!asked(Some(OsStr::new(""))));
        assert!(asked(Some(OsStr::new("1"))));
        assert!(asked(Some(OsStr::new(" 1 "))));
    }

    #[test]
    fn off_changes_no_size() {
        assert_eq!(lease_spare_for(false, 256 << 20), 256 << 20);
        assert_eq!(top_level_bytes_for(false, 300 << 10, true, 4 << 20), 4 << 20);
    }

    #[test]
    fn on_keeps_less_scratch_and_sizes_fresh_top_levels_to_their_need() {
        assert_eq!(lease_spare_for(true, 256 << 20), SPARE_MOST);
        assert_eq!(lease_spare_for(true, 16 << 20), 16 << 20);
        assert_eq!(top_level_bytes_for(true, 300 << 10, true, 4 << 20), 320 << 10);
        assert_eq!(top_level_bytes_for(true, 256, true, 4 << 20), 64 << 10);
        // Built again in place: the room stays.
        assert_eq!(top_level_bytes_for(true, 300 << 10, false, 4 << 20), 4 << 20);
    }

    #[test]
    fn a_range_placed_ends_those_it_meets_and_no_other() {
        let mut r = Ranges::default();
        assert!(r.place(0x1000, 0x100).is_empty());
        assert!(r.place(0x1100, 0x100).is_empty(), "touching is not meeting");
        assert!(r.place(0x2000, 0x400).is_empty());
        // Starts inside the first: it ends.
        assert_eq!(r.place(0x1080, 0x40), vec![0x1000]);
        // After the one at 0x1080 (which ends at 0x10c0), over the starts of two.
        let mut ended = r.place(0x10f0, 0x1000);
        ended.sort_unstable();
        assert_eq!(ended, vec![0x1100, 0x2000]);
        assert_eq!(r.len_at(0x1080), Some(0x40));
        // Starts inside the one before it.
        assert_eq!(r.place(0x1ff0, 0x20), vec![0x10f0]);
        assert_eq!(r.len_at(0x1ff0), Some(0x20));
        assert_eq!(r.len_at(0x2000), None);
    }

    #[test]
    fn the_same_start_again_is_no_end_and_takes_the_new_size() {
        let mut r = Ranges::default();
        r.place(0x4000, 0x800);
        r.place(0x4800, 0x100);
        assert!(r.place(0x4000, 0x200).is_empty());
        assert_eq!(r.len_at(0x4000), Some(0x200));
        // Larger now: it meets the next.
        assert_eq!(r.place(0x4000, 0x900), vec![0x4800]);
    }

    #[test]
    fn ranges_never_meet_after_any_order_of_places() {
        let mut r = Ranges::default();
        let mut seed = 0x1234_5678_u64;
        for _ in 0..5000 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let at = (seed >> 20) % 0x10_0000 & !0xff;
            let len = ((seed >> 44) % 0x4000).max(1);
            r.place(at, len);
            let mut last_end = 0u64;
            for (&s, &l) in &r.by_start {
                assert!(s >= last_end, "ranges meet at {s:#x}");
                last_end = s + l;
            }
        }
    }

    #[test]
    fn only_full_builds_without_update_whose_size_is_asked_compact() {
        let ac = ALLOW_COMPACTION;
        assert!(compactable(false, ac, &[(0x10, 0)]));
        assert!(!compactable(true, ac, &[(0x10, 0)]), "a refit");
        assert!(!compactable(false, ac | ALLOW_UPDATE, &[(0x10, 0)]), "may be updated");
        assert!(!compactable(false, 0, &[(0x10, 0)]), "no ALLOW_COMPACTION");
        assert!(!compactable(false, ac, &[(0x10, 3)]), "the current size is asked, not the compacted");
        assert!(!compactable(false, ac, &[]));
    }
}
