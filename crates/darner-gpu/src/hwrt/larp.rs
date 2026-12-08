//! `DARNER_HW_RT_HOST=inplace` (off unless set; unset or `legacy` is the
//! earlier side, `hwrt.rs`; `DARNER_HW_RT=1` still required): the host side of hardware ray
//! tracing as CNF-Larp has it, structures built inside the title's own
//! structure memory.
//! Ported from CNF-Larp (recklessfish, GPL-3.0-or-later),
//! `crates/larp-gpu/src/rt.rs` and `bvh.rs`, with `apps/larp/src/hooks.rs`'s
//! two detours (`apps/darner` `bvh_memory.rs`). Adapted to this tree: the
//! builder's calls arrive through `darner-hle`'s `xboxbvh` (the DLL replaced,
//! not its imports hooked), the layer's work goes into the title's list as
//! [`crate::list::external`] work (in the list's order with `DARNER_THIN=1`),
//! the buffers of a call (instances, decoded inputs, a rehydrate's scratch)
//! are leases of [`super::HwRtManager`], the empty top level is the
//! manager's, the blocks of structure memory are made whole unless
//! `DARNER_HW_RT_RESERVED=1` (below), and heap slots are pointed at a
//! top level by [`crate::descriptor::refresh_tlas_views`] once its first
//! build is submitted (Larp's `Remake`).
//!
//! The title's prebuild is answered with the host device's sizes of the same
//! inputs ([`prebuild`]), so every size the title holds for a structure and
//! its scratch is the host's. The title's structure memory is the layer's
//! buffers: each block the title asks for (`xmem_alloc_wc_256_or_break`) is a
//! host buffer in the structures' state and the title is given its card
//! address ([`block`]); the title's own allocator hands out ranges of the
//! arena's block as offsets from that address. A structure is built at its
//! destination, inside the block it lies in, when the host's size fits the
//! range the title gave it ([`placed`]); an update is in place. The title's
//! free (`xmem_free_bvh`, [`freed`]) ends the record there; a block goes once
//! the submissions in flight have run. So the title's allocator and its frees
//! decide lifetimes: no per-frame build budget, no eviction, no rebuilds.
//!
//! Prebuilt structures (a rehydrate's) are named by an address of streamed
//! memory and lie in ranges of slabs of ours ([`Slab`], [`Lease`]); one ends
//! when the streamed memory its address lies in is taken back ([`released`]).
//! No structure buffer has a card range that meets streamed memory's address
//! range ([`structure_buffer`]), so a name is one kind or the other.
//!
//! The title's compacted-size asks are answered from the host structure's
//! own post-build information (emitted into a buffer of ours at the build,
//! copied into the host copy of the title's destination on the same list),
//! and a compaction copy compacts the host structure to the size the card
//! wrote there ([`copied`]). This is the compaction on this path;
//! `DARNER_HW_RT_COMPACT` (`super`'s queue) is not used here.
//!
//! A top level is built from the title's instances with every bottom level's
//! name replaced by its host structure's card address ([`INSTANCES`]: an
//! instance naming no host structure gets mask 0 and no structure, counted).
//!
//! The console's packed index format 53 and its quantised vertex format 16
//! are decoded on the card by passes of ours before the builds ([`DECODE`],
//! [`POSITIONS`]), into 16-bit indices and R32G32B32_FLOAT positions, the
//! formats the prebuild is told.
//!
//! With `DARNER_HW_RT_POSITIONS_MB` or `DARNER_HW_RT_POSITIONS` (on unless
//! `=0` on this side, as Larp's pool is; [`pool_bytes`]), each host bottom
//! level also has a copy of its triangles' positions in one pool buffer
//! ([`Range`]), written by a pass of ours ([`TRIANGLES`]) from the inputs its
//! build reads, and each host top level an array of one dword an instance:
//! the pool offset of the copy of the bottom level the instance names, or
//! [`NONE`] ([`INSTANCES`]). A translated program that reads the hit
//! triangle (`DARNER_HW_RT_POSITIONS=1`, `darner_shader::emit::SLOT_HIT_POOL`)
//! is given the pool ([`pool`]) and the array of the top level it traces
//! ([`bind_with_array`]) as root views, and the pool's size ([`pool_size`]).
//!
//! Kept from ours, which Larp has not (`super`'s module comment, #3706): a
//! triangle naming a vertex at or past `VertexCount` becomes `0,0,0` (the
//! title's 16- and 32-bit indices are copied on the card, as 32-bit, at every
//! build), and positions of format 6 that are not finite or farther than
//! 1e10 become NaN (an inactive triangle); the prebuild is told the formats
//! the build gives, so the sizes stay the host's.
//!
//! Larp records its work at the title's call, so what its map holds at a call
//! is what the card will find. Here the work is the list's external work,
//! recorded later and maybe on another thread, so with
//! `DARNER_HW_RT_INPLACE_CHECKS` (on unless `=0`, [`checks`]) what depends on
//! the map is decided when the list is recorded ([`plan`]): an update is made
//! only of a structure built with the same flags and geometries ([`Shape`],
//! DXR's rule for `PERFORM_UPDATE`, as `super`'s refit keys them), else it is
//! a full build where that fits, or refused; a build's or copy's size is
//! checked against the range the title gave it then (Larp's span check at
//! its recording); and a refusal at a call ends the record there in the
//! list's order ([`forget`]). The flashing lights, water tiles and far clouds
//! seen with this side and not `super`'s (2026-12-07) were the suspect.
//!
//! The lights still flicker with the checks (2026-12-07), so this side's
//! remaining differences from `super`'s can each be taken away by a switch
//! (all off by default, [`over`], [`compacting`], [`updates_off`],
//! [`tlas_rebuild`], [`decode_cpu`], [`full_barriers`]), and
//! `DARNER_HW_RT_INPLACE_STALE=1` counts traces of a top level after a
//! bottom level it names was written again in place ([`stale`]); the
//! report's "bisect" line counts them.
//!
//! **Memory where it is used** (`DARNER_HW_RT_RESERVED=1`, off by default,
//! [`reserved`]; as the port source keeps them). The blocks of the title's
//! structure memory and the positions' pool are named by addresses that must
//! not change and are used in a small part of their size: with the switch
//! each is a reserved buffer (`crate::sparse::Sparse::reserved`) whose memory
//! is mapped where it is used, in chunks of [`BLOCK_CHUNK`] and
//! [`POOL_CHUNK`], made whole where that cannot be. What names bytes of one
//! holds the span of them ([`Span`]) for as long as it does, so a chunk is
//! not unmapped under it: a structure's record ([`Structure`]), the top
//! levels built over it ([`Holds`]), every list that builds into it, copies
//! from or into it or binds a top level (until its reset); a range of the
//! pool, which its holders hold ([`Range`]). A build's span is taken when
//! its list is recorded, of the bytes [`plan`] says it writes; a copy's at
//! the call. Either is mapped by `crate::sparse::send` ahead of the
//! submission the list goes in, and a chunk with no holder is unmapped two
//! seconds later, behind every submission published by then. Not held: a
//! heap slot's view of a top level ([`view`]) keeps its buffer, not its
//! span (the title rewrites a slot before it traces a structure it freed).
//! Prebuilt structures' slabs stay whole, as in the port source.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{Interface, s};

use crate::host::{HostList, transition};
use crate::sparse::{Class, Span, Sparse};

/// `DARNER_HW_RT_HOST` unset or `inplace` (the default; `legacy` for the earlier side) with `DARNER_HW_RT=1`: the two detours of the
/// title's structure memory are to be placed (`apps/darner`), and with them
/// in place the builder's calls are answered here.
pub fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        // The default (unset or `inplace`); `legacy` asks for the earlier side. Since
        // 2026-12-07 (standstill at 2560x1440: the submitting thread 9.0 ms against 10.2,
        // frame 24.4 against 25.6); rebar keeps it the default so its fixes land here.
        // The old spellings `larp` and `own` are taken silently.
        // (The translator reads the same switch: its ray queries skip procedural
        // primitives with this side, `darner_shader::emit::hw_rt_ported_host`.)
        let asked = darner_shader::emit::hw_rt_ported_host();
        let set = std::env::var("DARNER_HW_RT_HOST").ok();
        let set = set.as_deref().map(str::trim);
        if set.is_some_and(|v| !["inplace", "legacy", "larp", "own"].contains(&v)) {
            tracing::warn!("DARNER_HW_RT_HOST={}: not inplace or legacy, in place is used", set.unwrap_or_default());
        }
        if set.is_some_and(|v| v == "inplace" || v == "larp") && !super::requested() {
            tracing::warn!("DARNER_HW_RT_HOST=inplace without DARNER_HW_RT=1: nothing changes");
        }
        asked && super::requested()
    })
}

/// `DARNER_HW_RT_INPLACE_CHECKS`, on unless `=0`, read once (not through
/// `DARNER_AB`: a call and its recording must take the same side). `=0`:
/// updates of whatever updatable structure of the level stands at the
/// destination, sizes checked at the call, refusals ending records at the
/// call (as before 2026-12-07).
fn checks() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("DARNER_HW_RT_INPLACE_CHECKS").is_none_or(|v| v.to_str().map_or(v != "0", |t| t.trim() != "0"))
    })
}

/// `DARNER_HW_RT_RESERVED=1` (off unless set so), read once: the blocks of
/// the title's structure memory and the positions' pool are reserved buffers
/// whose memory is mapped only where it is used (module comment), as the port
/// source keeps them. Off: they are made whole, as before.
fn reserved() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("DARNER_HW_RT_RESERVED").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!(
                block_chunk_kb = BLOCK_CHUNK >> 10,
                pool_chunk_kb = POOL_CHUNK >> 10,
                "DARNER_HW_RT_RESERVED=1: hardware ray tracing, in place: the title's structure memory and the positions' \
                 pool are reserved buffers, mapped in chunks where structures and copies lie, a chunk unused for 2 s \
                 unmapped (made whole where tiled resources are not had)"
            );
        }
        on
    })
}

/// A chunk of a block of the title's structure memory where it is a reserved
/// buffer: one tile (where the title's allocators put a structure in a block
/// is not known), as the port source has it.
const BLOCK_CHUNK: u64 = 64 << 10;

/// The positions' pool's chunk where it is a reserved buffer: its ranges are
/// taken first fit ([`Runs`]), so what is in use lies low, and a chunk of
/// several tiles is mapped in one go.
const POOL_CHUNK: u64 = 1 << 20;

/// The bytes a build recorded as `plan` writes at its destination, which the
/// span it holds of a reserved block covers ([`record_jobs`]); `None` for a
/// refused one. Pure, for testing.
fn span_bytes(plan: Plan) -> Option<u64> {
    match plan {
        Plan::Update(n) | Plan::Full(n, _) => Some(n),
        Plan::Refused(..) => None,
    }
}

// ---- the differences from `super`'s side, one switch each ----
//
// Lights (road lights, a car's number-plate light) flicker when the camera
// moves with this side and not with `super`'s (2026-12-07; hit-triangle
// positions and update parity ruled out by runs). The switches below take
// this side's remaining differences away one by one, so a drive with each
// tells which one it is. Each is read once (not through `DARNER_AB`: a call
// and its recording must take the same side); unset is the behaviour before
// them, and they are counted in the "bisect" line of the report.

/// The value of the environment variable `name`, trimmed; `None` unset or
/// empty.
fn setting(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

/// What a rehydrate does where a structure of its level stands at its
/// destination (`DARNER_HW_RT_INPLACE_REHYDRATE_OVER`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Over {
    /// `keep` (unset): built into the standing structure's range when that
    /// is large enough, so top levels built before it trace bytes rewritten
    /// under them.
    Keep,
    /// `beside`: built into a new range; the standing structure's range goes
    /// when its last holder lets it go (the top levels built while it stood,
    /// the lists that built or bound them), so those top levels trace it
    /// unchanged and those built after name the new one.
    Beside,
    /// `skip`: nothing recorded; the standing structure stays.
    Skip,
}

/// [`Over`] of a setting's value; `None` for a value it does not know.
fn over_of(v: Option<&str>) -> Option<Over> {
    match v {
        None | Some("keep") => Some(Over::Keep),
        Some("beside") => Some(Over::Beside),
        Some("skip") => Some(Over::Skip),
        Some(_) => None,
    }
}

fn over() -> Over {
    static V: OnceLock<Over> = OnceLock::new();
    *V.get_or_init(|| {
        let v = setting("DARNER_HW_RT_INPLACE_REHYDRATE_OVER");
        over_of(v.as_deref()).unwrap_or_else(|| {
            tracing::warn!(value = v.as_deref().unwrap_or_default(), "DARNER_HW_RT_INPLACE_REHYDRATE_OVER: not keep, beside or skip; keep is used");
            Over::Keep
        })
    })
}

/// What a compaction copy does (`DARNER_HW_RT_INPLACE_COMPACT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Compaction {
    /// Unset (or `1`): compacts to the size the card wrote ([`copied`]).
    On,
    /// `0`: a clone, of the source's whole size; refused as larger where the
    /// title gave a range of the compacted size it was told (most are).
    Clone,
    /// `full`: a clone, and the title is told every structure's whole size
    /// as its compacted size (the card writes none), so the range it gives
    /// the copy holds the clone. `super`'s side keeps whole structures too.
    Full,
}

/// [`Compaction`] of a setting's value; `None` for a value it does not know.
fn compaction_of(v: Option<&str>) -> Option<Compaction> {
    match v {
        None | Some("1") => Some(Compaction::On),
        Some("0") => Some(Compaction::Clone),
        Some("full") => Some(Compaction::Full),
        Some(_) => None,
    }
}

fn compacting() -> Compaction {
    static V: OnceLock<Compaction> = OnceLock::new();
    *V.get_or_init(|| {
        let v = setting("DARNER_HW_RT_INPLACE_COMPACT");
        compaction_of(v.as_deref()).unwrap_or_else(|| {
            tracing::warn!(value = v.as_deref().unwrap_or_default(), "DARNER_HW_RT_INPLACE_COMPACT: not 1, 0 or full; 1 is used");
            Compaction::On
        })
    })
}

/// `name` set to exactly `0` (trimmed).
fn zero(name: &str) -> bool {
    setting(name).is_some_and(|v| v == "0")
}

/// `name` set to exactly `1` (trimmed).
fn one(name: &str) -> bool {
    setting(name).is_some_and(|v| v == "1")
}

/// `DARNER_HW_RT_INPLACE_UPDATES=0`: no update (`PERFORM_UPDATE`) of either
/// level; each is recorded as a full build in place where that fits the range
/// the title gave, else refused (counted). Tests refits as the cause.
fn updates_off() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| zero("DARNER_HW_RT_INPLACE_UPDATES"))
}

/// `DARNER_HW_RT_INPLACE_TLAS_REBUILD=1`: top levels are always built in
/// full, never updated ([`updates_off`] for top levels alone).
fn tlas_rebuild() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| one("DARNER_HW_RT_INPLACE_TLAS_REBUILD"))
}

/// Whether an update of level `top` is made a full build by the switches
/// (`updates`: [`updates_off`], `tops`: [`tlas_rebuild`]). Pure, for testing.
fn no_refit(top: bool, updates: bool, tops: bool) -> bool {
    updates || (top && tops)
}

/// `DARNER_HW_RT_INPLACE_DECODE=cpu`: the console's packed indices (format
/// 53) and quantised positions (format 16) decoded on the CPU when the list
/// is recorded, by `super`'s decoders, into the list's upload memory, in
/// place of our card passes ([`DECODE`], [`POSITIONS`]); a geometry the CPU
/// cannot decode keeps the card pass (counted).
fn decode_cpu() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| {
        let v = setting("DARNER_HW_RT_INPLACE_DECODE");
        if v.as_deref().is_some_and(|v| v != "cpu" && v != "card") {
            tracing::warn!(value = v.as_deref().unwrap_or_default(), "DARNER_HW_RT_INPLACE_DECODE: not cpu or card; card is used");
        }
        v.as_deref() == Some("cpu")
    })
}

/// `DARNER_HW_RT_INPLACE_BARRIERS=full`: a global UAV barrier and a global
/// aliasing barrier before and after every structure build, update,
/// rehydrate and copy (and the instance pass), and before every trace bound
/// to a host top level ([`bind`]), in place of the barriers that name the
/// structures (larpcity 5b29228, ported in part).
fn full_barriers() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| {
        let v = setting("DARNER_HW_RT_INPLACE_BARRIERS");
        if v.as_deref().is_some_and(|v| v != "full" && v != "targeted") {
            tracing::warn!(value = v.as_deref().unwrap_or_default(), "DARNER_HW_RT_INPLACE_BARRIERS: not full or targeted; targeted is used");
        }
        v.as_deref() == Some("full")
    })
}

/// A global UAV barrier and a global aliasing barrier ([`full_barriers`]).
fn full() -> [D3D12_RESOURCE_BARRIER; 2] {
    let aliasing = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                pResourceBefore: std::mem::ManuallyDrop::new(None),
                pResourceAfter: std::mem::ManuallyDrop::new(None),
            }),
        },
    };
    [uav_barrier(), aliasing]
}

/// `DARNER_HW_RT_INPLACE_STALE=1`: counts the traces of a top level after a
/// bottom level it names was written again in place (an update, or a build
/// or rehydrate at the same card address) with no build or update of the top
/// level since, which DXR does not allow ([`stale`]). Costs a read of a top
/// level's instances at each of its builds and a look-up a named bottom level
/// at each trace bound.
fn stale_counted() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| one("DARNER_HW_RT_INPLACE_STALE"))
}

/// The switches above that are not at their defaults, for the log; empty
/// when none is.
fn bisect_set() -> Vec<String> {
    let mut set = Vec::new();
    if over() != Over::Keep {
        set.push(format!("REHYDRATE_OVER={}", if over() == Over::Beside { "beside" } else { "skip" }));
    }
    match compacting() {
        Compaction::On => {}
        Compaction::Clone => set.push("COMPACT=0".to_owned()),
        Compaction::Full => set.push("COMPACT=full".to_owned()),
    }
    if updates_off() {
        set.push("UPDATES=0".to_owned());
    }
    if tlas_rebuild() {
        set.push("TLAS_REBUILD=1".to_owned());
    }
    if decode_cpu() {
        set.push("DECODE=cpu".to_owned());
    }
    if full_barriers() {
        set.push("BARRIERS=full".to_owned());
    }
    if stale_counted() {
        set.push("STALE=1".to_owned());
    }
    set
}

/// Write generations: each structure mapped takes the next ([`Structure::generation`]).
static GENERATION: AtomicU64 = AtomicU64::new(1);

fn generation() -> u64 {
    GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// The bottom levels a top level's instances name, from their 64-byte
/// descriptions (`bytes`, the bottom level's address at +56): each once, in
/// address order, none for 0. Pure, for testing.
fn instance_names(bytes: &[u8]) -> Vec<u64> {
    let mut names: Vec<u64> = bytes
        .chunks_exact(64)
        .map(|d| u64::from_le_bytes([d[56], d[57], d[58], d[59], d[60], d[61], d[62], d[63]]))
        .filter(|&a| a != 0)
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// Of the bottom levels a top level named when it was built (`names`: the
/// name each is mapped at, its card address and its generation then), those
/// written again in place since (`now`: what is mapped at a name now, its
/// card address and generation; the same address with another generation),
/// and those no longer mapped. One mapped at another address (a rehydrate
/// beside it) is not written under the top level. Pure, for testing.
fn stale(names: &[(u64, u64, u64)], now: impl Fn(u64) -> Option<(u64, u64)>) -> (u64, u64) {
    names.iter().fold((0, 0), |(changed, ended), &(name, gpu, generation)| match now(name) {
        Some((g, n)) if g == gpu && n != generation => (changed + 1, ended),
        Some(_) => (changed, ended),
        None => (changed, ended + 1),
    })
}

/// Where a rehydrate's structure goes ([`Over`]): into the standing
/// structure's range, into a new range, or nowhere (skipped). `standing`:
/// the structure mapped at the destination, if any (its level, its size,
/// whether it lies in a range of ours); `top` and `need`: the rehydrate's
/// level and bytes. Pure, for testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Standing,
    New,
    Skip,
}

fn rehydrate_place(over: Over, standing: Option<(bool, u64, bool)>, top: bool, need: u64) -> Place {
    let over_one = standing.filter(|s| s.0 == top);
    match (over, over_one) {
        (Over::Skip, Some(_)) => Place::Skip,
        (Over::Keep, Some((_, size, true))) if size >= need => Place::Standing,
        _ => Place::New,
    }
}

/// Set once both memory detours are in place ([`memory_hooked`]).
static HOOKED: AtomicBool = AtomicBool::new(false);

/// `apps/darner` placed both detours of the title's structure memory (before
/// the title runs). Only then is anything answered here.
pub fn memory_hooked() {
    HOOKED.store(true, Ordering::Release);
    tracing::info!(
        "hardware ray tracing, in place (DARNER_HW_RT_HOST=inplace): the title's structure memory (a block, a free) is the layer's; \
         prebuild, build, rehydrate and copy are answered with host structures built in it"
    );
    let set = bisect_set();
    if !set.is_empty() {
        tracing::info!(set = set.join(" "), "hardware ray tracing, in place: switches DARNER_HW_RT_INPLACE_* that differ from the default");
    }
    // (read here, so that its line is said at the start)
    let _ = reserved();
}

/// Whether the builder's calls are answered here: asked, the detours placed,
/// and the manager made (tier 1.1). Without it `super`'s own path answers.
pub(crate) fn on() -> bool {
    wanted() && HOOKED.load(Ordering::Acquire) && super::manager().is_some()
}

/// Asked for, but the detours were not placed: the earlier side must not
/// answer instead, since the translator emitted every ray query to skip
/// procedural primitives ([`darner_shader::emit::hw_rt_ported_host`]) and
/// that side builds boxes. [`super::manager`] is then `None`: no structure
/// is built and every dispatch with a ray query is dropped, said once.
pub(crate) fn refused() -> bool {
    if !wanted() || HOOKED.load(Ordering::Acquire) {
        return false;
    }
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        tracing::error!(
            "hardware ray tracing is off for this run: the in-place host side's memory detours were not placed, \
             and the translated ray queries skip procedural primitives (DARNER_HW_RT_HOST=legacy for the legacy side)"
        );
    });
    true
}

/// [`on`], without making the manager: whether anything here may have been
/// made.
fn made() -> bool {
    wanted() && HOOKED.load(Ordering::Acquire)
}

/// A D3D12 object carried into work that runs on another thread (a list's
/// external work, its submission steps).
struct Carried<T>(T);
// SAFETY: D3D12 objects are free-threaded.
unsafe impl<T> Send for Carried<T> {}
// SAFETY: as above.
unsafe impl<T> Sync for Carried<T> {}

/// Heap slots that view the top level at `dest` show it from when `l` is
/// submitted (its first build or copy there is recorded on it): those that
/// name it at `dest`, and those that name it at window B where `dest` lies in
/// window A ([`windows`]).
fn show_from(l: &HostList, dest: u64, resource: ID3D12Resource) {
    let kept = Carried(resource);
    let moved = a_to_b(dest, windows());
    l.at_submit(move || {
        for name in std::iter::once(dest).chain(moved) {
            crate::descriptor::refresh_tlas_views(name, dest, &kept.0);
        }
    });
}

/// Reads a `T` of title memory at `at`; None if it is not readable.
fn read<T: Copy + Default>(at: u64) -> Option<T> {
    if at == 0 {
        return None;
    }
    let mut v = T::default();
    // SAFETY: `v` is plain data of that many bytes.
    let bytes = unsafe { std::slice::from_raw_parts_mut((&raw mut v).cast::<u8>(), size_of::<T>()) };
    crate::host::read_into(at as *const u8, bytes).then_some(v)
}

// ---- the title's structure arena ----

/// The title's global that holds its ray-tracing structure arena
/// (`g_mem_bvh_arena_q`, an allocator object or null), in the image (0: not
/// known for this build).
static ARENA: AtomicUsize = AtomicUsize::new(0);

/// The title's allocation-failure counts of structure memory
/// (`g_mem_bvh_alloc_fail_count_q`, two qwords), in the image (0: not known).
static FAILURES: AtomicUsize = AtomicUsize::new(0);

/// The addresses of the title's `g_mem_bvh_arena_q` and
/// `g_mem_bvh_alloc_fail_count_q`.
pub fn arena_at(global: usize, failures: Option<usize>) {
    ARENA.store(global, Ordering::Release);
    FAILURES.store(failures.unwrap_or(0), Ordering::Release);
}

/// The title's arena object and its vtable entry at `slot`; `None` without
/// one (not known for this build, none made yet, or after the device's end).
fn arena_entry(slot: u64) -> Option<(u64, u64)> {
    let global = ARENA.load(Ordering::Acquire) as u64;
    let arena = read::<u64>(global).filter(|&a| a != 0)?;
    let entry = read::<u64>(read::<u64>(arena)? + slot).filter(|&f| f != 0)?;
    Some((arena, entry))
}

/// The size of the range the title's structure arena handed out at `at` (on
/// its 256 bytes), 0 for an address it did not hand out or without an arena.
/// By the allocator's own size entry (its vtable's +0x48, (this, address)),
/// which takes a lock of the title's: call it with no lock of this module
/// held.
fn handed_out(at: u64) -> u64 {
    let Some((arena, entry)) = arena_entry(0x48) else { return 0 };
    // SAFETY: the title's allocator's size entry, called as the title calls it.
    let size: extern "system" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(entry as usize) };
    size(arena, at)
}

/// Whether `at` lies in the title's structure arena's block (its vtable's
/// +0xC0, (this, address), what `xmem_free_bvh` asks); false without an
/// arena. A title lock, as [`handed_out`].
fn in_arena(at: u64) -> bool {
    let Some((arena, entry)) = arena_entry(0xC0) else { return false };
    // SAFETY: the title's allocator's owns entry, called as `xmem_free_bvh` calls it.
    let owns: extern "system" fn(u64, u64) -> u8 = unsafe { std::mem::transmute(entry as usize) };
    owns(arena, at) != 0
}

/// The title's count of failed allocations of structure memory since its
/// start (the larger of its two qwords); `None` where not known.
fn alloc_failures() -> Option<u64> {
    let at = FAILURES.load(Ordering::Acquire) as u64;
    if at == 0 {
        return None;
    }
    Some(read::<u64>(at)?.max(read::<u64>(at + 8)?))
}

// ---- the title's stream windows ----
//
// The title's pager hands streamed resources addresses in window A (the
// CPU's) and gives the card the same bytes at window B (the GPU's): where it
// makes a buffer object or sets a root view it moves an address that lies in
// A to B (`apps/darner` `pieces`, `a_to_b`). Larp replaces the pager with one
// arena published as both windows, so the move is none there, and keeps the
// structure buffers out of it (`meets_window`). With the title's own pager
// (`DARNER_STREAM_ARENA` off) the windows are two reservations of 24 GiB each
// that cover the card addresses the driver hands out, so a structure buffer
// cannot be kept out of them: a structure named by a card address in A is
// built and copied at that name, but the title's views of it and its
// instances name it at B. Those names are moved back here ([`named`], the
// instance table's [`moved`] entries).

/// The title's globals that hold its stream windows (A's base, their size,
/// B's base), in the image; 0: not known for this build.
static WINDOWS: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];

/// The addresses of the title's `g_mem_pager_window_A`, its size and
/// `g_mem_pager_window_B`.
pub fn windows_at(a: usize, size: usize, b: usize) {
    for (at, v) in WINDOWS.iter().zip([a, size, b]) {
        at.store(v, Ordering::Release);
    }
}

/// The title's stream windows now (A's base, their size, B's base); `None`
/// where not known, before the pager's init, or with one window for both.
fn windows() -> Option<(u64, u64, u64)> {
    let [a, size, b] = [0, 1, 2].map(|i| WINDOWS[i].load(Ordering::Acquire) as u64);
    if a == 0 || size == 0 || b == 0 {
        return None;
    }
    let w = (read::<u64>(a)?, read::<u64>(size)?, read::<u64>(b)?);
    (w.0 != 0 && w.1 != 0 && w.2 != 0 && w.0 != w.2).then_some(w)
}

/// `x` moved from window B to window A where it lies in B (`w`: A's base,
/// the size, B's base), as the title's name for an address of A it moved.
fn b_to_a(x: u64, w: Option<(u64, u64, u64)>) -> Option<u64> {
    let (a, size, b) = w?;
    (x >= b && x - b < size).then(|| x - b + a)
}

/// `x` moved from window A to window B where it lies in A: the name the
/// title gives the card for it.
fn a_to_b(x: u64, w: Option<(u64, u64, u64)>) -> Option<u64> {
    let (a, size, b) = w?;
    (x >= a && x - a < size).then(|| x - a + b)
}

/// The entry of `m` that the title's name `title` names, by `ok`: the one
/// mapped at `title`, else, where `title` lies in window B, the one at the
/// address of A the title moved there (`w`), with the key it is mapped at
/// and whether it was found moved. Pure, for testing.
fn named<'a, S>(
    m: &'a BTreeMap<u64, S>,
    title: u64,
    w: Option<(u64, u64, u64)>,
    ok: impl Fn(&S) -> bool,
) -> Option<(u64, &'a S, bool)> {
    if let Some(s) = m.get(&title).filter(|s| ok(s)) {
        return Some((title, s, false));
    }
    let at = b_to_a(title, w)?;
    m.get(&at).filter(|s| ok(s)).map(|s| (at, s, true))
}

/// The instance table `table` (name, card address pairs in the order of the
/// names) and its `offsets` (one an entry) with an entry more for each name
/// in window A: its name in window B, which the title's instances give it
/// (`w`), where no entry has that name already; in the order of the names
/// again. Pure, for testing.
fn moved(table: &mut Vec<u64>, offsets: &mut Vec<u32>, w: Option<(u64, u64, u64)>) {
    let n = offsets.len().min(table.len() / 2);
    let names: BTreeSet<u64> = (0..n).map(|i| table[2 * i]).collect();
    let more: Vec<(u64, u64, u32)> = (0..n)
        .filter_map(|i| a_to_b(table[2 * i], w).map(|b| (b, table[2 * i + 1], offsets[i])))
        .filter(|(b, ..)| !names.contains(b))
        .collect();
    if more.is_empty() {
        return;
    }
    let mut all: Vec<(u64, u64, u32)> = (0..n).map(|i| (table[2 * i], table[2 * i + 1], offsets[i])).chain(more).collect();
    all.sort_unstable_by_key(|e| e.0);
    *table = all.iter().flat_map(|e| [e.0, e.1]).collect();
    *offsets = all.iter().map(|e| e.2).collect();
}

// ---- counts ----

const C_BUILDS: usize = 0;
const C_UPDATES: usize = 1;
const C_REHYDRATES: usize = 2;
const C_COPIES: usize = 3;
const C_UPDATE_WITHOUT: usize = 4;
const C_TOPS: usize = 5;
const C_FREED: usize = 6;
const C_FREED_OTHER: usize = 7;
const C_COPY_WITHOUT: usize = 8;
const C_NO_MEMORY: usize = 9;
const C_NO_LIST: usize = 10;
const C_IN_PLACE: usize = 11;
const C_CALL_BUILDS: usize = 12;
const C_CALL_REHYDRATES: usize = 13;
const C_CALL_COPIES: usize = 14;
const C_COPY_OTHER_MODE: usize = 15;
/// The title's asks for a compacted size, answered, not answered (no copy of
/// the destination), of another type.
const C_POST_ASKED: usize = 16;
const C_POST_GIVEN: usize = 17;
const C_POST_NO_COPY: usize = 18;
const C_POST_OTHER_TYPE: usize = 19;
/// Geometry transforms put in upload memory.
const C_TRANSFORMS: usize = 20;
/// Prebuilds answered with the host's sizes (bottom, top); with a stream
/// description (not read).
const C_PREBUILD_BOTTOM: usize = 21;
const C_PREBUILD_TOP: usize = 22;
const C_PREBUILD_STREAM: usize = 23;
/// Prebuilt structures ended with their streamed memory; of them without a
/// slab range (none expected); rehydrates where a structure stood.
const C_ENDED_WITH_MEMORY: usize = 24;
const C_ENDED_UNLEASED: usize = 25;
const C_REHYDRATE_OVER: usize = 26;
const C_SLABS_MADE: usize = 27;
const C_SLABS_RELEASED: usize = 28;
/// Blocks of the title's structure memory made, released; made by the
/// title's function (no buffer); builds or copies refused as larger than the
/// range the title gave, or in no range of ours; frees of an address that is
/// neither; buffers set aside for meeting streamed memory's range.
const C_BLOCKS_MADE: usize = 29;
const C_BLOCKS_RELEASED: usize = 30;
const C_BLOCKS_TITLE: usize = 31;
const C_LARGER: usize = 32;
const C_UNPLACED: usize = 33;
const C_FREED_NEITHER: usize = 34;
const C_ASIDE: usize = 35;
/// A build's scratch: none named; not memory the card owns (ours given in
/// its place: Larp refuses the build); short; not on 256 bytes.
const C_SCRATCH_NONE: usize = 36;
const C_SCRATCH_OWN: usize = 37;
const C_SCRATCH_SHORT: usize = 38;
const C_SCRATCH_UNALIGNED: usize = 39;
/// Structure views bound to a host top level, to the empty one.
const C_BOUND_HOST: usize = 40;
const C_BOUND_EMPTY: usize = 41;
/// Ours: index buffers clamped on the card, vertex buffers sanitised.
const C_CLAMPED: usize = 42;
const C_SANITISED: usize = 43;
/// Compaction copies, the bytes before and after; compaction copies of a
/// structure built without `ALLOW_COMPACTION`, of one whose compacted size
/// the card had not written (both made clones); updates whose compacted
/// size is not their build's; compacted sizes asked of a structure built
/// without `ALLOW_COMPACTION`, asked where the call's post-build buffer could
/// not be made (not answered).
const C_COMPACTED: usize = 44;
const C_COMPACTED_FROM: usize = 45;
const C_COMPACTED_TO: usize = 46;
const C_COMPACT_UNFLAGGED: usize = 47;
const C_COMPACT_UNREAD: usize = 48;
const C_UPDATE_RESIZED: usize = 49;
const C_POST_UNFLAGGED: usize = 50;
const C_POST_NO_BUFFER: usize = 51;
/// Packed index buffers decoded on the card; quantised position buffers
/// decoded, their vertices.
const C_DECODED: usize = 52;
const C_POSITIONS: usize = 53;
const C_POSITION_VERTICES: usize = 54;
/// Builds refused, by [`Refusal`]; then prebuilds answered 0, by the same.
/// Structure views: bound through the window move ([`named`]; also counted
/// as bound to a host top level); bound empty by why: no name, a name that
/// is mapped to no top level, a heap slot's top level whose first build is
/// not submitted yet. Copies refused as larger than the range the title gave
/// (of [`C_LARGER`]). Compacted sizes the title copied out of an answered
/// slot, answered after the list ran ([`size_copied`]).
const C_BOUND_MOVED: usize = 55;
const C_BOUND_NONE: usize = 56;
const C_BOUND_UNMAPPED: usize = 57;
const C_BOUND_UNSHOWN: usize = 58;
const C_LARGER_COPY: usize = 59;
const C_POST_COPIED: usize = 60;
/// Updates ([`plan`]) made full builds as the structure there does not match
/// them ([`Shape`]), refused so (the full build larger than the range the
/// title gave), refused as their source is another structure.
const C_MISMATCH_FULL: usize = 61;
const C_MISMATCH_REFUSED: usize = 62;
const C_SOURCE_ELSEWHERE: usize = 63;
/// The bisect switches' counts: rehydrates over a structure built beside it,
/// skipped; compaction copies made clones by the switch, of them refused as
/// larger; compacted sizes the title was told as the whole size; updates made
/// full builds by the switches, refused so, of the full builds those given
/// our scratch where the title's was short; packed index and quantised
/// position buffers decoded on the CPU, geometries the CPU could not decode
/// (the card pass then); global barriers before traces; traces of a top level
/// after a bottom level it names was written again in place, the bottom
/// levels so seen, named ones no longer mapped.
const C_OVER_BESIDE: usize = 64;
const C_OVER_SKIPPED: usize = 65;
const C_CLONED: usize = 66;
const C_CLONED_LARGER: usize = 67;
const C_SIZES_WHOLE: usize = 68;
const C_REFIT_FULL: usize = 69;
const C_REFIT_REFUSED: usize = 70;
const C_REFIT_OWN_SCRATCH: usize = 71;
const C_CPU_INDICES: usize = 72;
const C_CPU_POSITIONS: usize = 73;
const C_CPU_FAILED: usize = 74;
const C_TRACE_BARRIERS: usize = 75;
const C_STALE_TRACES: usize = 76;
const C_STALE_NAMES: usize = 77;
const C_STALE_ENDED: usize = 78;
/// Build calls recorded with a top level after a bottom level, built with no
/// barrier between them (but with `DARNER_HW_RT_INPLACE_BARRIERS=full`).
const C_MIXED: usize = 79;
const C_REFUSED: usize = 80;
const C_PREBUILD_ZERO: usize = C_REFUSED + Refusal::ALL.len();
const C_COUNT: usize = C_PREBUILD_ZERO + Refusal::ALL.len();
static C: [AtomicU64; C_COUNT] = [const { AtomicU64::new(0) }; C_COUNT];

fn add(i: usize, n: u64) {
    C[i].fetch_add(n, Ordering::Relaxed);
}

fn got(i: usize) -> u64 {
    C[i].load(Ordering::Relaxed)
}

/// Bytes of the layer's own scratch (a rehydrate call's builds) of one call,
/// the most.
static SCRATCH_MOST: AtomicU64 = AtomicU64::new(0);

/// Why a structure gets no host structure. Those [`header`] and [`describe`]
/// find are of the description alone, and the prebuild answers 0 for them;
/// the others only a build's buffers show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    VertexFormat,
    IndexFormat,
    /// A stride that is not a multiple of the vertex format's component, or
    /// a buffer's host address that is not on its element's size.
    Alignment,
    /// A vertex, index or instance buffer with no host copy.
    NoCopy,
    Procedural,
    /// Descriptions through an array of pointers.
    Layout,
    /// A description that cannot be read.
    Unreadable,
    /// Vertex format 16 whose header is not readable title memory.
    Header,
}

impl Refusal {
    const ALL: [Refusal; 8] = [
        Refusal::VertexFormat,
        Refusal::IndexFormat,
        Refusal::Alignment,
        Refusal::NoCopy,
        Refusal::Procedural,
        Refusal::Layout,
        Refusal::Unreadable,
        Refusal::Header,
    ];

    fn name(self) -> &'static str {
        match self {
            Refusal::VertexFormat => "vertex format",
            Refusal::IndexFormat => "index format",
            Refusal::Alignment => "alignment",
            Refusal::NoCopy => "no host copy",
            Refusal::Procedural => "procedural",
            Refusal::Layout => "array of pointers",
            Refusal::Unreadable => "unreadable",
            Refusal::Header => "format 16 header",
        }
    }

    fn index(self) -> usize {
        Refusal::ALL.iter().position(|r| *r == self).unwrap_or(0)
    }

    /// A build refused.
    fn count(self) {
        add(C_REFUSED + self.index(), 1);
    }

    /// A prebuild answered 0.
    fn zero(self) {
        add(C_PREBUILD_ZERO + self.index(), 1);
    }
}

// ---- the map ----

/// The layer's record of a host structure, by its name in [`MAP`].
struct Structure {
    /// The buffer it lies in: the [`Block`] its name lies in, or its
    /// [`Slab`]'s ([`lease`](Structure::lease)).
    resource: ID3D12Resource,
    /// Its card address: its name for one the title allocates, its range's
    /// for a prebuilt one.
    gpu: u64,
    /// The host's size of it.
    size: u64,
    /// Its range of a [`Slab`]: a prebuilt structure's. `None`: one the title
    /// allocates.
    lease: Option<Arc<Lease>>,
    /// One the title allocates in a reserved [`Block`] ([`reserved`]): the
    /// span of its bytes, held by the record, the top levels built over it
    /// ([`Holds`]) and every list that names it. `None` in a slab or a block
    /// made whole.
    span: Option<Arc<Span>>,
    top: bool,
    /// Built with `ALLOW_UPDATE`.
    updatable: bool,
    /// A top level: the bottom levels alive when it was built.
    holds: Option<Arc<Holds>>,
    /// A bottom level's copy of its positions, a top level's instance array
    /// (none for a bottom level whose copy was refused, or with no triangles,
    /// or without a pool).
    range: Option<Arc<Range>>,
    /// A top level: the copies of the bottom levels alive when it was built.
    ranges: Option<Arc<Vec<Arc<Range>>>>,
    /// Built with `ALLOW_COMPACTION` (a clone keeps the flag; a compacted
    /// structure is not compacted again).
    compactable: bool,
    /// Where the card writes the compacted size of the full build it stands
    /// on (a [`PostBuild`] and its qword), kept through its updates: the size
    /// the title is given (only a full build asks) and sizes a compaction
    /// copy's destination from.
    compacted: Option<(Arc<PostBuild>, u32)>,
    /// An updated structure: where the card writes its newest update's
    /// compacted size.
    updated: Option<(Arc<PostBuild>, u32)>,
    /// What an update of it must match: its full build's (kept through its
    /// updates; a copy's is its source's).
    shape: Arc<Shape>,
    /// Its write's [`generation`]: a new one at every build, update,
    /// rehydrate or copy mapped ([`stale`]).
    generation: u64,
    /// A top level, with `DARNER_HW_RT_INPLACE_STALE=1`: the bottom levels
    /// its instances named at its newest build or update (the name each is
    /// mapped at, its card address, its generation).
    names: Option<Arc<Vec<(u64, u64, u64)>>>,
}

/// What DXR asks an update (`PERFORM_UPDATE`) to share with the build it
/// updates: the build flags (the update bit and `ALLOW_COMPACTION` left out,
/// as `super`'s refit compares them), a key a geometry, and a top level's
/// instance count, which an update may not exceed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Shape {
    flags: u32,
    geometries: Vec<GeomKey>,
    instances: u32,
}

/// A geometry as an update must keep it: its type and flags, the formats and
/// counts the host builds it from, whether it has a transform, and the
/// title's index buffer (0 without one: `super`'s `GeomKey` keys the topology
/// so, as the host's copy of the indices moves at every build).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct GeomKey {
    kind: i32,
    flags: i32,
    index_format: i32,
    index_count: u32,
    vertex_format: i32,
    vertex_count: u32,
    transform: bool,
    index_buffer: u64,
}

impl Shape {
    /// The shape of a build with the title's `flags`.
    fn of(flags: u32, geometries: Vec<GeomKey>, instances: u32) -> Shape {
        Shape { flags: flags & !(0x20 | ALLOW_COMPACTION), geometries, instances }
    }

    /// Whether a structure of this shape can be updated with inputs of shape
    /// `asked`.
    fn takes(&self, asked: &Shape) -> bool {
        self.flags == asked.flags && self.geometries == asked.geometries && asked.instances <= self.instances
    }
}

/// What stands at a destination when a build is recorded, for [`plan`].
#[derive(Clone, Copy)]
struct Standing<'a> {
    top: bool,
    updatable: bool,
    size: u64,
    shape: &'a Shape,
}

/// Why a build asked as an update is a full build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Full {
    /// No updatable structure of the level stands there.
    Without,
    /// The one there was built from other inputs ([`Shape::takes`]).
    Mismatch,
}

/// Why a build is refused when it is recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refused {
    /// What it writes is larger than the range the title gave it.
    Larger,
    /// An update made a full build for [`Full::Mismatch`], larger so.
    Mismatch,
    /// An update whose source is another structure than its destination.
    SourceElsewhere,
}

/// What a build of the title's becomes when it is recorded ([`plan`]), with
/// the bytes it writes at its destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plan {
    /// An update in place of the structure there.
    Update(u64),
    /// A full build; why, where the title asked an update.
    Full(u64, Option<Full>),
    Refused(Refused, u64),
}

/// What a build of level `top` (`update`: asked as an update, of a source
/// elsewhere or not; `shape` its inputs') becomes where `standing` stands,
/// its full build writing `full` bytes and the title having given it `range`
/// bytes (`None`: a range of ours, a rehydrate's). `checks` off
/// ([`checks`]): an update of any updatable structure of the level there, no
/// size checked. Pure, for testing.
#[allow(clippy::too_many_arguments)]
fn plan(
    checks: bool,
    top: bool,
    update: bool,
    shape: &Shape,
    source_elsewhere: bool,
    standing: Option<Standing<'_>>,
    full: u64,
    range: Option<u64>,
) -> Plan {
    let fits = |writes: u64| !checks || range.is_none_or(|r| writes <= r);
    let built = |why: Option<Full>| {
        if fits(full) {
            Plan::Full(full, why)
        } else if why == Some(Full::Mismatch) {
            Plan::Refused(Refused::Mismatch, full)
        } else {
            Plan::Refused(Refused::Larger, full)
        }
    };
    if !update {
        return built(None);
    }
    if checks && source_elsewhere {
        return Plan::Refused(Refused::SourceElsewhere, full);
    }
    let Some(s) = standing.filter(|s| s.top == top && s.updatable) else {
        return built(Some(Full::Without));
    };
    if !checks {
        return Plan::Update(s.size);
    }
    if !s.shape.takes(shape) {
        return built(Some(Full::Mismatch));
    }
    if fits(s.size) { Plan::Update(s.size) } else { Plan::Refused(Refused::Larger, s.size) }
}

impl Structure {
    /// The qword of `slot` as the card wrote it; 0 until then (volatile:
    /// written behind the CPU's back).
    fn qword(slot: &(Arc<PostBuild>, u32)) -> u64 {
        // SAFETY: the mapping of a buffer of at least `slot + 1` qwords, alive
        // while `post` is; the card writes it whole.
        unsafe { std::ptr::read_volatile(slot.0.data.cast::<u64>().add(slot.1 as usize)) }
    }

    /// The size a compaction copy recorded now compacts it to, if the card
    /// has written it: not 0 and no more than the structure. The copy reads
    /// the structure as its newest update left it: that update's compacted
    /// size once the card has run the update, else its full build's. The
    /// title compacts two fills after the build and updates the structure
    /// every fill in between, so the copy is recorded before the card has run
    /// the last update; the build's size is written whenever the title has
    /// read it. An update's size, written, that is larger than the range the
    /// title gave refuses the copy, counted ([`placed`]); whether updates
    /// change it at all is counted ([`Structure::resized`]).
    fn compacted_size(&self) -> Option<u64> {
        let n = [&self.updated, &self.compacted].into_iter().flatten().map(Self::qword).find(|&n| n != 0)?;
        (n <= self.size).then_some(n)
    }

    /// Its newest update's compacted size, written, is not its full build's.
    fn resized(&self) -> bool {
        let written = |slot: &Option<(Arc<PostBuild>, u32)>| slot.as_ref().map(Self::qword).filter(|&n| n != 0);
        matches!((written(&self.updated), written(&self.compacted)), (Some(update), Some(build)) if update != build)
    }
}

/// A buffer the host builds of one call write their compacted sizes into
/// (D3D12 post-build information), a qword a structure built with
/// `ALLOW_COMPACTION`: mapped, zero until the card has written it. Held by
/// the structures whose sizes it has (read at a compaction copy) and by the
/// list that writes it.
struct PostBuild {
    resource: ID3D12Resource,
    data: *mut u8,
}

// SAFETY: D3D12 objects are free-threaded; `data` is a persistent mapping only read.
unsafe impl Send for PostBuild {}
// SAFETY: as above.
unsafe impl Sync for PostBuild {}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Structure {}

/// The host structures by name, in address order: a card address in a
/// [`Block`] for one the title allocates, a title address of streamed memory
/// for a prebuilt one (the two never meet: [`structure_buffer`]).
/// A reader-writer lock: the lookups that only read the map share it
/// ([`map_read`]; ported from larp (larpcity), commit da4376e).
static MAP: std::sync::RwLock<Option<BTreeMap<u64, Structure>>> = std::sync::RwLock::new(None);

fn map() -> std::sync::RwLockWriteGuard<'static, Option<BTreeMap<u64, Structure>>> {
    MAP.write().unwrap_or_else(|e| e.into_inner())
}

#[inline]
fn map_read() -> std::sync::RwLockReadGuard<'static, Option<BTreeMap<u64, Structure>>> {
    MAP.read().unwrap_or_else(|e| e.into_inner())
}

/// Changes of what a top level's instance pass reads of the bottom levels in
/// [`MAP`], counted under the map's lock: [`live`] makes its table again only
/// after one.
static BOTTOMS: AtomicU64 = AtomicU64::new(1);

/// What the instance pass reads of a bottom level, with the chunks of its
/// span (what a top level built over it holds of its memory; `None` without
/// [`reserved`]); `None` for a top level.
#[allow(clippy::type_complexity)]
fn bottom(s: &Structure) -> Option<(u64, usize, usize, Option<(u64, u32, u32)>)> {
    (!s.top).then(|| {
        (
            s.gpu,
            s.resource.as_raw() as usize,
            s.range.as_ref().map_or(0, |r| Arc::as_ptr(r) as usize),
            s.span.as_ref().map(|p| p.chunks()),
        )
    })
}

/// Maps `s` at `at`.
fn put(m: &mut BTreeMap<u64, Structure>, at: u64, s: Structure) {
    let new = bottom(&s);
    let old = m.insert(at, s);
    if new != old.as_ref().and_then(bottom) {
        BOTTOMS.fetch_add(1, Ordering::Relaxed);
    }
}

/// Takes the structure mapped at `at` out.
fn gone(m: &mut BTreeMap<u64, Structure>, at: u64) -> Option<Structure> {
    let old = m.remove(&at);
    if old.as_ref().is_some_and(|s| !s.top) {
        BOTTOMS.fetch_add(1, Ordering::Relaxed);
    }
    old
}

/// Appends bottom-level entries and their optional holds. The table and
/// offsets have one item per bottom level; the lease list and the ranges
/// contain only present values (ported from larp (larpcity), commit 33d3e0e,
/// without its spans, which this tree has not).
#[allow(clippy::type_complexity)]
fn live_parts<'a, I, B, L, R>(items: I, count: usize) -> (Vec<u64>, Vec<u32>, Vec<B>, Vec<L>, Vec<R>)
where
    I: IntoIterator<Item = (bool, u64, u64, u32, &'a B, Option<&'a L>, Option<&'a R>)>,
    B: Clone + 'a,
    L: Clone + 'a,
    R: Clone + 'a,
{
    let mut table = Vec::with_capacity(count * 2);
    let mut offsets = Vec::with_capacity(count);
    let mut buffers = Vec::with_capacity(count);
    let mut leases = Vec::with_capacity(count);
    let mut ranges = Vec::with_capacity(count);
    for (top, address, gpu, offset, buffer, lease, range) in items {
        if top {
            continue;
        }
        table.extend_from_slice(&[address, gpu]);
        offsets.push(offset);
        buffers.push(buffer.clone());
        if let Some(lease) = lease {
            leases.push(lease.clone());
        }
        if let Some(range) = range {
            ranges.push(range.clone());
        }
    }
    (table, offsets, buffers, leases, ranges)
}

/// The bottom levels alive, as a top level's instance pass reads them: the
/// table of (name, card address) in the order of the names, beside each
/// entry the pool offset of its copy, what a top level built from the table
/// holds ([`Holds`]), and the copies' ranges.
struct Live {
    table: Vec<u64>,
    offsets: Vec<u32>,
    holds: Arc<Holds>,
    ranges: Arc<Vec<Arc<Range>>>,
}

/// [`Live`]s made, for the report.
static TABLES: AtomicU64 = AtomicU64::new(0);

/// The last [`Live`] made and the count of [`BOTTOMS`] it was made at.
static LIVE: Mutex<Option<(u64, Arc<Live>)>> = Mutex::new(None);

/// The bottom levels alive now ([`Live`]): the one made last while no bottom
/// level changed since, else made here.
fn live() -> Arc<Live> {
    let mut kept = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let (at, table, offsets, mut buffers, leases, ranges) = {
        let m = map_read();
        let at = BOTTOMS.load(Ordering::Relaxed);
        if let Some((made_at, live)) = kept.as_ref()
            && *made_at == at
        {
            return live.clone();
        }
        // The arrays straight from the map, with no list of clones between
        // (ported from larp (larpcity), commit 33d3e0e).
        let count = m.as_ref().map_or(0, |m| m.values().filter(|s| !s.top).count());
        let items = m.as_ref().into_iter().flat_map(|m| m.iter()).map(|(&address, s)| {
            (
                s.top,
                address,
                s.gpu,
                s.range.as_ref().map_or(NONE, |r| r.at as u32),
                &s.resource,
                s.lease.as_ref(),
                s.range.as_ref(),
            )
        });
        let (table, offsets, buffers, leases, ranges) = live_parts(items, count);
        // (the spans of the bottom levels in reserved blocks: none without [`reserved`])
        let spans: Vec<Arc<Span>> = if reserved() {
            m.as_ref().into_iter().flat_map(|m| m.values()).filter(|s| !s.top).filter_map(|s| s.span.clone()).collect()
        } else {
            Vec::new()
        };
        (at, table, offsets, buffers, leases, (ranges, spans))
    };
    let (ranges, spans) = ranges;
    // (the names the title's instances give bottom levels in window A)
    let (mut table, mut offsets) = (table, offsets);
    moved(&mut table, &mut offsets, windows());
    // (in the order of the title addresses: the map's)
    buffers.sort_unstable_by_key(|r| r.as_raw() as usize);
    buffers.dedup_by_key(|r| r.as_raw() as usize);
    let live = Arc::new(Live {
        table,
        offsets,
        ranges: Arc::new(ranges),
        holds: Arc::new(Holds { _buffers: buffers, _leases: leases, _spans: spans }),
    });
    TABLES.fetch_add(1, Ordering::Relaxed);
    *kept = Some((at, live.clone()));
    live
}

/// What a top level holds of the bottom levels alive when it was built: the
/// buffers they lie in, each once (the arena's [`Block`], the [`Slab`]s), and
/// the prebuilt ones' ranges ([`Lease`]), so that no buffer a top level's
/// instances may name is released and no slab range is another structure's
/// while the top level stands or a list that built or used it is not reset;
/// with [`reserved`], the spans of the others' bytes in reserved blocks too,
/// so that no chunk of a bottom level's memory is unmapped meanwhile.
struct Holds {
    _buffers: Vec<ID3D12Resource>,
    _leases: Vec<Arc<Lease>>,
    _spans: Vec<Arc<Span>>,
}

/// `list` keeps the span of a structure's bytes (if it has one) until it is
/// reset: once.
fn keep_span(list: &HostList, span: &Option<Arc<Span>>) {
    if let Some(span) = span
        && list.first_use(Arc::as_ptr(span) as usize)
    {
        list.hold(Box::new(span.clone()));
    }
}
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Holds {}
// SAFETY: as above.
unsafe impl Sync for Holds {}

/// The record at `at` ends, as the title gives the memory there back
/// (counted: a structure was there, or none was).
fn end_at(at: u64) {
    let gone = map().as_mut().and_then(|m| gone(m, at));
    add(if gone.is_some() { C_FREED } else { C_FREED_OTHER }, 1);
    ended(at, gone);
}

/// The structure at `at`, taken out of the map, ends: heap slots show it no
/// more once written again. Dropped here, with no lock of this module held:
/// its buffer, and its range of a [`Slab`], live on while a top level, a list
/// or a heap slot holds them.
fn ended(at: u64, gone: Option<Structure>) {
    shown().remove(&at);
    drop(gone);
}

/// The streaming allocator takes back `ranges` of its arena (through
/// [`super::title_memory_freed_many`]): the prebuilt structures named in them
/// end. A structure the title allocates is named by a card address, which
/// never lies in streamed memory's range ([`structure_buffer`]).
pub(crate) fn released(ranges: &[(u64, u64)]) {
    if !made() {
        return;
    }
    let ended_here: Vec<(u64, Structure)> = {
        let mut m = map();
        let Some(m) = m.as_mut() else { return };
        let mut names = Vec::new();
        for &(at, len) in ranges {
            names.extend(m.range(at..at.saturating_add(len)).map(|(&a, _)| a));
        }
        names.into_iter().filter_map(|a| gone(m, a).map(|s| (a, s))).collect()
    };
    for (name, s) in ended_here {
        add(C_ENDED_WITH_MEMORY, 1);
        if s.lease.is_none() {
            add(C_ENDED_UNLEASED, 1);
        }
        ended(name, Some(s));
    }
}

/// The top levels whose first build has been submitted: heap slots show
/// them ([`view`]); before it they show the empty top level.
static SHOWN: Mutex<BTreeSet<u64>> = Mutex::new(BTreeSet::new());

fn shown() -> std::sync::MutexGuard<'static, BTreeSet<u64>> {
    SHOWN.lock().unwrap_or_else(|e| e.into_inner())
}

/// The host GPU address of the top level a structure view names, for a
/// translated query bound as a root view (`crate::draw`): the host structure
/// mapped at `title`, else the manager's empty one; kept alive with what it
/// holds until `list` is reset.
pub(crate) fn bind(list: &HostList, title: u64) -> u64 {
    let Some(mgr) = super::manager() else { return 0 };
    let w = windows();
    let top = (title != 0)
        .then(|| {
            let m = map_read();
            let m = m.as_ref()?;
            named(m, title, w, |s| s.top).map(|(_, s, moved)| {
                if let Some(names) = s.names.as_ref().filter(|_| stale_counted()) {
                    let (changed, ended) = stale(names, |name| m.get(&name).map(|b| (b.gpu, b.generation)));
                    if changed > 0 {
                        add(C_STALE_TRACES, 1);
                        add(C_STALE_NAMES, changed);
                    }
                    add(C_STALE_ENDED, ended);
                }
                (s.gpu, s.resource.clone(), s.holds.clone(), s.ranges.clone(), moved, s.span.clone())
            })
        })
        .flatten();
    if let Some((gpu, resource, holds, ranges, moved, span)) = top {
        if full_barriers() {
            // SAFETY: an open list.
            unsafe { crate::barstat::rb(&list.list, &full()) };
            add(C_TRACE_BARRIERS, 1);
        }
        list.keep(&resource);
        keep_span(list, &span);
        if let Some(holds) = holds {
            list.hold(Box::new(holds));
        }
        if let Some(ranges) = ranges {
            list.hold(Box::new(ranges));
        }
        add(C_BOUND_HOST, 1);
        if moved {
            add(C_BOUND_MOVED, 1);
        }
        return gpu;
    }
    missed(title, if title == 0 { C_BOUND_NONE } else { C_BOUND_UNMAPPED }, w);
    list.keep(&mgr.empty_tlas.buffer);
    mgr.empty_tlas.gpu_va
}

/// What a heap slot that views the structure at `title` shows: that top
/// level once its first build is submitted, else the empty one; with the
/// buffer the slot keeps.
pub(crate) fn view(title: u64) -> Option<(u64, ID3D12Resource)> {
    let mgr = super::manager()?;
    let w = windows();
    let top = (title != 0)
        .then(|| {
            map_read()
                .as_ref()
                .and_then(|m| named(m, title, w, |s| s.top))
                .map(|(at, s, moved)| (at, s.gpu, s.resource.clone(), moved))
        })
        .flatten();
    match top {
        Some((at, gpu, resource, moved)) if shown().contains(&at) => {
            add(C_BOUND_HOST, 1);
            if moved {
                add(C_BOUND_MOVED, 1);
            }
            Some((gpu, resource))
        }
        _ => {
            let why = match (title, top) {
                (0, _) => C_BOUND_NONE,
                (_, None) => C_BOUND_UNMAPPED,
                (_, Some(_)) => C_BOUND_UNSHOWN,
            };
            missed(title, why, w);
            Some((mgr.empty_tlas.gpu_va, mgr.empty_tlas.buffer.clone()))
        }
    }
}

/// A structure view bound to the empty top level, counted by `why`; the
/// first 8 named ones said with what lies at their name.
fn missed(title: u64, why: usize, w: Option<(u64, u64, u64)>) {
    add(C_BOUND_EMPTY, 1);
    add(why, 1);
    if title == 0 || why != C_BOUND_UNMAPPED {
        return;
    }
    static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
        let (mapped, moved) = {
            let m = map_read();
            let at = |a: u64| m.as_ref().and_then(|m| m.get(&a)).map(|s| if s.top { "a top level" } else { "a bottom level" });
            (at(title), b_to_a(title, w).and_then(at))
        };
        tracing::warn!(
            title = format_args!("{title:#x}"),
            mapped = mapped.unwrap_or("nothing"),
            in_window_b = b_to_a(title, w).is_some(),
            moved_back = moved.unwrap_or("nothing"),
            windows = ?w.map(|(a, size, b)| format!("A {a:#x} B {b:#x} size {size:#x}")),
            "host ray tracing: a structure view names no host top level; bound to the empty one (the first 8 are said)"
        );
    }
}

// ---- the positions' pool ----

/// The pool's size, `DARNER_HW_RT_POSITIONS_MB` (MiB, 1 to 4095: a pool
/// offset is a dword; Larp's `LARP_RT_POSITIONS_MB`, default 512 there).
/// Unset: [`POOL_MB`] with `DARNER_HW_RT_POSITIONS` on (the translated
/// programs read the pool; on by default with this side,
/// `darner_shader::emit::hw_rt_positions` decides), else no
/// pool, no copies and no instance arrays (the pool here is a whole buffer,
/// or with `DARNER_HW_RT_RESERVED=1` a reserved one, [`reserved`]).
fn pool_bytes() -> Option<u64> {
    static MB: OnceLock<Option<u64>> = OnceLock::new();
    *MB.get_or_init(|| {
        std::env::var("DARNER_HW_RT_POSITIONS_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&mb| (1..4096).contains(&mb))
            .or_else(|| darner_shader::emit::hw_rt_positions().then_some(POOL_MB))
            .map(|mb| mb << 20)
    })
}

/// [`pool_bytes`] with `DARNER_HW_RT_POSITIONS` on and no size given: Larp's
/// default. Not measured here (a copy is 36 bytes a triangle: 512 MiB hold
/// 14.9 million); the pool is card memory for the process's life.
const POOL_MB: u64 = 512;

/// An instance array's dword for an instance whose bottom level has no copy.
const NONE: u32 = u32::MAX;

/// A range of the pool: a bottom level's copy of its triangles' positions, or
/// a top level's instance array. Its bytes go back to the pool when the last
/// holder lets it go: the host structure it belongs to, the top levels built
/// while it was alive, and each list that wrote or bound it (until that list
/// is reset).
///
/// A copy: dword 0 the geometries G, dwords 1 to G the first triangle of each
/// geometry, dword G + 1 the triangles; from byte 4 (G + 2) 36 bytes a
/// triangle, its three vertices' float3 in the order of its indices, after
/// the geometry's Transform3x4 (the bottom level's space). An array: one
/// dword an instance, in the top level's instance order: the pool offset of
/// the copy of the bottom level the instance names, or [`NONE`].
///
/// In a reserved pool ([`reserved`]) it holds the span of its bytes: every
/// list that names them holds the range, so they are mapped while it lives,
/// and a pass writes them before anything reads them.
pub(crate) struct Range {
    at: u64,
    len: u64,
    /// A copy's triangles; 0 for an array.
    triangles: u64,
    array: bool,
    /// Its bytes' memory in a reserved pool ([`allocate`]); `None` in a whole
    /// one. (Dropped after the pool's lock is let go: a field drops after
    /// [`Drop::drop`].)
    span: Option<Span>,
}

impl Drop for Range {
    fn drop(&mut self) {
        if let Some(p) = ranges().as_mut() {
            p.give(self);
        }
    }
}

/// The pool's ranges: free ones by offset, and what is in use (for the
/// report).
struct Pool {
    size: u64,
    /// The pool's buffer where it is reserved ([`reserved`]).
    sparse: Option<Arc<Sparse>>,
    free: Runs,
    used: u64,
    most: u64,
    copies: u64,
    copy_bytes: u64,
    triangles: u64,
    arrays: u64,
    array_bytes: u64,
}

impl Pool {
    fn new(size: u64, sparse: Option<Arc<Sparse>>) -> Pool {
        Pool {
            size,
            sparse,
            free: Runs::new(size),
            used: 0,
            most: 0,
            copies: 0,
            copy_bytes: 0,
            triangles: 0,
            arrays: 0,
            array_bytes: 0,
        }
    }

    /// The first free range of `len` bytes (a multiple of 16).
    fn take(&mut self, len: u64, triangles: u64, array: bool) -> Option<Range> {
        let at = self.free.take(len)?;
        self.used += len;
        self.most = self.most.max(self.used);
        if array {
            self.arrays += 1;
            self.array_bytes += len;
        } else {
            self.copies += 1;
            self.copy_bytes += len;
            self.triangles += triangles;
        }
        Some(Range { at, len, triangles, array, span: None })
    }

    /// `r`'s bytes free again, joined with the free ranges beside them.
    fn give(&mut self, r: &Range) {
        self.free.give(r.at, r.len);
        self.used -= r.len;
        if r.array {
            self.arrays -= 1;
            self.array_bytes -= r.len;
        } else {
            self.copies -= 1;
            self.copy_bytes -= r.len;
            self.triangles -= r.triangles;
        }
    }
}

static POOL: Mutex<Option<Pool>> = Mutex::new(None);

/// The pool's ranges (taken inside [`map`]'s lock where both are held, never
/// the reverse; the reserved buffers' lock, `crate::sparse`, is taken after
/// this one, never before).
fn ranges() -> std::sync::MutexGuard<'static, Option<Pool>> {
    POOL.lock().unwrap_or_else(|e| e.into_inner())
}

/// A range of `len` bytes (on 16), or `None` when the pool has no room (or
/// there is no pool). In a reserved pool the range takes the span of its
/// bytes now, with the pool's lock let go (memory for its chunks that have
/// none): where no heap memory can be had it is refused as with no room.
fn allocate(len: u64, triangles: u64, array: bool) -> Option<Arc<Range>> {
    let len = len.max(16).next_multiple_of(16);
    let (taken, sparse) = {
        let mut p = ranges();
        let p = p.as_mut()?;
        (p.take(len, triangles, array), p.sparse.clone())
    };
    // (a range refused here drops, outside the pool's lock, and gives its bytes back)
    let r = taken.and_then(|mut r| {
        if let Some(s) = &sparse {
            r.span = Some(s.span(r.at, r.len)?);
        }
        Some(Arc::new(r))
    });
    if r.is_none() {
        pos(if array { X_ARRAYS_REFUSED } else { X_REFUSED }, 1);
    }
    r
}

/// The triangles of a geometry as the host builds it (D3D12's primitive
/// indices run below it).
fn triangles_of(d: &D3D12_RAYTRACING_GEOMETRY_DESC) -> u32 {
    // SAFETY: triangle descriptions (`geometry` makes only those).
    let t = unsafe { d.Anonymous.Triangles };
    if t.VertexCount == 0 || t.VertexBuffer.StartAddress == 0 {
        0
    } else if t.IndexFormat == DXGI_FORMAT_UNKNOWN {
        t.VertexCount / 3
    } else {
        t.IndexCount / 3
    }
}

/// The bytes of a copy of `geometries`, with their triangles.
fn copy_len(geometries: &[D3D12_RAYTRACING_GEOMETRY_DESC]) -> (u64, u64) {
    let triangles: u64 = geometries.iter().map(|g| u64::from(triangles_of(g))).sum();
    (4 * (geometries.len() as u64 + 2) + 36 * triangles, triangles)
}

/// Positions' counts ([`POS`]): copies written (and of them in their own
/// range again), their triangles, copies refused (no room), copies of a
/// copy, instance arrays written, arrays refused (no room: the top level gets
/// no host structure), arrays made anew at another place for a top level
/// that had one ([`instance_array`]).
const X_WRITTEN: usize = 0;
const X_IN_PLACE: usize = 1;
const X_TRIANGLES: usize = 2;
const X_REFUSED: usize = 3;
const X_COPIED: usize = 4;
const X_ARRAYS: usize = 5;
const X_ARRAYS_REFUSED: usize = 6;
const X_ARRAYS_MOVED: usize = 7;
static POS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

fn pos(i: usize, n: u64) {
    POS[i].fetch_add(n, Ordering::Relaxed);
}

/// The instance counts the title asked top-level sizes for ([`prebuild`]):
/// the host's size to the largest count answered with it. The title sizes a
/// top level's memory once, by a prebuild of its capacity, and builds any
/// count up to that there.
static TOP_ASKS: Mutex<BTreeMap<u64, u32>> = Mutex::new(BTreeMap::new());

fn top_asks() -> std::sync::MutexGuard<'static, BTreeMap<u64, u32>> {
    TOP_ASKS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The top levels' instance arrays by the structure's name, from its first
/// build until the title gives the memory at that name back
/// ([`arrays_end`]). Taken with no other lock of this module held but the
/// pool's inside it.
static ARRAYS: Mutex<BTreeMap<u64, Arc<Range>>> = Mutex::new(BTreeMap::new());

fn arrays() -> std::sync::MutexGuard<'static, BTreeMap<u64, Arc<Range>>> {
    ARRAYS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The title gives `len` bytes of structure memory at `at` back: the instance
/// arrays of the top levels named there go (a list or record that holds one
/// keeps it until it is reset or replaced).
fn arrays_end(at: u64, len: u64) {
    let ended: Vec<Arc<Range>> = {
        let mut a = arrays();
        let names: Vec<u64> = a.range(at..at + len.max(1)).map(|(&n, _)| n).collect();
        names.into_iter().filter_map(|n| a.remove(&n)).collect()
    };
    drop(ended);
}

/// The range of top-level `job`'s instance array: one for the structure's
/// name, at one place from its first build on. The structure is built in
/// place at its name, so a list recorded before a build and run after it
/// traces the new structure: the array it bound when it was recorded must be
/// the one that build writes. So the array is made for every count the title
/// can build there: the largest count it asked a top-level size for that
/// fits the range it gave the structure ([`TOP_ASKS`]: its capacity), and no
/// less than this build's. A build of more instances than the array holds
/// gets a new one at another place (counted: must be 0). `None` when the pool
/// has no room (counted): the top level gets no host structure.
fn instance_array(job: &Job) -> Option<Arc<Range>> {
    let len = u64::from(job.count) * 4;
    if let Some(r) = arrays().get(&job.dest).filter(|r| r.len >= len) {
        return Some(r.clone());
    }
    // (the title's arena entries take a lock of its own: with none of ours held)
    let given = range_at(job.dest).map_or(0, |r| r.1);
    let most = top_asks().range(..=given).map(|(_, &count)| count).max().unwrap_or(0);
    let made = allocate(u64::from(most.max(job.count)) * 4, 0, true);
    match &made {
        Some(r) => {
            if arrays().insert(job.dest, r.clone()).is_some() {
                pos(X_ARRAYS_MOVED, 1);
            }
        }
        None => {
            map().as_mut().and_then(|m| gone(m, job.dest));
        }
    }
    made
}

/// The pool's card address, for a translated program that reads the
/// positions (root UAV `u<SLOT_HIT_POOL> space1`,
/// `darner_shader::emit::SLOT_HIT_POOL`); `None` without a pool.
pub(crate) fn pool() -> Option<u64> {
    passes().and_then(|p| p.copies.as_ref()).map(|c| c.gpu)
}

/// The pool's bytes where there is one, else 0: the user-data dword
/// `darner_shader::emit::USER_HIT_POSITIONS` (0: the program reads neither
/// the pool nor the arrays, which are then not bound).
pub(crate) fn pool_size() -> u32 {
    // (At most 4095 MiB: `pool_bytes`.)
    pool().and(pool_bytes()).map_or(0, |b| b as u32)
}

/// The top level bound for a translated program at `title` ([`bind`]) and
/// the card address of its instance array: for the empty top level, or one
/// with no instances, the pool's start (a top level with no instances has no
/// hit, so it is not read). `None` without a pool. (Larp's `structure` gives
/// both from one look-up.)
pub(crate) fn bind_with_array(list: &HostList, title: u64) -> Option<(u64, u64)> {
    let pool = pool()?;
    let gpu = bind(list, title);
    let array = (title != 0)
        .then(|| map_read().as_ref().and_then(|m| named(m, title, windows(), |s| s.top)).and_then(|(_, s, _)| s.range.clone()))
        .flatten();
    let at = match array {
        Some(r) => {
            let at = pool + r.at;
            list.hold(Box::new(r));
            at
        }
        None => pool,
    };
    Some((gpu, at))
}

// ---- free runs ----

/// Free runs of a range of bytes, taken first fit: offset to length, none
/// touching another. The positions' pool ([`Pool`]) and each buffer of the
/// prebuilt structures ([`Slab`]) are one.
struct Runs(BTreeMap<u64, u64>);

impl Runs {
    /// `len` bytes, all free.
    fn new(len: u64) -> Runs {
        Runs(BTreeMap::from([(0, len)]))
    }

    /// The first free run of `len` bytes.
    fn take(&mut self, len: u64) -> Option<u64> {
        let (&at, &free) = self.0.iter().find(|e| *e.1 >= len)?;
        self.0.remove(&at);
        if free > len {
            self.0.insert(at + len, free - len);
        }
        Some(at)
    }

    /// `len` bytes at `at` free again, joined with the free runs beside them.
    fn give(&mut self, at: u64, len: u64) {
        let (mut from, mut n) = (at, len);
        if let Some((&before, &l)) = self.0.range(..at).next_back()
            && before + l == at
        {
            self.0.remove(&before);
            from = before;
            n += l;
        }
        if let Some(l) = self.0.remove(&(at + len)) {
            n += l;
        }
        self.0.insert(from, n);
    }
}

// ---- the prebuilt structures' buffers ----

/// The size of a [`Slab`]. Structures are ranges of it on 256 bytes, so a
/// structure costs its own bytes and not the 64 KiB a buffer of its own is
/// placed on.
const SLAB: u64 = 4 << 20;

/// A structure over this many bytes has a slab of its own, of its size.
const SLAB_OWN: u64 = SLAB / 2;

/// A buffer of ours in the structures' state that prebuilt structures lie
/// in, several to it, each in a range on 256 bytes ([`Lease`]).
struct Slab {
    resource: ID3D12Resource,
    gpu: u64,
    len: u64,
    free: Runs,
    /// Bytes leased.
    used: u64,
}

/// The slabs by the order they were made in, which is the order a range is
/// looked for in.
struct Slabs {
    by_id: BTreeMap<u64, Slab>,
    next: u64,
    /// Leases alive and their bytes, for the report.
    leases: u64,
    leased: u64,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Slabs {}

static SLABS: Mutex<Slabs> = Mutex::new(Slabs { by_id: BTreeMap::new(), next: 0, leases: 0, leased: 0 });

fn slabs() -> std::sync::MutexGuard<'static, Slabs> {
    SLABS.lock().unwrap_or_else(|e| e.into_inner())
}

/// A structure's range of a [`Slab`]: its bytes are free again when its last
/// holder drops it (the structure, every top level built while it was
/// alive, and the lists that built or bound such a top level until their
/// reset). A slab whose last range is given back is let go once the
/// submissions in flight have run (`crate::host::retire`).
struct Lease {
    slab: u64,
    at: u64,
    len: u64,
    resource: ID3D12Resource,
    /// The range's card address.
    gpu: u64,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Lease {}
// SAFETY: as above.
unsafe impl Sync for Lease {}

impl Lease {
    /// A range for a structure of `size` bytes: in the first slab with room,
    /// else in a new one; over [`SLAB_OWN`] bytes, a slab of its own. `None`
    /// when no buffer could be made (counted).
    fn take(size: u64) -> Option<Lease> {
        let len = size.max(1).next_multiple_of(256);
        let mut s = slabs();
        let found =
            if len > SLAB_OWN { None } else { s.by_id.iter_mut().find_map(|(&id, b)| b.free.take(len).map(|at| (id, at))) };
        let (id, at) = match found {
            Some(f) => f,
            None => {
                let whole = if len > SLAB_OWN { len } else { SLAB };
                // (whole, as the port source makes its slabs)
                let (resource, _) = structure_buffer(whole, "ray tracing prebuilt structures", false)?;
                crate::host::name(&resource, || "hardware ray tracing, in place:prebuilt structures".into());
                // SAFETY: a live buffer.
                let gpu = unsafe { resource.GetGPUVirtualAddress() };
                let mut free = Runs::new(whole);
                let at = free.take(len)?;
                let id = s.next;
                s.next += 1;
                s.by_id.insert(id, Slab { resource, gpu, len: whole, free, used: 0 });
                add(C_SLABS_MADE, 1);
                (id, at)
            }
        };
        let b = s.by_id.get_mut(&id)?;
        b.used += len;
        let (resource, gpu) = (b.resource.clone(), b.gpu + at);
        s.leases += 1;
        s.leased += len;
        Some(Lease { slab: id, at, len, resource, gpu })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let emptied = {
            let mut s = slabs();
            s.leases -= 1;
            s.leased -= self.len;
            match s.by_id.get_mut(&self.slab) {
                Some(b) => {
                    b.free.give(self.at, self.len);
                    b.used -= self.len;
                    if b.used == 0 { s.by_id.remove(&self.slab) } else { None }
                }
                None => None,
            }
        };
        if let Some(b) = emptied {
            add(C_SLABS_RELEASED, 1);
            crate::host::retire_resource(b.resource);
        }
    }
}

/// The slabs now: (leases, their bytes, slabs, their bytes).
fn slab_counts() -> (u64, u64, usize, u64) {
    let s = slabs();
    (s.leases, s.leased, s.by_id.len(), s.by_id.values().map(|b| b.len).sum())
}

// ---- the title's structure memory ----
//
// Lock order: the title's arena lock (taken inside its size and owns
// entries) is never taken while a lock of this module is held; [`BLOCKS`] is
// taken alone, or before [`MAP`]'s ([`range_at`] lets it go first; [`freed`]
// takes them one after the other); [`SLABS`] is held while a structure
// buffer is made, which takes no other lock of this module. A structure
// dropped under [`MAP`]'s lock gives its range back ([`SLABS`]): taken after
// [`MAP`]'s there and never before it. The reserved buffers' lock
// (`crate::sparse`, [`reserved`]) comes after every lock of this module: a
// span is dropped under any of them or none, and taken with none held but
// [`MAP`]'s (a copy of positions, [`allocate`]); that module takes none of
// this one's.

/// A block of structure memory the title asked for
/// (`xmem_alloc_wc_256_or_break`): a host buffer in the structures' state,
/// named by its card address ([`BLOCKS`]), made whole; with [`reserved`] a
/// reserved buffer mapped where structures lie (made whole where one cannot
/// be made).
struct Block {
    resource: ID3D12Resource,
    /// The reserved buffer it is ([`reserved`]); `None` for a block made whole.
    sparse: Option<Arc<Sparse>>,
    /// The size the title asked for.
    len: u64,
    /// The buffer's bytes.
    width: u64,
    /// The title's arena lies over it (seen when a build or copy was given a
    /// range of it).
    arena: bool,
}

/// The blocks alive by card address, and the addresses of blocks the title's
/// own function made where no buffer could be made (title memory: no
/// structure is built there, and their free is the title's).
struct Blocks {
    by_gpu: BTreeMap<u64, Block>,
    title: BTreeSet<u64>,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Blocks {}

static BLOCKS: Mutex<Blocks> = Mutex::new(Blocks { by_gpu: BTreeMap::new(), title: BTreeSet::new() });

fn blocks() -> std::sync::MutexGuard<'static, Blocks> {
    BLOCKS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Buffers made one after another that met streamed memory's range, at
/// most, before the making is given up.
const ASIDE_MOST: usize = 16;

/// A card buffer of `size` bytes in the structures' state (`what` it is for)
/// whose card range does not meet the address range of streamed memory
/// (`crate::pager::meets_window`): one that does is kept aside until another
/// is made, then released, so that the next is not the same range again. A
/// structure in such a buffer is named by its card address, a prebuilt one
/// by its address in streamed memory: so no name is both, and the title's
/// window test on a top level's view address is never true. (That range is
/// known only with `DARNER_STREAM_ARENA=1`; the title's own windows are not
/// avoided, and the names the title moves out of them are moved back where
/// they are looked up: [`windows`].) With `reserved`, a reserved buffer
/// (`crate::sparse::Sparse::reserved`, chunks of [`BLOCK_CHUNK`], its mapped
/// chunks counted as `AccelStructure`; its card range is its whole size, and
/// one set aside costs no memory) where one can be made, else a whole one.
/// `None` when no buffer could be made, or every one tried met the range.
fn structure_buffer(size: u64, what: &'static str, reserved: bool) -> Option<(ID3D12Resource, Option<Arc<Sparse>>)> {
    const STATE: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE;
    let device = &super::manager()?.device;
    let mut aside = Vec::new();
    loop {
        let sparse = if reserved {
            Sparse::reserved(size, BLOCK_CHUNK, STATE, Class::Structures, crate::cardledger::Kind::AccelStructure)
        } else {
            None
        };
        let made = match sparse {
            Some(s) => {
                crate::host::note_buffer(what, s.resource(), size);
                (s.resource().clone(), Some(s))
            }
            None => {
                if reserved {
                    crate::sparse::whole(Class::Structures);
                }
                let made = match super::create_default_buffer(
                    device,
                    size.max(256).next_multiple_of(256),
                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                    STATE,
                ) {
                    Ok(made) => made,
                    Err(e) => {
                        add(C_NO_MEMORY, 1);
                        tracing::warn!(error = %e, size, what, "hardware ray tracing, in place:no buffer");
                        return None;
                    }
                };
                crate::cardledger::retag(&made, crate::cardledger::Kind::AccelStructure);
                (made, None)
            }
        };
        // SAFETY: a live buffer.
        let (gpu, width) = unsafe { (made.0.GetGPUVirtualAddress(), made.0.GetDesc().Width) };
        if !crate::pager::meets_window(gpu, width) {
            return Some(made);
        }
        add(C_ASIDE, 1);
        if aside.len() >= ASIDE_MOST {
            tracing::warn!(
                tries = ASIDE_MOST + 1,
                size,
                "hardware ray tracing, in place:every structure buffer made met streamed memory's address range; none is made"
            );
            return None;
        }
        aside.push(made);
    }
}

/// In place of `xmem_alloc_wc_256_or_break(size)`: a host buffer of `size`
/// bytes in the structures' state ([`structure_buffer`]), and its card
/// address, the name the title uses for the block from now on. The title's
/// own function (`title`) makes it when this path is off, and where no buffer
/// could be made: rather than a null the title breaks on, title memory, in
/// which every build is then refused as in no block of ours (counted, said
/// once), and whose free is the title's.
pub fn block(size: u64, title: impl FnOnce(u64) -> u64) -> u64 {
    if !on() {
        return title(size);
    }
    let Some((resource, sparse)) = structure_buffer(size, "ray tracing structure memory", reserved()) else {
        add(C_BLOCKS_TITLE, 1);
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                size,
                "hardware ray tracing, in place:no buffer for a block of the title's structure memory; the title's function makes it \
                 in title memory, and no structure is built in it"
            );
        });
        let at = title(size);
        if at != 0 {
            blocks().title.insert(at);
        }
        return at;
    };
    crate::host::name(&resource, || format!("hardware ray tracing, in place:structure memory, {size} bytes"));
    // SAFETY: a live buffer.
    let (gpu, width) = unsafe { (resource.GetGPUVirtualAddress(), resource.GetDesc().Width) };
    blocks().by_gpu.insert(gpu, Block { resource, sparse, len: size, width, arena: false });
    add(C_BLOCKS_MADE, 1);
    tracing::trace!(at = format_args!("{gpu:#x}"), size, "hardware ray tracing, in place:a block of the title's structure memory made");
    gpu
}

/// In place of `xmem_free_bvh(at)`: what the title gives back. True: the
/// title's own function runs after (it gives the address to the arena or the
/// write-combined heap).
///
/// - A range the title's arena handed out (its owns entry, then its size
///   entry not 0): the record there ends, and the arena has the range back by
///   the title's own free.
/// - A block of ours: the records in it end and its buffer is released once
///   the submissions in flight have run (a list or top level holding it keeps
///   it until then). The arena's block has the address of the first range
///   the arena can hand out: the arena's size entry tells them apart, 0 for
///   its base when nothing is handed out there, which is so whenever the
///   title frees the block.
/// - A block the title's function made (no buffer): the title's.
/// - Anything else: counted, its record (if any) ends, and the title's
///   function does what it does with it.
pub fn freed(at: u64) -> bool {
    if at == 0 || !made() {
        return true;
    }
    // The title's arena first: its entries take a lock of the title's.
    if in_arena(at) && handed_out(at) != 0 {
        end_at(at);
        arrays_end(at, 1);
        return true;
    }
    let (block, title) = {
        let mut b = blocks();
        match b.by_gpu.remove(&at) {
            Some(block) => (Some(block), false),
            None => (None, b.title.remove(&at)),
        }
    };
    if let Some(block) = block {
        let ended_here: Vec<(u64, Structure)> = {
            let mut m = map();
            m.as_mut().map_or_else(Vec::new, |m| {
                let names: Vec<u64> = m.range(at..at + block.len).map(|(&a, _)| a).collect();
                names.into_iter().filter_map(|a| gone(m, a).map(|s| (a, s))).collect()
            })
        };
        for (name, s) in ended_here {
            ended(name, Some(s));
        }
        arrays_end(at, block.len);
        add(C_BLOCKS_RELEASED, 1);
        match block.sparse {
            // (a reserved block's memory goes once no span of it is left either)
            Some(sparse) => crate::host::retire((block.resource, sparse)),
            None => crate::host::retire_resource(block.resource),
        }
        return false;
    }
    if !title {
        add(C_FREED_NEITHER, 1);
        static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
            tracing::warn!(
                at = format_args!("{at:#x}"),
                "hardware ray tracing, in place:the title frees structure memory at an address that is neither a range its arena \
                 handed out nor a block; the title's function frees it (the first 8 are said)"
            );
        }
        end_at(at);
        arrays_end(at, 1);
    }
    true
}

/// The block a structure the title allocated at `dest` lies in, and the size
/// of the range the title gave it: the arena's size entry for an address in
/// the arena's block (0 for one it did not hand out), the block's size for a
/// block's own address, else 0; with the block's reserved buffer and `dest`'s
/// offset in it ([`reserved`]). `None`: in no block of ours. Calls the
/// arena's entries, which take a lock of the title's: with no lock of this
/// module held.
fn range_at(dest: u64) -> Option<(ID3D12Resource, u64, Option<(Arc<Sparse>, u64)>)> {
    let in_arena = in_arena(dest);
    let handed = if in_arena { handed_out(dest) } else { 0 };
    let mut b = blocks();
    let (&base, block) = b.by_gpu.range_mut(..=dest).next_back()?;
    if dest >= base + block.len {
        return None;
    }
    let range = if in_arena {
        block.arena = true;
        handed
    } else if dest == base {
        block.len
    } else {
        0
    };
    Some((block.resource.clone(), range, block.sparse.clone().map(|s| (s, dest - base))))
}

/// Where a build or copy of the title's at `dest` (a call of the title's list
/// `list`) goes: its block's buffer and the range the title gave it
/// ([`range_at`]), when it has one and the host's size `need` fits it (no
/// size given: decided when the list is recorded, [`checks`]); with the
/// block's reserved buffer and `dest`'s offset in it. Else refused, counted,
/// and the record at `dest` ends ([`forget`]). `what`: the kind of call, for
/// the line.
#[allow(clippy::type_complexity)]
fn placed(
    list: crate::object::This,
    dest: u64,
    need: Option<u64>,
    what: &'static str,
) -> Option<(ID3D12Resource, u64, Option<(Arc<Sparse>, u64)>)> {
    match range_at(dest) {
        None | Some((_, 0, _)) => {
            add(C_UNPLACED, 1);
            forget(list, dest);
            None
        }
        Some((_, range, _)) if need.is_some_and(|need| need > range) => {
            larger(dest, need.unwrap_or(0), range, what);
            forget(list, dest);
            None
        }
        Some(placed) => Some(placed),
    }
}

/// A build or copy at `dest` refused as its host size `need` is larger than
/// the range the title gave it: counted (a copy also as one), the first 8
/// said. `what`: the kind of call.
fn larger(dest: u64, need: u64, range: u64, what: &'static str) {
    static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
        tracing::warn!(
            at = format_args!("{dest:#x}"),
            host = need,
            range,
            what,
            "hardware ray tracing, in place:a structure's host size is larger than the range the title gave it; refused \
             (the first 8 are said)"
        );
    }
    if what.ends_with("copy") {
        add(C_LARGER_COPY, 1);
    }
    add(C_LARGER, 1);
}

/// The record at `dest` ends for a refusal at a call of the title's list
/// `list`: with [`checks`], as work of the list, so in the order of the
/// list's calls whose work reads and writes the map when it is recorded;
/// else (or with no list to record it on) now.
fn forget(list: crate::object::This, dest: u64) {
    let now = move || {
        map().as_mut().and_then(|m| gone(m, dest));
    };
    if !checks() {
        now();
        return;
    }
    let queued = crate::list::external(
        list,
        Box::new(move |_: &HostList| {
            now();
            false
        }),
    );
    if !queued {
        now();
    }
}

/// The blocks alive: (the arena's: blocks, bytes; the others': blocks,
/// bytes).
fn block_counts() -> (u64, u64, u64, u64) {
    let b = blocks();
    let (arena, other): (Vec<&Block>, Vec<&Block>) = b.by_gpu.values().partition(|b| b.arena);
    let bytes = |v: &[&Block]| v.iter().map(|b| b.width).sum::<u64>();
    (arena.len() as u64, bytes(&arena), other.len() as u64, bytes(&other))
}

/// The bytes of the reserved blocks alive ([`reserved`]): their address
/// range, which [`block_counts`] counts, not card memory.
fn reserved_block_bytes() -> u64 {
    blocks().by_gpu.values().filter(|b| b.sparse.is_some()).map(|b| b.width).sum()
}

// ---- the builder's calls ----

/// One structure of a call, as the host builds it.
struct Job {
    dest: u64,
    top: bool,
    flags: u32,
    count: u32,
    /// Bottom level: the geometry descriptions (host addresses).
    geometries: Vec<D3D12_RAYTRACING_GEOMETRY_DESC>,
    /// Bottom level: packed index buffers to decode (geometry, source,
    /// triangles, corner swap, vertices, the title's address of the buffer).
    decodes: Vec<(usize, (u64, u64), u32, bool, u32, u64)>,
    /// Bottom level: quantised positions (vertex format 16) to decode
    /// (geometry, source of the header and vertices, vertices, stride, the
    /// title's address of the vertices).
    positions: Vec<(usize, (u64, u64), u32, u32, u64)>,
    /// Bottom level, ours: the title's 16- or 32-bit indices to clamp
    /// (geometry, host address, triangles, vertices, 4-byte indices).
    clamps: Vec<(usize, u64, u32, u32, bool)>,
    /// Bottom level, ours: format-6 vertices to sanitise (geometry, host
    /// address, vertices, stride).
    sanes: Vec<(usize, u64, u32, u32)>,
    /// Bottom level: each geometry's 3x4 transform (geometry, title address,
    /// its 48 bytes as read at the call), put in the list's upload memory
    /// where the build reads it ([`place_transforms`]).
    transforms: Vec<(usize, u64, [u32; 12])>,
    /// Top level: the title's instance array (host address, its bias from 16
    /// bytes).
    instances: Option<(u64, u32)>,
    /// Top level: its instance array's range ([`instance_array`]).
    array: Option<Arc<Range>>,
    /// The host's sizes of the structure, built in full ([`size_job`]).
    info: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO,
    /// A build's: the [`Block`] its destination lies in ([`placed`]). `None`
    /// for a rehydrate's (a prebuilt structure, in a [`Slab`]).
    block: Option<ID3D12Resource>,
    /// A build's in a reserved block ([`reserved`]): the block's buffer and
    /// the destination's offset in it, whose span the build takes when its
    /// list is recorded ([`record_jobs`]).
    sparse: Option<(Arc<Sparse>, u64)>,
    /// A build's: its range of the title's scratch buffer, the host address
    /// and the bytes ([`title_scratch`]). `None`: ours is used (a rehydrate's,
    /// or a title scratch the card does not own).
    scratch: Option<(u64, u64)>,
    /// Where the title asks for the structure's compacted size.
    posts: Vec<u64>,
    /// What an update of it must match, and what an update of the structure
    /// built must ([`Shape`]).
    shape: Shape,
    /// A build's: the description's source address (+0x20; 0 or `dest` for
    /// an update in place).
    source: u64,
    /// A build's: the bytes of the range the title gave `dest` at the call
    /// ([`placed`]); `None` for a rehydrate's.
    range: Option<u64>,
    /// Asked as an update, made a full build by `DARNER_HW_RT_INPLACE_UPDATES=0`
    /// or `DARNER_HW_RT_INPLACE_TLAS_REBUILD=1` ([`no_refit`]).
    refit: bool,
    /// Top level: the title's address of its instance descriptions (read
    /// for [`Structure::names`]).
    instances_at: u64,
}

impl Job {
    /// An update whose source is another structure than its destination
    /// (the name the title moved to window B of `dest` is `dest`).
    fn source_elsewhere(&self) -> bool {
        self.source != 0 && self.source != self.dest && b_to_a(self.source, windows()) != Some(self.dest)
    }
}

/// Host copies the jobs being made read, with the title range: brought up to
/// date on the list the jobs are recorded on.
type Copies = Vec<(Arc<crate::shadow::Shadow>, u64, u64)>;

/// In place of the DLL's `BuildRaytracingAccelerationStructureBatched2X(list,
/// count, descs)`: each structure is built at its destination, in the block
/// of the title's structure memory it lies in, when its host size fits the
/// range the title gave it ([`placed`], decided here, where no lock of this
/// module is held: the arena's entries take a lock of the title's), with the
/// scratch the title gave it ([`title_scratch`]).
pub(crate) fn built(list: crate::object::This, count: u32, descs: *const u8) {
    let Some(mgr) = super::manager() else { return };
    add(C_CALL_BUILDS, 1);
    let count = u64::from(count.min(4096));
    // Every description's scratch address (+0x28): each build's range ends
    // where the next of the call begins.
    let scratches: Vec<u64> = (0..count).map(|i| read::<u64>(descs as u64 + i * 80 + 0x28).unwrap_or(0)).collect();
    let mut jobs = Vec::new();
    let mut copies = Copies::new();
    for i in 0..count {
        let d = descs as u64 + i * 80;
        let Some(dest) = read::<u64>(d).filter(|&a| a != 0) else { continue };
        let posts = post_asks(d);
        if let Some(mut job) = job(list, dest, d + 8, &mut copies) {
            job.posts = posts;
            job.source = read::<u64>(d + 0x20).unwrap_or(0);
            if job.flags & 0x20 != 0 && no_refit(job.top, updates_off(), tlas_rebuild()) {
                job.flags &= !0x20;
                job.refit = true;
            }
            size_job(mgr, &mut job);
            // An update writes where its source stands and needs the
            // source's bytes, not a full build's. An update with no
            // structure to update is made a full build ([`record_jobs`]).
            // With the checks, what stands there is known only when the
            // list is recorded, and the size is decided then ([`plan`]).
            let (need, what) = if checks() {
                (None, "a build")
            } else {
                let standing = (job.flags & 0x20 != 0)
                    .then(|| map_read().as_ref().and_then(|m| m.get(&dest)).filter(|s| s.top == job.top && s.updatable).map(|s| s.size))
                    .flatten();
                match standing {
                    Some(size) => (Some(size), "an update"),
                    None if job.flags & 0x20 != 0 => {
                        (Some(job.info.ResultDataMaxSizeInBytes), "an update with no structure, a full build")
                    }
                    None => (Some(job.info.ResultDataMaxSizeInBytes), "a build"),
                }
            };
            let Some((block, range, sparse)) = placed(list, dest, need, what) else { continue };
            let Some(scratch) = title_scratch(list, dest, scratches[i as usize], &scratches, &mut copies) else { continue };
            job.block = Some(block);
            job.sparse = sparse;
            job.range = Some(range);
            job.scratch = scratch;
            jobs.push(job);
        }
    }
    record(list, jobs, copies, false);
}

/// The scratch the title gave the build of the structure at `dest`: its
/// address `at` in the title's scratch buffer, as the host address of the
/// buffer's copy, and the bytes to the next build's range in the same call
/// (`all`) or to the buffer's end. The title's buffer is memory the card owns
/// where the alias pool is the card's (`crate::shadow`, `owned_copy`), kept by
/// the list it is used on. `Some(None)`: the scratch is not memory the card
/// owns, and ours is used (counted; Larp refuses the build). `None` (the
/// record at `dest` ends, counted): no scratch named, or its host address is
/// not on 256 bytes.
#[allow(clippy::option_option)]
fn title_scratch(
    list: crate::object::This,
    dest: u64,
    at: u64,
    all: &[u64],
    copies: &mut Copies,
) -> Option<Option<(u64, u64)>> {
    let refuse = |why: usize| {
        add(why, 1);
        forget(list, dest);
        None
    };
    if at == 0 {
        return refuse(C_SCRATCH_NONE);
    }
    let Some(copy) = crate::shadow::find(at, 1).filter(|c| c.owned()) else {
        add(C_SCRATCH_OWN, 1);
        return Some(None);
    };
    let left = copy.left(at);
    let range = all.iter().filter(|&&s| s > at).min().map_or(left, |&next| (next - at).min(left));
    let gpu = copy.gpu(at);
    if !gpu.is_multiple_of(256) {
        return refuse(C_SCRATCH_UNALIGNED);
    }
    copies.push((copy, at, range));
    Some(Some((gpu, range)))
}

/// The compacted-size asks of the 80-byte build description at `d`: its
/// post-build descriptions (count at +0x30, pointer at +0x38; each D3D12's
/// 16 bytes, the destination then the info type). Asks of another type are
/// counted and not answered (the first of each type said once).
fn post_asks(d: u64) -> Vec<u64> {
    let (Some(n), Some(at)) = (read::<u32>(d + 0x30), read::<u64>(d + 0x38)) else { return Vec::new() };
    let mut asks = Vec::new();
    for p in 0..u64::from(n.min(16)) {
        let (Some(dest), Some(kind)) = (read::<u64>(at + p * 16), read::<u32>(at + p * 16 + 8)) else { continue };
        if dest == 0 {
            continue;
        }
        if kind == D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_COMPACTED_SIZE.0 as u32 {
            add(C_POST_ASKED, 1);
            asks.push(dest);
            continue;
        }
        add(C_POST_OTHER_TYPE, 1);
        static SAID: Mutex<Vec<u32>> = Mutex::new(Vec::new());
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if !said.contains(&kind) {
            said.push(kind);
            tracing::warn!(
                kind,
                dest = format_args!("{dest:#x}"),
                "hardware ray tracing, in place:the title asks for post-build information of a type other than the compacted size; \
                 not answered"
            );
        }
    }
    asks
}

/// In place of the DLL's
/// `RehydrateRaytracingAccelerationStructureBatched2X(list, count, descs,
/// cpu)`: full builds from the descriptions' inputs (48 bytes each).
pub(crate) fn rehydrated(list: crate::object::This, count: u32, descs: *const u8) {
    let Some(mgr) = super::manager() else { return };
    add(C_CALL_REHYDRATES, 1);
    let mut jobs = Vec::new();
    let mut copies = Copies::new();
    let dests: Vec<(u64, u64)> = (0..u64::from(count.min(4096)))
        .filter_map(|i| {
            let d = descs as u64 + i * 48;
            read::<u64>(d).filter(|&a| a != 0).map(|dest| (d, dest))
        })
        .collect();
    // A rehydrate where a structure stands: the title rehydrates a blob again
    // while its resource is loaded.
    let over = map_read().as_ref().map_or(0, |m| dests.iter().filter(|e| m.contains_key(&e.1)).count());
    add(C_REHYDRATE_OVER, over as u64);
    for (d, dest) in dests {
        if let Some(mut job) = job(list, dest, d + 8, &mut copies) {
            job.flags &= !0x20;
            size_job(mgr, &mut job);
            jobs.push(job);
        }
    }
    record(list, jobs, copies, true);
}

/// In place of the DLL's `CopyRaytracingAccelerationStructure(list, dest,
/// source, mode)`: a copy in the compacting mode (D3D12's, 1) of a source
/// built with `ALLOW_COMPACTION` whose compacted size the card has written
/// compacts the host structure to that size; any other copy is a clone,
/// counted by why. The copy is made at its destination, in its block, when
/// its size fits the range the title gave it ([`placed`]).
pub(crate) fn copied(list: crate::object::This, dest: u64, source: u64, mode: u32) {
    if super::manager().is_none() {
        return;
    }
    const COMPACT: u32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT.0 as u32;
    add(C_CALL_COPIES, 1);
    if mode != COMPACT && mode != D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_CLONE.0 as u32 {
        add(C_COPY_OTHER_MODE, 1);
        static SAID: Mutex<Vec<u32>> = Mutex::new(Vec::new());
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if !said.contains(&mode) {
            said.push(mode);
            tracing::warn!(
                mode,
                "hardware ray tracing, in place:a structure copy of a mode other than clone and compact; made as a clone"
            );
        }
    }
    // The compacted size when this copy compacts, read once (the card
    // writes it), and the bytes the copy needs: the map is not held over the
    // title's arena entries ([`placed`]). With the checks the source is read
    // when the list is recorded (a build of it earlier on the list is mapped
    // only then), and the size is decided there.
    let checked = checks();
    let sized = if checked {
        Some((None, None))
    } else {
        map_read().as_ref().and_then(|m| m.get(&source)).map(|from| {
            let (compact, size) = compaction(from, mode == COMPACT);
            (compact, Some(size))
        })
    };
    let Some((compact, size)) = sized else {
        add(C_COPY_WITHOUT, 1);
        map().as_mut().and_then(|m| gone(m, dest));
        return;
    };
    let Some((block, given, sparse)) = placed(list, dest, size, if compact.is_some() { "a compaction copy" } else { "a copy" }) else {
        return;
    };
    // (a reserved block, [`reserved`]: the span of the bytes the copy may
    // write, taken at the call as the port source takes it, so that they are
    // mapped ahead of the submission its list goes in; with the checks the
    // size is decided when the list is recorded, at most the range given)
    let span = match &sparse {
        Some((s, offset)) => match s.span(*offset, size.unwrap_or(given)) {
            Some(span) => Some(Arc::new(span)),
            None => {
                add(C_NO_MEMORY, 1);
                forget(list, dest);
                return;
            }
        },
        None => None,
    };
    let block = Carried(block);
    let recorded = crate::list::external(
        list,
        Box::new(move |l: &HostList| {
            let block = &block.0;
            let mut m = map();
            let m = m.get_or_insert_with(BTreeMap::new);
            let Some(from) = m.get(&source) else {
                add(C_COPY_WITHOUT, 1);
                gone(m, dest);
                return false;
            };
            // (the source as it stands now, with the checks: what the copy
            // writes is decided here against the range the title gave)
            let (compact, size) = match size {
                Some(size) => (compact, size),
                None => compaction(from, mode == COMPACT),
            };
            if checked && size > given {
                if mode == COMPACT && compacting() != Compaction::On {
                    add(C_CLONED_LARGER, 1);
                }
                larger(dest, size, given, if compact.is_some() { "a compaction copy" } else { "a copy" });
                gone(m, dest);
                return false;
            }
            let (from_gpu, top, holds, shape) = (from.gpu, from.top, from.holds.clone(), from.shape.clone());
            let names = from.names.clone();
            // A compacted structure takes updates as its source did (the title
            // updates it in place, in the range of the compacted size) and is
            // not compacted again; a clone keeps the source's flags and
            // compacted size.
            let (updatable, compactable, compacted, updated) = match compact {
                Some(_) => (from.updatable, false, None, None),
                None => (from.updatable, from.compactable, from.compacted.clone(), from.updated.clone()),
            };
            if let Some(n) = compact {
                add(C_COMPACTED, 1);
                add(C_COMPACTED_FROM, from.size);
                add(C_COMPACTED_TO, n);
            }
            let from_resource = from.resource.clone();
            let (from_range, ranges) = (from.range.clone(), from.ranges.clone());
            let from_span = from.span.clone();
            let Ok(l4) = l.list.cast::<ID3D12GraphicsCommandList4>() else {
                gone(m, dest);
                return false;
            };
            // The copy's positions: the destination's own range again where it
            // holds them, else a new one.
            let fits = |s: &Structure| s.range.as_ref().zip(from_range.as_ref()).is_some_and(|(d, f)| d.len >= f.len);
            let range = from_range.as_ref().and_then(|f| {
                let own = m.get(&dest).filter(|s| s.top == top && fits(s)).and_then(|s| s.range.clone());
                own.or_else(|| allocate(f.len, f.triangles, f.array))
            });
            if top && from_range.is_some() && range.is_none() {
                // No room for the instance array: no host structure.
                gone(m, dest);
                return false;
            }
            let how = if compact.is_some() {
                D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT
            } else {
                D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_CLONE
            };
            // SAFETY: an open list; both structures live while the list holds
            // them. The barriers name the structures (and the pool) rather
            // than all of the list's writes (ported from larp (larpcity),
            // commit 5b29228).
            unsafe {
                if full_barriers() {
                    crate::barstat::rb(&l4, &full());
                } else {
                    crate::barstat::rb(&l4,&[crate::host::uav_barrier(&from_resource)]);
                }
                l4.CopyRaytracingAccelerationStructure(dest, from_gpu, how);
            }
            let mut pass = false;
            let pool = passes().and_then(|p| p.copies.as_ref());
            if let (Some(f), Some(r), Some(copies)) = (&from_range, &range, pool) {
                copies.copy.bind(l);
                let quads = (f.len / 16) as u32;
                let groups = quads.div_ceil(64).clamp(1, MOST_GROUPS);
                // SAFETY: an open list; the pool lives as long as the process,
                // both ranges while the list holds them.
                unsafe {
                    let constants = [f.at as u32, r.at as u32, quads, groups * 64];
                    l.list.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
                    l.list.SetComputeRootUnorderedAccessView(1, copies.gpu);
                    l.list.Dispatch(groups, 1, 1);
                }
                l.hold(Box::new([f.clone(), r.clone()]));
                pos(X_COPIED, 1);
                pass = true;
            }
            // SAFETY: an open list; the written structure (and the pool where
            // its positions were copied) live while the list holds them.
            unsafe {
                match pool.filter(|_| pass) {
                    _ if full_barriers() => crate::barstat::rb(&l4, &full()),
                    Some(copies) => crate::barstat::rb(&l4,&[
                        crate::host::uav_barrier(block),
                        crate::host::uav_barrier(&copies._pool),
                    ]),
                    None => crate::barstat::rb(&l4,&[crate::host::uav_barrier(block)]),
                }
            }
            l.keep(&from_resource);
            l.keep(block);
            keep_span(l, &from_span);
            keep_span(l, &span);
            put(
                m,
                dest,
                Structure {
                    resource: block.clone(),
                    gpu: dest,
                    size,
                    lease: None,
                    span,
                    top,
                    updatable,
                    holds,
                    range,
                    ranges,
                    compactable,
                    compacted,
                    updated,
                    shape,
                    generation: generation(),
                    names,
                },
            );
            add(C_COPIES, 1);
            if top && shown().insert(dest) {
                show_from(l, dest, block.clone());
            }
            pass
        }),
    );
    if !recorded {
        add(C_NO_LIST, 1);
    }
}

/// A copy of `from` (`compact`: in the compacting mode): the size it
/// compacts it to, where it does (else a clone, counted by why), and the
/// bytes the copy writes.
fn compaction(from: &Structure, compact: bool) -> (Option<u64>, u64) {
    if compact && compacting() != Compaction::On {
        // (`DARNER_HW_RT_INPLACE_COMPACT=0|full`: a clone of the whole size)
        add(C_CLONED, 1);
        return (None, from.size);
    }
    let n = compact
        .then(|| {
            if !from.compactable {
                add(C_COMPACT_UNFLAGGED, 1);
                return None;
            }
            let n = from.compacted_size();
            if n.is_none() {
                add(C_COMPACT_UNREAD, 1);
            }
            n
        })
        .flatten();
    (n, n.unwrap_or(from.size))
}

/// The host form of the D3D12 inputs at `inputs` for a structure at `dest`
/// (a call of the title's list `list`); `None` (the structure loses any host
/// structure it had, [`forget`]) when refused.
fn job(list: crate::object::This, dest: u64, inputs: u64, copies: &mut Copies) -> Option<Job> {
    let refuse = |r: Refusal| -> Option<Job> {
        r.count();
        forget(list, dest);
        None
    };
    let Header { top, flags, count, descs: at } = match header(inputs) {
        Ok(h) => h,
        Err(r) => return refuse(r),
    };
    let mut job = Job {
        dest,
        top,
        flags,
        count,
        geometries: Vec::new(),
        decodes: Vec::new(),
        positions: Vec::new(),
        clamps: Vec::new(),
        sanes: Vec::new(),
        transforms: Vec::new(),
        instances: None,
        array: None,
        info: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default(),
        block: None,
        sparse: None,
        scratch: None,
        posts: Vec::new(),
        shape: Shape::of(flags, Vec::new(), if top { count } else { 0 }),
        source: 0,
        range: None,
        refit: false,
        instances_at: if top { at } else { 0 },
    };
    if count == 0 {
        return Some(job);
    }
    if top {
        // 64-byte instance descriptions in title memory.
        let len = u64::from(count) * 64;
        let Some(copy) = crate::shadow::find(at, len).filter(|c| c.left(at) >= len) else {
            return refuse(Refusal::NoCopy);
        };
        let gpu = copy.gpu(at);
        if gpu % 4 != 0 {
            return refuse(Refusal::Alignment);
        }
        job.instances = Some((gpu, (gpu & 15) as u32));
        copies.push((copy, at, len));
        return Some(job);
    }
    let mut found = Copies::new();
    for i in 0..u64::from(count.min(MOST_GEOMETRIES)) {
        match geometry(at + i * 56, &mut found) {
            Ok(g) => {
                let k = job.geometries.len();
                if let Some((source, triangles, swap, ib)) = g.decode {
                    // SAFETY: triangle descriptions (`geometry` makes only those).
                    let vertices = unsafe { g.desc.Anonymous.Triangles.VertexCount };
                    job.decodes.push((k, source, triangles, swap, vertices, ib));
                }
                if let Some((source, stride, vb)) = g.positions {
                    // SAFETY: as above.
                    let vertices = unsafe { g.desc.Anonymous.Triangles.VertexCount };
                    job.positions.push((k, source, vertices, stride, vb));
                }
                if let Some((source, triangles, vertices, wide)) = g.clamp {
                    job.clamps.push((k, source, triangles, vertices, wide));
                }
                if let Some((source, vertices, stride)) = g.sane {
                    job.sanes.push((k, source, vertices, stride));
                }
                if let Some((at, bytes)) = g.transform {
                    job.transforms.push((k, at, bytes));
                }
                job.shape.geometries.push(g.key);
                job.geometries.push(g.desc);
            }
            Err(r) => return refuse(r),
        }
    }
    copies.extend(found);
    Some(job)
}

/// The host's sizes of `job` built in full (an update's scratch beside
/// them), into [`Job::info`]: the prebuild of the inputs the build will
/// take, with the addresses the build sets later present.
fn size_job(mgr: &super::HwRtManager, job: &mut Job) {
    let stand_in = mgr.empty_tlas.gpu_va;
    let mut geometries = job.geometries.clone();
    for g in job.transforms.iter().map(|t| t.0) {
        geometries[g].Anonymous.Triangles.Transform3x4 = stand_in;
    }
    for g in job.decodes.iter().map(|d| d.0).chain(job.clamps.iter().map(|c| c.0)) {
        geometries[g].Anonymous.Triangles.IndexBuffer = stand_in;
    }
    for g in job.positions.iter().map(|p| p.0).chain(job.sanes.iter().map(|s| s.0)) {
        geometries[g].Anonymous.Triangles.VertexBuffer.StartAddress = stand_in;
    }
    let instances = if job.top && job.count > 0 { stand_in } else { 0 };
    let inputs = host_inputs(job.top, job.flags & !0x20, job.count, &geometries, instances);
    // SAFETY: inputs whose descriptions live through the call; D3D12 reads no address.
    unsafe { mgr.device5.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut job.info) };
}

/// The component bytes of a vertex format the host builds from (tier 1.1),
/// `None` for others.
fn component(format: u32) -> Option<u64> {
    match format {
        6 | 16 | 24 => Some(4),
        10 | 34 | 13 | 37 | 11 | 35 => Some(2),
        28 | 31 | 49 | 51 => Some(1),
        _ => None,
    }
}

/// The bytes of one vertex of a format [`component`] takes.
fn vertex_bytes(format: u32) -> u64 {
    match format {
        6 => 12,
        16 | 10 | 13 | 11 => 8,
        34 | 37 | 35 | 24 | 28 | 31 => 4,
        _ => 2,
    }
}

/// Geometries of one bottom level the host builds and sizes at most.
const MOST_GEOMETRIES: u32 = 1 << 16;

/// The 24-byte D3D12 inputs at `at` (type, flags, count, layout, pointer) as
/// the host takes them: the level, the D3D12 build flags (the title's bits
/// above them dropped), the count, the title address of the instance or
/// geometry descriptions. A layout other than an array is refused.
struct Header {
    top: bool,
    flags: u32,
    count: u32,
    descs: u64,
}

fn header(at: u64) -> Result<Header, Refusal> {
    let (Some(kind), Some(flags), Some(count), Some(layout), Some(descs)) =
        (read::<u32>(at), read::<u32>(at + 4), read::<u32>(at + 8), read::<u32>(at + 12), read::<u64>(at + 16))
    else {
        return Err(Refusal::Unreadable);
    };
    if count > 0 && layout != 0 {
        return Err(Refusal::Layout);
    }
    Ok(Header { top: kind == 0, flags: flags & 0x3F, count, descs })
}

/// A geometry description as the host builds it, from its 56 bytes alone
/// ([`describe`]), and the title's side of it that the build reads buffers
/// by.
struct Described {
    desc: D3D12_RAYTRACING_GEOMETRY_DESC,
    index_format: u32,
    vertex_format: u32,
    transform: u64,
    indices: u32,
    vertices: u32,
    ib: u64,
    vb: u64,
    stride: u64,
    swap: bool,
}

/// The geometry description (56 bytes) at `g` in host form, reading no
/// buffer: what the build takes ([`geometry`] sets its addresses) and the
/// prebuild sizes ([`prebuild`]), so that the title is told the sizes of what
/// the host builds. The title's 16- and 32-bit indices are clamped into
/// 32-bit ones and format-6 vertices sanitised into a stride of 12 (ours),
/// so those are the formats here. Each address the build will have is
/// `stand_in` here, the others 0.
fn describe(g: u64, stand_in: u64) -> Result<Described, Refusal> {
    let r = |at: u64| read::<u32>(at).ok_or(Refusal::Unreadable);
    let r64 = |at: u64| read::<u64>(at).ok_or(Refusal::Unreadable);
    if r(g)? != 0 {
        return Err(Refusal::Procedural);
    }
    let flags = r(g + 4)?;
    let transform = r64(g + 8)?;
    let (index_format, vertex_format) = (r(g + 16)?, r(g + 20)?);
    let (indices, vertices) = (r(g + 24)?, r(g + 28)?);
    let (ib, vb) = (r64(g + 32)?, r64(g + 40)?);
    let stride_word = r64(g + 48)?;
    // The console's stride is the low 15 bits; bit 15 swaps corners 0 and 2
    // of a packed index buffer's triangles.
    let stride = stride_word & 0x7FFF;
    let swap = stride_word & 0x8000 != 0;
    let comp = component(vertex_format).ok_or(Refusal::VertexFormat)?;
    if vertices > 0 && stride % comp != 0 {
        return Err(Refusal::Alignment);
    }
    // What the build reads: the decoded positions of format 16, format 6
    // sanitised at a stride of 12 (ours), else the title's vertices.
    let (vertex_host, stride_host) = match vertex_format {
        16 => (DXGI_FORMAT_R32G32B32_FLOAT, 12),
        6 => (DXGI_FORMAT_R32G32B32_FLOAT, 12),
        _ => (DXGI_FORMAT(vertex_format as i32), stride),
    };
    let (index_host, count_host) = match index_format {
        0 => (DXGI_FORMAT_UNKNOWN, indices),
        // (clamped into 32-bit indices, whole triangles: ours)
        57 | 42 => (DXGI_FORMAT_R32_UINT, indices / 3 * 3),
        53 => (DXGI_FORMAT_R16_UINT, indices / 3 * 3),
        _ => return Err(Refusal::IndexFormat),
    };
    let present = |yes: bool| if yes { stand_in } else { 0 };
    let desc = D3D12_RAYTRACING_GEOMETRY_DESC {
        Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
        Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(flags as i32 & 3),
        Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
            Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                Transform3x4: present(transform != 0),
                IndexFormat: index_host,
                VertexFormat: vertex_host,
                IndexCount: count_host,
                VertexCount: vertices,
                IndexBuffer: present(index_format != 0),
                VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                    StartAddress: present(vertices > 0),
                    StrideInBytes: stride_host,
                },
            },
        },
    };
    Ok(Described { desc, index_format, vertex_format, transform, indices, vertices, ib, vb, stride, swap })
}

/// D3D12 inputs of a structure: `count` instances at `instances` for a top
/// level, `geometries` for a bottom level.
fn host_inputs(
    top: bool,
    flags: u32,
    count: u32,
    geometries: &[D3D12_RAYTRACING_GEOMETRY_DESC],
    instances: u64,
) -> D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
    D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: if top {
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL
        } else {
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL
        },
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS(flags as i32),
        NumDescs: if top { count } else { geometries.len() as u32 },
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: if top {
            D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 { InstanceDescs: instances }
        } else {
            D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 { pGeometryDescs: geometries.as_ptr() }
        },
    }
}

/// In place of the DLL's `GetRaytracingAccelerationStructurePrebuildInfo(
/// inputs, stream, info)`: the sizes (result, scratch, update scratch) the
/// title is told for a structure of the 24-byte D3D12 inputs at `inputs`,
/// the host device's prebuild of them; 0 for inputs the layer does not build
/// by their description (counted by why), which the title takes as no
/// structure. `None` when this path is off. The stream description is not
/// read (one that is not null is said once and counted).
pub(crate) fn prebuild(inputs: u64, stream: u64) -> Option<[u64; 3]> {
    let mgr = super::manager()?;
    if stream != 0 {
        add(C_PREBUILD_STREAM, 1);
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                stream = format_args!("{stream:#x}"),
                "hardware ray tracing, in place:a prebuild with a stream description; answered with the host's sizes of its \
                 inputs, the description not read"
            );
        });
    }
    let stand_in = mgr.empty_tlas.gpu_va;
    let sized = header(inputs).and_then(|h| {
        let mut geometries = Vec::new();
        if !h.top {
            for i in 0..u64::from(h.count.min(MOST_GEOMETRIES)) {
                geometries.push(describe(h.descs + i * 56, stand_in)?.desc);
            }
        }
        let instances = if h.top && h.count > 0 { stand_in } else { 0 };
        let inputs = host_inputs(h.top, h.flags, h.count, &geometries, instances);
        let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        // SAFETY: inputs whose descriptions live through the call; D3D12 reads no address.
        unsafe { mgr.device5.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
        Ok((h.top, h.count, info))
    });
    match sized {
        Ok((top, count, info)) => {
            add(if top { C_PREBUILD_TOP } else { C_PREBUILD_BOTTOM }, 1);
            if top && info.ResultDataMaxSizeInBytes > 0 {
                let mut asked = top_asks();
                let most = asked.entry(info.ResultDataMaxSizeInBytes).or_insert(0);
                *most = (*most).max(count);
            }
            // A scratch of 0 is the title's word for no structure as much as a
            // result of 0; D3D12 may need none for a structure it builds: the
            // title is told 256 bytes (the scratch's alignment) for it.
            let result = info.ResultDataMaxSizeInBytes;
            let scratch = if result > 0 { info.ScratchDataSizeInBytes.max(256) } else { info.ScratchDataSizeInBytes };
            Some([result, scratch, info.UpdateScratchDataSizeInBytes])
        }
        Err(r) => {
            r.zero();
            Some([0; 3])
        }
    }
}

/// A geometry of a build: its description in host form, and what the build
/// reads for it.
struct Made {
    desc: D3D12_RAYTRACING_GEOMETRY_DESC,
    /// The packed index buffer to decode: (host address and bias,
    /// triangles, corner swap, the title's address).
    decode: Option<((u64, u64), u32, bool, u64)>,
    /// The quantised positions to decode: (host address and bias of the
    /// header, stride, the title's address of the vertices).
    positions: Option<((u64, u64), u32, u64)>,
    /// Ours: the title's indices to clamp (host address, triangles,
    /// vertices, 4-byte indices).
    clamp: Option<(u64, u32, u32, bool)>,
    /// Ours: format-6 vertices to sanitise (host address, vertices, stride).
    sane: Option<(u64, u32, u32)>,
    /// Its transform (title address, the 48 bytes there now).
    transform: Option<(u64, [u32; 12])>,
    /// What an update of it must keep.
    key: GeomKey,
}

/// A geometry description (56 bytes) at `g` in host form ([`describe`], with
/// the build's addresses).
fn geometry(g: u64, copies: &mut Copies) -> Result<Made, Refusal> {
    let Described { mut desc, index_format, vertex_format, transform, indices, vertices, ib, vb, stride, swap } =
        describe(g, 0)?;
    let comp = component(vertex_format).ok_or(Refusal::VertexFormat)?;
    let mut copy_of = |at: u64, len: u64| -> Result<u64, Refusal> {
        let c = crate::shadow::find(at, len).ok_or(Refusal::NoCopy)?;
        if c.left(at) < len {
            return Err(Refusal::NoCopy);
        }
        let gpu = c.gpu(at);
        copies.push((c, at, len));
        Ok(gpu)
    };
    // The title's bytes now: it wrote them before the call and does not
    // again while the record is in use.
    let transform_bytes =
        if transform != 0 { Some((transform, read::<[u32; 12]>(transform).ok_or(Refusal::Unreadable)?)) } else { None };
    // Vertex format 16, the console's quantised position ([`POSITIONS`]):
    // its header, before the vertex buffer, is read with the vertices from
    // the same host copy.
    let quantised = vertex_format == 16;
    let mut positions = None;
    let mut sane = None;
    let vertex_gpu = if vertices > 0 {
        let len = u64::from(vertices - 1) * stride + vertex_bytes(vertex_format);
        let gpu = if quantised {
            let header = vb.checked_sub(HEADER).ok_or(Refusal::Header)?;
            // Readable title memory: a page that is not reads as zeros in a
            // copy. A piece's address is not memory: its system copy is read
            // (`crate::pieces`), and a header outside the vertex buffer's
            // piece is counted.
            crate::pieces::header(header, vb);
            read::<[u32; 8]>(crate::pieces::readable(header, HEADER, crate::pieces::Reader::Header))
                .ok_or(Refusal::Header)?;
            copy_of(header, HEADER + len)? + HEADER
        } else {
            copy_of(vb, len)?
        };
        if gpu % comp != 0 {
            return Err(Refusal::Alignment);
        }
        if quantised {
            let header = gpu - HEADER;
            // (the decoded buffer's address is set when it is made)
            positions = Some(((header & !15, header & 15), stride as u32, vb));
            0
        } else if vertex_format == 6 {
            // (the sanitised buffer's address is set when it is made)
            sane = Some((gpu, vertices, stride as u32));
            0
        } else {
            gpu
        }
    } else {
        0
    };
    let (clamp, decode) = match index_format {
        0 => (None, None),
        57 | 42 => {
            let size = if index_format == 57 { 2 } else { 4 };
            let gpu = copy_of(ib, u64::from(indices) * size)?;
            if gpu % size != 0 {
                return Err(Refusal::Alignment);
            }
            // (the clamped buffer's address is set when it is made)
            (Some((gpu, indices / 3, vertices, size == 4)), None)
        }
        // 53 ([`describe`] takes no other)
        _ => {
            let len = packed_indices(ib);
            if len == 0 {
                return Err(Refusal::Unreadable);
            }
            let gpu = copy_of(ib, len)?;
            if gpu % 4 != 0 {
                return Err(Refusal::Alignment);
            }
            // (the decoded buffer's address is set when it is made)
            (None, Some(((gpu & !15, gpu & 15), indices / 3, swap, ib)))
        }
    };
    // SAFETY: triangle descriptions (`describe` makes only those).
    let key = unsafe {
        let t = &mut desc.Anonymous.Triangles;
        t.Transform3x4 = 0;
        t.IndexBuffer = 0;
        t.VertexBuffer.StartAddress = vertex_gpu;
        GeomKey {
            kind: desc.Type.0,
            flags: desc.Flags.0,
            index_format: t.IndexFormat.0,
            index_count: t.IndexCount,
            vertex_format: t.VertexFormat.0,
            vertex_count: t.VertexCount,
            transform: transform != 0,
            index_buffer: if index_format != 0 { ib } else { 0 },
        }
    };
    Ok(Made { desc, decode, positions, clamp, sane, transform: transform_bytes, key })
}

/// The bytes of an index buffer in the console's packed format (DXGI format
/// 53 in a geometry description), at `ib`, as the builder's triangle loaders
/// read it: a 12-byte header whose first dword's low 17 bits count 16-byte
/// block records after it, then a dword per triangle (the second header
/// dword counts them), then 16-bit indices, which a block record places at up
/// to 2 x 0x1FFFF bytes and a triangle's dword up to 254 bytes further. The
/// end is taken from the block records (at most 4096 read); 0 if the header
/// cannot be read. The bytes are read from the system copy of a piece's
/// address. (CNF-Larp `larp-gpu/src/bvh.rs` `packed_indices`.)
fn packed_indices(ib: u64) -> u64 {
    // A piece's address is not memory: its system copy is read (`crate::pieces`).
    let ib = crate::pieces::readable(ib, 12, crate::pieces::Reader::PackedIndices);
    let (Some(d0), Some(d1)) = (read::<u32>(ib), read::<u32>(ib + 4)) else {
        return 0;
    };
    let blocks = u64::from(d0 & 0x1FFFF);
    let triangles = 12 + 16 * blocks;
    let indices = triangles + 4 * u64::from(d1);
    let mut furthest = 0u64;
    let mut records = vec![0u8; (blocks.min(4096) * 16) as usize];
    if !records.is_empty() && crate::host::read_into((ib + 12) as *const u8, &mut records) {
        for r in records.chunks_exact(16) {
            let x = u32::from_le_bytes([r[0], r[1], r[2], r[3]]);
            let y = u32::from_le_bytes([r[4], r[5], r[6], r[7]]);
            furthest = furthest.max(u64::from(((x << 2) & 0x1_0000) | (y & 0xFFFF)));
        }
    } else {
        furthest = 0x1FFFF;
    }
    indices + 2 * furthest + 256 + 4
}

/// Puts the jobs' transforms in `l`'s upload memory, 48 bytes each (on 16
/// bytes, as D3D12 asks), and points their geometries' `Transform3x4` there.
/// Without upload memory the jobs that have transforms are taken out
/// (counted: no buffer) and their structures lose any host structure.
fn place_transforms(l: &HostList, jobs: &mut Vec<Job>) {
    let n: usize = jobs.iter().map(|j| j.transforms.len()).sum();
    if n == 0 {
        return;
    }
    let Some((gpu, data)) = l.scratch(48 * n as u64) else {
        add(C_NO_MEMORY, 1);
        let mut m = map();
        jobs.retain(|j| {
            if j.transforms.is_empty() {
                return true;
            }
            m.as_mut().and_then(|m| gone(m, j.dest));
            false
        });
        return;
    };
    let mut at = 0u64;
    for job in jobs.iter_mut() {
        for &(g, _, bytes) in &job.transforms {
            // SAFETY: `data` maps `48 * n` bytes of upload memory the list
            // holds until it is reset; `at` stays below that.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr().cast::<u8>(), data.add(at as usize), 48) };
            job.geometries[g].Anonymous.Triangles.Transform3x4 = gpu + at;
            at += 48;
        }
    }
    add(C_TRANSFORMS, n as u64);
}

/// `DARNER_HW_RT_INPLACE_DECODE=cpu` ([`decode_cpu`]): the jobs' packed
/// index buffers and quantised positions decoded on the CPU by `super`'s
/// decoders into `l`'s upload memory, their geometries pointed there and
/// their card passes taken out. A geometry the CPU cannot decode keeps its
/// card pass (counted), as do all of them when there is no upload memory.
fn cpu_decode(l: &HostList, jobs: &mut [Job]) {
    let mut stage: Vec<u8> = Vec::new();
    // (job, geometry, offset in the stage, indices (else positions))
    let mut done: Vec<(usize, usize, u64, bool)> = Vec::new();
    for (k, job) in jobs.iter().enumerate() {
        for &(g, _, triangles, swap, vertices, ib) in &job.decodes {
            match cpu_indices(ib, triangles, vertices, swap, &mut stage) {
                Some(at) => done.push((k, g, at, true)),
                None => add(C_CPU_FAILED, 1),
            }
        }
        for &(g, _, vertices, stride, vb) in &job.positions {
            match cpu_positions(vb, vertices, stride, &mut stage) {
                Some(at) => done.push((k, g, at, false)),
                None => add(C_CPU_FAILED, 1),
            }
        }
    }
    if done.is_empty() {
        return;
    }
    let Some((gpu, data)) = l.scratch(stage.len() as u64) else {
        add(C_CPU_FAILED, done.len() as u64);
        return;
    };
    // SAFETY: `data` maps `stage.len()` bytes of upload memory the list holds
    // until it is reset.
    unsafe { std::ptr::copy_nonoverlapping(stage.as_ptr(), data, stage.len()) };
    for (k, g, at, indices) in done {
        let job = &mut jobs[k];
        if indices {
            job.geometries[g].Anonymous.Triangles.IndexBuffer = gpu + at;
            job.decodes.retain(|d| d.0 != g);
            add(C_CPU_INDICES, 1);
        } else {
            job.geometries[g].Anonymous.Triangles.VertexBuffer.StartAddress = gpu + at;
            job.positions.retain(|p| p.0 != g);
            add(C_CPU_POSITIONS, 1);
        }
    }
}

/// The packed index buffer at the title's `ib` decoded on the CPU into
/// `stage` (`super::decode_title_meshlet_ib`: 16-bit indices, a triangle
/// naming a vertex at or past `vertices` 0 0 0, corners 0 and 2 swapped with
/// `swap`), `triangles` whole triangles (those past the buffer's 0 0 0, as
/// [`DECODE`] writes them, so the count the prebuild was told stands): the
/// offset in `stage`; `None` where it cannot be read.
fn cpu_indices(ib: u64, triangles: u32, vertices: u32, swap: bool, stage: &mut Vec<u8>) -> Option<u64> {
    let len = packed_indices(ib);
    if len == 0 || triangles == 0 {
        return None;
    }
    // (a piece's address is not memory: its system copy is read, as
    // [`packed_indices`] reads the header)
    let at = crate::pieces::readable(ib, 12, crate::pieces::Reader::PackedIndices);
    if !at.is_multiple_of(4) {
        return None;
    }
    let (off, _) = super::decode_title_meshlet_ib(at, triangles * 3, vertices, swap, stage)?;
    let end = (off + u64::from(triangles) * 6) as usize;
    if stage.len() < end {
        stage.resize(end, 0);
    }
    Some(off)
}

/// The quantised positions (vertex format 16) at the title's `vb` decoded on
/// the CPU into `stage` (`super::decode_title_quant24_vb`: R32G32B32_FLOAT,
/// a position not finite or farther than 1e10 NaN): the offset in `stage`;
/// `None` where they cannot be read.
fn cpu_positions(vb: u64, vertices: u32, stride: u32, stage: &mut Vec<u8>) -> Option<u64> {
    let header = vb.checked_sub(HEADER)?;
    if vertices == 0 {
        return None;
    }
    // (a piece's address is not memory: its system copy is read, as
    // [`geometry`] reads the header)
    let at = crate::pieces::readable(header, HEADER, crate::pieces::Reader::Header) + HEADER;
    super::decode_title_quant24_vb(at, vertices, u64::from(stride), stage).map(|d| d.0)
}

/// The bottom levels named by the `count` instance descriptions at the
/// title's `at` ([`instance_names`]); none where they cannot be read.
fn instances_named(at: u64, count: u32) -> Vec<u64> {
    if at == 0 || count == 0 {
        return Vec::new();
    }
    let mut bytes = vec![0u8; count as usize * 64];
    if !crate::host::read_into(at as *const u8, &mut bytes) {
        return Vec::new();
    }
    instance_names(&bytes)
}

/// Records `jobs` into the title's list `list`: the copies they read brought
/// up to date, then [`record_jobs`].
fn record(list: crate::object::This, jobs: Vec<Job>, copies: Copies, rehydrate: bool) {
    if jobs.is_empty() {
        return;
    }
    let jobs = Carried(jobs);
    let recorded = crate::list::external(
        list,
        Box::new(move |l: &HostList| {
            let Some(mgr) = super::manager() else { return false };
            for (copy, at, len) in &copies {
                copy.refresh(l, *at, *len);
            }
            record_jobs(mgr, l, jobs.0, rehydrate)
        }),
    );
    if !recorded {
        add(C_NO_LIST, 1);
    }
}

/// A piece of a call's lease of card memory ([`super::HwRtManager::lease`]):
/// the offsets handed out on 256 bytes.
struct Carve {
    base: u64,
    used: u64,
}

impl Carve {
    fn take(&mut self, len: u64) -> u64 {
        let at = self.base + self.used;
        self.used += len.max(1).next_multiple_of(256);
        at
    }
}

/// Takes the next entry for a job index from an index-sorted table list.
#[inline]
fn next_indexed<'a, T>(items: &'a [(usize, T)], cursor: &mut usize, index: usize) -> Option<&'a T> {
    while items.get(*cursor).is_some_and(|(at, _)| *at < index) {
        *cursor += 1;
    }
    let (at, item) = items.get(*cursor)?;
    if *at != index {
        return None;
    }
    *cursor += 1;
    Some(item)
}

#[cfg(test)]
mod indexed_table_tests {
    use super::next_indexed;

    #[test]
    fn sorted_cursor_matches_linear_lookup_for_sparse_indices() {
        let tables = [(1usize, 10usize), (4, 40), (7, 70)];
        let mut cursor = 0;

        for index in 0..9 {
            let expected = tables.iter().find(|(at, _)| *at == index).map(|(_, value)| value);
            assert_eq!(next_indexed(&tables, &mut cursor, index), expected);
        }
        assert_eq!(cursor, tables.len());
    }
}

/// [`record`] on the host list `l`; whether a pass of ours ran (the title's
/// binding is set again after it).
fn record_jobs(mgr: &super::HwRtManager, l: &HostList, mut jobs: Vec<Job>, rehydrate: bool) -> bool {
    let _span = crate::timeline::span("hwrt larp: host structure builds recorded");
    let Ok(l4) = l.list.cast::<ID3D12GraphicsCommandList4>() else { return false };
    let Some(ready) = passes() else { return false };
    if rehydrate && over() == Over::Skip {
        // (`DARNER_HW_RT_INPLACE_REHYDRATE_OVER=skip`: the structure standing
        // there stays, and nothing is recorded for it)
        let m = map_read();
        let before = jobs.len();
        jobs.retain(|j| {
            let standing = m.as_ref().and_then(|m| m.get(&j.dest)).map(|s| (s.top, s.size, s.lease.is_some()));
            rehydrate_place(Over::Skip, standing, j.top, j.info.ResultDataMaxSizeInBytes) != Place::Skip
        });
        add(C_OVER_SKIPPED, (before - jobs.len()) as u64);
    }
    place_transforms(l, &mut jobs);
    if jobs.is_empty() {
        return false;
    }
    if decode_cpu() {
        cpu_decode(l, &mut jobs);
    }
    let mut passes = false;
    // The buffers our passes wrote: made readable by the builds before them,
    // unordered access again after (they are leases).
    let mut written: Vec<ID3D12Resource> = Vec::new();
    // Decoded indices ([`decoded_indices`]) and positions (12 bytes a vertex),
    // and (ours) the title's indices clamped and format-6 vertices
    // sanitised: one lease for the call.
    let inputs: u64 = jobs
        .iter()
        .flat_map(|j| {
            let decodes = j.decodes.iter().map(|d| decoded_indices(d.2));
            let positions = j.positions.iter().map(|p| (u64::from(p.2) * 12).max(1).next_multiple_of(256));
            let clamps = j.clamps.iter().map(|c| (u64::from(c.2) * 12).max(1).next_multiple_of(256));
            let sanes = j.sanes.iter().map(|s| (u64::from(s.2) * 12).max(1).next_multiple_of(256));
            decodes.chain(positions).chain(clamps).chain(sanes)
        })
        .sum();
    if inputs > 0
        && let Some((out, base)) = mgr.lease(l, inputs)
    {
        let mut carve = Carve { base, used: 0 };
        if jobs.iter().any(|j| !j.decodes.is_empty()) {
            ready.decode.bind(l);
        }
        for job in &mut jobs {
            for &(g, (source, bias), triangles, swap, vertices, _) in &job.decodes {
                let at = carve.take(decoded_indices(triangles));
                // SAFETY: an open list, live buffers (the copy is held by the list).
                unsafe {
                    let constants = [triangles, u32::from(swap), bias as u32, vertices];
                    l.list.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
                    l.list.SetComputeRootShaderResourceView(1, source);
                    l.list.SetComputeRootUnorderedAccessView(2, at);
                    l.list.Dispatch(triangles.div_ceil(2).div_ceil(64).max(1), 1, 1);
                }
                job.geometries[g].Anonymous.Triangles.IndexBuffer = at;
                add(C_DECODED, 1);
            }
        }
        if jobs.iter().any(|j| !j.positions.is_empty()) {
            ready.positions.bind(l);
        }
        for job in &mut jobs {
            for &(g, (source, bias), vertices, stride, _) in &job.positions {
                let at = carve.take(u64::from(vertices) * 12);
                // SAFETY: an open list, live buffers (the copy is held by the list).
                unsafe {
                    let constants = [vertices, stride, bias as u32, 0];
                    l.list.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
                    l.list.SetComputeRootShaderResourceView(1, source);
                    l.list.SetComputeRootUnorderedAccessView(2, at);
                    l.list.Dispatch(vertices.div_ceil(64).max(1), 1, 1);
                }
                job.geometries[g].Anonymous.Triangles.VertexBuffer.StartAddress = at;
                add(C_POSITIONS, 1);
                add(C_POSITION_VERTICES, u64::from(vertices));
            }
        }
        for job in &mut jobs {
            for &(g, source, triangles, vertices, wide) in &job.clamps {
                let at = carve.take(u64::from(triangles) * 12);
                mgr.sanitize(&l4, &mgr.clamp_ib_pso, source, at, triangles, vertices, u32::from(wide));
                job.geometries[g].Anonymous.Triangles.IndexBuffer = at;
                add(C_CLAMPED, 1);
            }
            for &(g, source, vertices, stride) in &job.sanes {
                let at = carve.take(u64::from(vertices) * 12);
                mgr.sanitize(&l4, &mgr.copy_vb_pso, source, at, vertices, stride, 3);
                job.geometries[g].Anonymous.Triangles.VertexBuffer.StartAddress = at;
                add(C_SANITISED, 1);
            }
        }
        passes = true;
        written.push(out);
    } else if inputs > 0 {
        // No buffer: the structures with inputs to decode, indices or
        // format-6 vertices get none.
        add(C_NO_MEMORY, 1);
        jobs.retain(|j| {
            if j.decodes.is_empty() && j.positions.is_empty() && j.clamps.is_empty() && j.sanes.is_empty() {
                return true;
            }
            map().as_mut().and_then(|m| gone(m, j.dest));
            false
        });
    }
    // Top levels: the instances with host addresses, and (with a pool) each
    // instance's copy in the top level's instance array.
    let copies = ready.copies.as_ref();
    // (Entries stay in job-index order for the cursor below.)
    type InstanceTable = (u64, Arc<Holds>, Arc<Vec<Arc<Range>>>);
    let mut tables: Vec<(usize, InstanceTable)> = Vec::new();
    for (k, job) in jobs.iter_mut().enumerate() {
        // (an empty top level has its array too: a list recorded while it was
        // empty binds it, and may run after a build with instances)
        if job.top && copies.is_some() {
            job.array = instance_array(job);
        }
        let Some((source, bias)) = job.instances else { continue };
        let array = job.array.clone();
        if copies.is_some() && array.is_none() {
            // No room for its instance array: the top level gets no host structure.
            continue;
        }
        let Some((out, out_gpu)) = mgr.lease(l, u64::from(job.count) * 64) else {
            add(C_NO_MEMORY, 1);
            continue;
        };
        let live = live();
        let (table, offsets, holds) = (&live.table, &live.offsets, live.holds.clone());
        let ranges = live.ranges.clone();
        let bytes = (table.len() as u64 * 8).max(16);
        let Some((table_gpu, data)) = l.scratch(bytes) else { continue };
        // SAFETY: `bytes` of upload memory the list holds; the table fits.
        unsafe { std::ptr::copy_nonoverlapping(table.as_ptr().cast::<u8>(), data, table.len() * 8) };
        let bytes = (offsets.len() as u64 * 4).max(16);
        let Some((offsets_gpu, data)) = l.scratch(bytes) else { continue };
        // SAFETY: `bytes` of upload memory the list holds; the offsets fit.
        unsafe { std::ptr::copy_nonoverlapping(offsets.as_ptr().cast::<u8>(), data, offsets.len() * 4) };
        ready.instances.bind(l);
        // (without a pool the pass writes no array: its view is the counts
        // buffer, which it does not touch then)
        let counts_gpu = ready.counts_gpu;
        let array_gpu = match (&array, copies) {
            (Some(array), Some(c)) => {
                l.hold(Box::new(array.clone()));
                c.gpu + array.at
            }
            _ => counts_gpu,
        };
        // SAFETY: an open list, live buffers.
        unsafe {
            let constants = [job.count, (table.len() / 2) as u32, bias, u32::from(copies.is_some())];
            l.list.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
            l.list.SetComputeRootShaderResourceView(1, source - u64::from(bias));
            l.list.SetComputeRootShaderResourceView(2, table_gpu);
            l.list.SetComputeRootShaderResourceView(3, offsets_gpu);
            l.list.SetComputeRootUnorderedAccessView(4, out_gpu);
            l.list.SetComputeRootUnorderedAccessView(5, counts_gpu);
            l.list.SetComputeRootUnorderedAccessView(6, array_gpu);
            // The array may be written again in place: after any dispatch on
            // this list that read it (a barrier on the pool it lies in, or
            // on the counts buffer its view is without one; ported from larp
            // (larpcity), commit 5b29228).
            match copies {
                _ if full_barriers() => crate::barstat::rb(&l.list, &full()),
                Some(c) => crate::barstat::rb(&l.list,&[crate::host::uav_barrier(&c._pool)]),
                None => crate::barstat::rb(&l.list,&[crate::host::uav_barrier(&ready.counts)]),
            }
            l.list.Dispatch(job.count.div_ceil(64), 1, 1);
        }
        l.keep(&ready.counts);
        if array.is_some() {
            pos(X_ARRAYS, 1);
        }
        passes = true;
        tables.push((k, (out_gpu, holds, ranges)));
        written.push(out);
    }
    let readable = |to: bool| -> Vec<D3D12_RESOURCE_BARRIER> {
        let (a, b) = (D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
        written.iter().map(|w| if to { transition(w, a, b) } else { transition(w, b, a) }).collect()
    };
    // The builds.
    let mut descs = Vec::new();
    // Each build's scratch: the title's (a host address) or a range of our
    // lease (an offset in it).
    let mut scratch_at: Vec<Result<u64, u64>> = Vec::new();
    let mut scratch_len = 0u64;
    // A qword of the call's post-build buffer for each structure built with
    // ALLOW_COMPACTION (one taken by a structure skipped below stays unused).
    let post = {
        let compactable = jobs.iter().filter(|j| j.flags & ALLOW_COMPACTION != 0).count() as u64;
        (compactable > 0).then(|| post_build(compactable)).flatten()
    };
    let mut slots = 0u32;
    // The top levels built for the first time: heap slots show them once
    // their list is submitted.
    let mut firsts: Vec<(u64, ID3D12Resource)> = Vec::new();
    // The bottom levels' copies to write (job, range).
    let mut writes: Vec<(usize, Arc<Range>)> = Vec::new();
    let mut table_cursor = 0;
    for (k, job) in jobs.iter_mut().enumerate() {
        let instances = next_indexed(&tables, &mut table_cursor, k);
        if job.top && job.count > 0 && copies.is_some() && job.array.is_none() {
            // No room for its instance array (counted).
            map().as_mut().and_then(|m| gone(m, job.dest));
            continue;
        }
        if job.top && job.count > 0 && instances.is_none() {
            Refusal::NoCopy.count();
            map().as_mut().and_then(|m| gone(m, job.dest));
            continue;
        }
        // The structure mapped there now, and what the build becomes over it
        // ([`plan`]): the map is not locked over the host's calls below.
        let update = job.flags & 0x20 != 0;
        let elsewhere = update && job.source_elsewhere();
        let (mapped, plan) = {
            let m = map_read();
            let s = m.as_ref().and_then(|m| m.get(&job.dest));
            let standing = s.map(|s| Standing { top: s.top, updatable: s.updatable, size: s.size, shape: &s.shape });
            let full = job.info.ResultDataMaxSizeInBytes;
            let plan = plan(checks(), job.top, update, &job.shape, elsewhere, standing, full, job.range);
            (s.map(|s| (s.top, s.updatable, s.size, s.resource.clone(), s.gpu, s.lease.clone())), plan)
        };
        let mut flags = job.flags;
        match plan {
            Plan::Update(_) => {}
            Plan::Full(_, why) => {
                flags &= !0x20;
                match why {
                    Some(Full::Without) => add(C_UPDATE_WITHOUT, 1),
                    Some(Full::Mismatch) => add(C_MISMATCH_FULL, 1),
                    None => {}
                }
                if job.refit {
                    add(C_REFIT_FULL, 1);
                }
            }
            Plan::Refused(why, writes) => {
                if job.refit {
                    add(C_REFIT_REFUSED, 1);
                }
                let what = match why {
                    Refused::SourceElsewhere => {
                        add(C_SOURCE_ELSEWHERE, 1);
                        ""
                    }
                    Refused::Mismatch => {
                        add(C_MISMATCH_REFUSED, 1);
                        "an update that does not match, a full build"
                    }
                    Refused::Larger if !update => "a build",
                    Refused::Larger if mapped.as_ref().is_some_and(|s| s.0 == job.top && s.1) => "an update",
                    Refused::Larger => "an update with no structure, a full build",
                };
                if why != Refused::SourceElsewhere {
                    larger(job.dest, writes, job.range.unwrap_or(0), what);
                }
                map().as_mut().and_then(|m| gone(m, job.dest));
                continue;
            }
        }
        let instance_descs = instances.map_or(0, |t| t.0);
        let inputs = host_inputs(job.top, flags, job.count, &job.geometries, instance_descs);
        let info = job.info;
        let updating = flags & 0x20 != 0;
        // (buffer, address, the structure's range of a slab) it is built into.
        // One the title allocated: at its destination, in its block. A
        // rehydrate's: into the mapped one's range where that is one and large
        // enough, else into a new range.
        // (`DARNER_HW_RT_INPLACE_STALE=1`: what a top level's instances name,
        // read with no lock of this module held)
        let named_raw = if job.top && stale_counted() { instances_named(job.instances_at, job.count) } else { Vec::new() };
        let w = if job.top && stale_counted() { windows() } else { None };
        // (`DARNER_HW_RT_INPLACE_REHYDRATE_OVER=beside`: never into the
        // mapped one's range: [`rehydrate_place`])
        let at_place = match &job.block {
            Some(block) => Some((block.clone(), job.dest, None)),
            None => {
                let standing = mapped.as_ref().map(|s| (s.0, s.2, s.5.is_some()));
                let need = info.ResultDataMaxSizeInBytes;
                match (rehydrate_place(over(), standing, job.top, need), mapped) {
                    (Place::Standing, Some(s)) => {
                        add(C_IN_PLACE, 1);
                        Some((s.3, s.4, s.5))
                    }
                    _ => {
                        if over() == Over::Beside && standing.is_some_and(|s| s.0 == job.top) {
                            add(C_OVER_BESIDE, 1);
                        }
                        Lease::take(need).map(|l| (l.resource.clone(), l.gpu, Some(Arc::new(l))))
                    }
                }
            }
        };
        // In a reserved block ([`reserved`]): the span of the bytes the build
        // writes, taken now, with no lock of this module held (it may make a
        // heap), so that they are mapped ahead of the submission this list
        // goes in: a chunk is mapped before the first build into it. Where no
        // heap memory can be had the build is refused (counted).
        let span = match (&job.sparse, span_bytes(plan)) {
            (Some((sparse, offset)), Some(bytes)) if at_place.is_some() => match sparse.span(*offset, bytes) {
                Some(span) => Some((Arc::new(span), bytes)),
                None => {
                    add(C_NO_MEMORY, 1);
                    map().as_mut().and_then(|m| gone(m, job.dest));
                    continue;
                }
            },
            _ => None,
        };
        let mut m = map();
        let m = m.get_or_insert_with(BTreeMap::new);
        let Some((resource, gpu, lease)) = at_place else {
            gone(m, job.dest);
            continue;
        };
        // (an update writes the bytes of the structure that stands now, which
        // the span must cover: another list recorded meanwhile may have built
        // a larger one there)
        if updating
            && let Some((_, bytes)) = &span
            && m.get(&job.dest).is_some_and(|s| s.size > *bytes)
        {
            add(C_UPDATE_WITHOUT, 1);
            gone(m, job.dest);
            continue;
        }
        let span = span.map(|(span, _)| span);
        // (with the checks: the structure an update was planned over still
        // stands, as it was, now the map is written: another list recorded
        // meanwhile, or a free of the title's, may have changed it)
        if updating
            && checks()
            && !m.get(&job.dest).is_some_and(|s| {
                s.top == job.top && s.updatable && s.shape.takes(&job.shape) && job.range.is_none_or(|r| s.size <= r)
            })
        {
            add(C_UPDATE_WITHOUT, 1);
            gone(m, job.dest);
            continue;
        }
        let need = if updating { info.UpdateScratchDataSizeInBytes } else { info.ScratchDataSizeInBytes };
        match job.scratch {
            // (an update made a full build by the switches: ours where the
            // title gave it an update's scratch)
            Some((_, range)) if need > range && job.refit => {
                add(C_REFIT_OWN_SCRATCH, 1);
                scratch_at.push(Err(scratch_len));
                scratch_len += need.max(1).next_multiple_of(256);
            }
            // (an update made a full build needs the full build's scratch,
            // more than the title gave it)
            Some((_, range)) if need > range => {
                add(C_SCRATCH_SHORT, 1);
                gone(m, job.dest);
                continue;
            }
            Some((at, _)) => scratch_at.push(Ok(at)),
            None => {
                scratch_at.push(Err(scratch_len));
                scratch_len += need.max(1).next_multiple_of(256);
            }
        }
        // (a range of a slab keeps its size; an update keeps the structure's)
        let size = match &lease {
            Some(l) => l.len,
            None if updating => m.get(&job.dest).map_or(info.ResultDataMaxSizeInBytes, |s| s.size),
            None => info.ResultDataMaxSizeInBytes,
        };
        l.keep(&resource);
        keep_span(l, &span);
        if let Some(lease) = &lease {
            l.hold(Box::new(lease.clone()));
        }
        let holds = instances.map(|t| t.1.clone());
        if let Some(h) = &holds {
            l.hold(Box::new(h.clone()));
        }
        let ranges = instances.map(|t| t.2.clone());
        if let Some(r) = &ranges {
            l.hold(Box::new(r.clone()));
        }
        // A bottom level's copy: in its own range again where its structure
        // is built in place (an update always is) and the range is large
        // enough, else in a new one. A top level built before keeps the range
        // it was built with, so a structure built in place whose copy moved is
        // read through its old copy until the next top-level build.
        let range = if job.top {
            job.array.clone()
        } else if copies.is_none() {
            None
        } else {
            let (len, triangles) = copy_len(&job.geometries);
            let own =
                m.get(&job.dest).filter(|s| s.gpu == gpu).and_then(|s| s.range.clone()).filter(|r| r.len >= len);
            let range = if triangles == 0 {
                None
            } else if let Some(own) = own {
                pos(X_IN_PLACE, 1);
                Some(own)
            } else {
                allocate(len, triangles, false)
            };
            if let Some(r) = &range {
                writes.push((k, r.clone()));
            }
            range
        };
        if job.top && job.block.is_some() && shown().insert(job.dest) {
            firsts.push((job.dest, resource.clone()));
        }
        // Its compacted size's qword.
        let compactable = flags & ALLOW_COMPACTION != 0;
        let slot = post.as_ref().filter(|_| compactable).map(|p| {
            slots += 1;
            (p.clone(), slots - 1)
        });
        let at = slot.as_ref().map(|s| s.1);
        if compacting() == Compaction::Full
            && let Some((p, s)) = &slot
        {
            // (`DARNER_HW_RT_INPLACE_COMPACT=full`: the whole size is the
            // compacted size the title is told; the card writes none)
            // SAFETY: the mapping of a buffer of at least `s + 1` qwords,
            // alive while `p` is; the card does not write it on this path.
            unsafe { std::ptr::write_volatile(p.data.cast::<u64>().add(*s as usize), size) };
            add(C_SIZES_WHOLE, 1);
        }
        // (an update keeps the full build's qword of the structure it updates,
        // and its own is its newest update's, [`Structure::compacted_size`])
        if updating && m.get(&job.dest).is_some_and(Structure::resized) {
            add(C_UPDATE_RESIZED, 1);
        }
        let (compacted, updated) =
            if updating { (m.get(&job.dest).and_then(|s| s.compacted.clone()), slot) } else { (slot, None) };
        // (an update keeps what its full build was made of)
        let shape = match m.get(&job.dest).filter(|_| updating) {
            Some(s) => s.shape.clone(),
            None => Arc::new(std::mem::take(&mut job.shape)),
        };
        // (the bottom levels named, as they stand now in the list's order)
        let names = (job.top && stale_counted()).then(|| {
            Arc::new(
                named_raw
                    .iter()
                    .filter_map(|&n| named(m, n, w, |s| !s.top).map(|(key, s, _)| (key, s.gpu, s.generation)))
                    .collect::<Vec<_>>(),
            )
        });
        put(
            m,
            job.dest,
            Structure {
                resource,
                gpu,
                size,
                lease,
                span,
                top: job.top,
                updatable: flags & 0x1 != 0,
                holds,
                range,
                ranges,
                compactable,
                compacted,
                updated,
                shape,
                generation: generation(),
                names,
            },
        );
        descs.push((
            D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                DestAccelerationStructureData: gpu,
                Inputs: inputs,
                SourceAccelerationStructureData: if updating { gpu } else { 0 },
                ScratchAccelerationStructureData: 0,
            },
            job.dest,
            k,
            at,
        ));
        let counter = match (rehydrate, job.top, updating) {
            (true, ..) => C_REHYDRATES,
            (_, true, _) => C_TOPS,
            (_, _, true) => C_UPDATES,
            _ => C_BUILDS,
        };
        add(counter, 1);
    }
    if descs.is_empty() {
        if !written.is_empty() {
            // SAFETY: an open list, live buffers in unordered access.
            unsafe { crate::barstat::rb(&l.list,&[uav_barrier()]) };
        }
        return passes;
    }
    // Our scratch, for a rehydrate call's builds (and a build whose title
    // scratch the card does not own).
    SCRATCH_MOST.fetch_max(scratch_len, Ordering::Relaxed);
    let base = if scratch_len == 0 {
        0
    } else {
        let Some((_, base)) = mgr.lease(l, scratch_len) else {
            // The structures stay unbuilt this time: they are taken out.
            add(C_NO_MEMORY, 1);
            let mut m = map();
            for (_, dest, ..) in &descs {
                m.as_mut().and_then(|m| gone(m, *dest));
            }
            if !written.is_empty() {
                // SAFETY: an open list, live buffers in unordered access.
                unsafe { crate::barstat::rb(&l.list,&[uav_barrier()]) };
            }
            return passes;
        };
        base
    };
    // One barrier for the builds: they read what shaders wrote earlier on
    // this list (skinned vertices, our passes).
    let mut before = if full_barriers() { Vec::from(full()) } else { vec![uav_barrier()] };
    before.extend(readable(true));
    if let Some(p) = &post {
        before.push(transition(&p.resource, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS));
    }
    // SAFETY: an open list; our leases are in unordered access, the
    // post-build buffer is new, in the common state.
    unsafe { crate::barstat::rb(&l4,&before) };
    // (a top level built after a bottom level of the same call, with no
    // barrier between them but with `DARNER_HW_RT_INPLACE_BARRIERS=full`)
    if descs.iter().skip_while(|d| jobs[d.2].top).any(|d| jobs[d.2].top) {
        add(C_MIXED, 1);
    }
    l.used_pipeline("[layer: host ray-tracing builds]");
    // The copies of the positions, from what the builds read.
    if let Some(c) = copies
        && !writes.is_empty()
    {
        write_copies(c, l, &jobs, &writes);
        passes = true;
    }
    // SAFETY: an open list; the structures, scratch and inputs live while
    // the list holds them; the geometry descriptions live through the calls.
    unsafe {
        // (the post-build buffer's GPU address: a live buffer)
        let post_gpu = post.as_ref().map_or(0, |p| p.resource.GetGPUVirtualAddress());
        for (i, ((desc, _, _, slot), at)) in descs.iter_mut().zip(&scratch_at).enumerate() {
            desc.ScratchAccelerationStructureData = match *at {
                Ok(title) => title,
                Err(offset) => base + offset,
            };
            // (`DARNER_HW_RT_INPLACE_COMPACT=full`: the size was written by the CPU)
            let info = slot.filter(|_| compacting() != Compaction::Full).map(|s| {
                D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC {
                    DestBuffer: post_gpu + 8 * u64::from(s),
                    InfoType: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_COMPACTED_SIZE,
                }
            });
            if i > 0 && full_barriers() {
                crate::barstat::rb(&l4, &full());
            }
            l4.BuildRaytracingAccelerationStructure(desc, info.as_ref().map(std::slice::from_ref));
        }
        let mut after = if full_barriers() { Vec::from(full()) } else { vec![uav_barrier()] };
        after.extend(readable(false));
        crate::barstat::rb(&l4,&after);
    }
    for (dest, resource) in firsts {
        show_from(l, dest, resource);
    }
    let answered: Vec<(usize, Option<u32>)> = descs.iter().map(|d| (d.2, d.3)).collect();
    give_sizes(l, post.as_ref(), &jobs, &answered);
    drop(jobs);
    passes
}

/// D3D12's (and the title's build descriptions') `ALLOW_COMPACTION` build
/// flag.
const ALLOW_COMPACTION: u32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION.0 as u32;

/// A [`PostBuild`] of `qwords` qwords, zeroed; `None` (counted: no buffer)
/// when it cannot be made, and then the call's structures have no compacted
/// size.
fn post_build(qwords: u64) -> Option<Arc<PostBuild>> {
    let made = crate::host::host().and_then(|h| h.shared_buffer_own(qwords * 8));
    let Some((resource, data)) = made else {
        add(C_NO_MEMORY, 1);
        return None;
    };
    crate::host::name(&resource, || "hardware ray tracing, in place:compacted sizes".into());
    // SAFETY: the mapping of a buffer of that many bytes.
    unsafe { std::ptr::write_bytes(data, 0, qwords as usize * 8) };
    Some(Arc::new(PostBuild { resource, data }))
}

/// The last answer of each post-build slot of the title's (its address): the
/// buffer holding the compacted size and the address of its qword in the
/// buffer's mapping. The title numbers the slots from 0 in every build call,
/// so at most its per-call limit of them exist. (Larp's `SLOTS`.)
static SLOTS: Mutex<BTreeMap<u64, (Arc<PostBuild>, u64)>> = Mutex::new(BTreeMap::new());

fn slots() -> std::sync::MutexGuard<'static, BTreeMap<u64, (Arc<PostBuild>, u64)>> {
    SLOTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The title copies `len` bytes from `from` to `to` on `l` (its
/// `CopyBufferRegion`, title addresses). True if `from` is a post-build slot
/// answered here ([`give_sizes`]): the title's copy of a compacted size into
/// the readback buffer its CPU reads. The host's size is stored at `to` when
/// `l` has run, in place of the copy: the slot's bytes in title memory are
/// not the answer when the copy is done at submission (they come back only
/// with the slot's landing, after the readback's copy has read them), and the
/// title sizes the compaction copy's destination by what it reads there.
/// (Ported from Larp's `size_copied`.)
pub(crate) fn size_copied(l: &HostList, to: u64, from: u64, len: u64) -> bool {
    if len != 8 || !made() {
        return false;
    }
    let Some((post, at)) = slots().get(&from).cloned() else { return false };
    l.defer_write(to as *mut u8, crate::queue::Written::From(at), 8);
    l.hold(Box::new(post));
    add(C_POST_COPIED, 1);
    true
}

/// After the builds of [`record_jobs`] on `l` (their post-build information
/// written into `post`, in unordered access), each title ask for a compacted
/// size of a structure built here (`built`: the job and its qword, if any) is
/// answered: the qword copied from `post` into the host copy of the title's
/// destination, declared written, so that a reader on the card has it there;
/// a destination with no copy has it stored in title memory when the list
/// has run. The title's own copy of the slot into its readback buffer, which
/// its CPU reads, is answered from the slot's record ([`SLOTS`],
/// [`size_copied`]).
fn give_sizes(l: &HostList, post: Option<&Arc<PostBuild>>, jobs: &[Job], built: &[(usize, Option<u32>)]) {
    if let Some(post) = post {
        // SAFETY: an open list; the buffer was written by this list's builds.
        unsafe {
            crate::barstat::rb(&l.list,&[
                transition(&post.resource, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE),
                uav_barrier(),
            ]);
        }
        l.keep(&post.resource);
        l.hold(Box::new(post.clone()));
    }
    for &(k, slot) in built {
        let job = &jobs[k];
        if job.posts.is_empty() {
            continue;
        }
        let (Some(post), Some(slot)) = (post, slot) else {
            // Built without ALLOW_COMPACTION, or the call's post-build buffer
            // could not be made.
            let why = if job.flags & ALLOW_COMPACTION == 0 { C_POST_UNFLAGGED } else { C_POST_NO_BUFFER };
            add(why, job.posts.len() as u64);
            continue;
        };
        for &dest in &job.posts {
            // The slot remembers its answer for the title's own copy of it
            // into the readback buffer its CPU reads ([`size_copied`]).
            let from = post.data as u64 + 8 * u64::from(slot);
            slots().insert(dest, (post.clone(), from));
            let Some(copy) = crate::shadow::find(dest, 8).filter(|c| c.left(dest) >= 8) else {
                // No host copy: the size is stored in title memory when the
                // list has run.
                l.defer_write(dest as *mut u8, crate::queue::Written::From(from), 8);
                add(C_POST_NO_COPY, 1);
                continue;
            };
            copy.refresh(l, dest, 8);
            copy.gpu_writes(l, dest, 8);
            l.keep(&copy.buffer);
            // SAFETY: an open list; both buffers live while the list holds
            // them; the copy goes back to the common state after (as `super`'s
            // answers leave it).
            unsafe {
                l.list.CopyBufferRegion(&copy.buffer, copy.offset(dest), &post.resource, 8 * u64::from(slot), 8);
                crate::barstat::rb(&l.list,&[transition(
                    &copy.buffer,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COMMON,
                )]);
            }
            add(C_POST_GIVEN, 1);
        }
    }
    // SAFETY: an open list.
    unsafe { crate::barstat::rb(&l.list,&[uav_barrier()]) };
}

/// Thread groups a pass of ours dispatches at most in x; its threads step by
/// the threads dispatched (D3D12's limit is 65535).
const MOST_GROUPS: u32 = 65535;

/// Records [`TRIANGLES`] for each bottom level of `writes` (its job in
/// `jobs`, its range): one dispatch a geometry, from the geometry
/// descriptions as the build takes them (the decoded indices and positions
/// in place of the console's formats).
fn write_copies(copies: &Positions, l: &HostList, jobs: &[Job], writes: &[(usize, Arc<Range>)]) {
    l.used_pipeline("[layer: position copies]");
    copies.triangles.bind(l);
    let align = |a: u64| (a & !15, (a & 15) as u32);
    for (k, range) in writes {
        let job = &jobs[*k];
        let geometries = job.geometries.len() as u32;
        let mut first = 0u32;
        for (g, d) in job.geometries.iter().enumerate() {
            let triangles = triangles_of(d);
            // SAFETY: triangle descriptions (`geometry` makes only those).
            let t = unsafe { d.Anonymous.Triangles };
            let index_size = match t.IndexFormat {
                DXGI_FORMAT_R16_UINT => 2,
                DXGI_FORMAT_R32_UINT => 4,
                _ => 0,
            };
            // (a view nothing reads, where a geometry has no such buffer: the
            // vertices', or the pool's)
            let any = if t.VertexBuffer.StartAddress != 0 { t.VertexBuffer.StartAddress } else { copies.gpu };
            let (vb, vbias) = align(any);
            let (ib, ibias) = align(if index_size != 0 && t.IndexBuffer != 0 { t.IndexBuffer } else { any });
            let (tf, tbias) = align(if t.Transform3x4 != 0 { t.Transform3x4 } else { any });
            let groups = triangles.div_ceil(64).clamp(1, MOST_GROUPS);
            let constants = [
                triangles,
                first,
                g as u32,
                geometries,
                t.VertexFormat.0 as u32,
                t.VertexBuffer.StrideInBytes as u32,
                t.VertexCount,
                vbias,
                index_size,
                ibias,
                u32::from(t.Transform3x4 != 0),
                tbias,
                groups * 64,
                0,
                0,
                0,
            ];
            // SAFETY: an open list; the inputs live while the list holds them
            // (their copies, the call's lease), the pool as long as the process.
            unsafe {
                l.list.SetComputeRoot32BitConstants(0, constants.len() as u32, constants.as_ptr().cast(), 0);
                l.list.SetComputeRootShaderResourceView(1, vb);
                l.list.SetComputeRootShaderResourceView(2, ib);
                l.list.SetComputeRootShaderResourceView(3, tf);
                l.list.SetComputeRootUnorderedAccessView(4, copies.gpu + range.at);
                l.list.Dispatch(groups, 1, 1);
            }
            first += triangles;
        }
        l.hold(Box::new(range.clone()));
        pos(X_WRITTEN, 1);
        pos(X_TRIANGLES, u64::from(first));
    }
}

fn uav_barrier() -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::ManuallyDrop::new(None) }),
        },
    }
}

// ---- our passes ----

/// A compute pass of ours.
struct Pass {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

impl Pass {
    fn bind(&self, l: &HostList) {
        // SAFETY: an open list; the objects live as long as the process.
        unsafe {
            l.list.SetComputeRootSignature(&self.root);
            l.list.SetPipelineState(&self.pso);
        }
    }
}

/// One of our passes, `source` (whose `main` carries its root signature)
/// compiled.
fn pass(device: &ID3D12Device, what: &str, source: &str) -> Option<Pass> {
    let code = match crate::host::compile(source, s!("main"), s!("cs_5_1")) {
        Ok(code) => code,
        Err(e) => {
            tracing::warn!(what, error = %e, "hardware ray tracing, in place:a pass of ours does not compile");
            return None;
        }
    };
    // SAFETY: the compiled code carries its root signature; it outlives the calls.
    let made = unsafe {
        device.CreateRootSignature::<ID3D12RootSignature>(0, &code).and_then(|root| {
            device
                .CreateComputePipelineState::<ID3D12PipelineState>(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                    ..Default::default()
                })
                .map(|pso| Pass { root, pso })
        })
    };
    match made {
        Ok(p) => Some(p),
        Err(e) => {
            tracing::warn!(what, error = %e, "hardware ray tracing, in place:a pass of ours has no pipeline");
            None
        }
    }
}

/// Our passes and the counts buffer, made once.
struct Passes {
    /// [`DECODE`].
    decode: Pass,
    /// [`POSITIONS`].
    positions: Pass,
    instances: Pass,
    /// Dword 0: instances that named no host structure (written by
    /// [`INSTANCES`], read for the report).
    counts: ID3D12Resource,
    /// The counts buffer's card address, read once (ported from larp
    /// (larpcity), commit da4376e).
    counts_gpu: u64,
    counts_data: usize,
    /// The positions' pool and its passes (`DARNER_HW_RT_POSITIONS_MB`).
    copies: Option<Positions>,
}

/// The positions' pool (in unordered access for good: it is written on some
/// lists and read on others, and no list knows at its recording what state
/// another left it in) and its passes.
struct Positions {
    /// The pool, held for the process's life (the passes and binds use `gpu`).
    _pool: ID3D12Resource,
    gpu: u64,
    /// Our pass that writes a bottom level's copy ([`TRIANGLES`]).
    triangles: Pass,
    /// Our pass that copies a range of the pool to another ([`COPY`]).
    copy: Pass,
}

/// The pool of `size` bytes and its passes; `None` (said) where they cannot
/// be made: then there are no copies and no arrays.
fn make_positions(mgr: &super::HwRtManager, size: u64) -> Option<Positions> {
    let made = (|| {
        let triangles = pass(&mgr.device, "triangle positions", TRIANGLES)?;
        let copy = pass(&mgr.device, "copies of positions", COPY)?;
        // With [`reserved`], a reserved buffer (chunks of [`POOL_CHUNK`], its
        // mapped chunks counted as the whole pool is, `OtherLocal`): a run uses
        // what its triangles need of it, and its offsets stay where they are.
        // Where one cannot be made it is made whole.
        let sparse = if reserved() {
            Sparse::reserved(
                size,
                POOL_CHUNK,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                Class::Positions,
                crate::cardledger::Kind::OtherLocal,
            )
        } else {
            None
        };
        let pool = match &sparse {
            Some(s) => {
                crate::host::note_buffer("hardware ray tracing, in place: the positions' pool", s.resource(), size);
                s.resource().clone()
            }
            None => {
                if reserved() {
                    crate::sparse::whole(Class::Positions);
                }
                super::create_default_buffer(
                    &mgr.device,
                    size,
                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                )
                .ok()?
            }
        };
        crate::host::name(&pool, || "hardware ray tracing, in place:the positions' pool".into());
        // SAFETY: a live buffer.
        let gpu = unsafe { pool.GetGPUVirtualAddress() };
        *ranges() = Some(Pool::new(size, sparse));
        Some(Positions { _pool: pool, gpu, triangles, copy })
    })();
    match &made {
        Some(_) => tracing::info!(mb = size >> 20, "hardware ray tracing, in place:the triangles' positions are copied into a pool"),
        None => tracing::warn!(
            mb = size >> 20,
            "hardware ray tracing, in place:the positions' pool or passes could not be made (its size: DARNER_HW_RT_POSITIONS_MB)"
        ),
    }
    made
}

// SAFETY: D3D12 objects are free-threaded; `counts_data` is a persistent
// mapping only read.
unsafe impl Send for Passes {}
// SAFETY: as above.
unsafe impl Sync for Passes {}

/// Dwords of the counts buffer.
const COUNTS_DWORDS: usize = 4;

fn passes() -> Option<&'static Passes> {
    static PASSES: OnceLock<Option<Passes>> = OnceLock::new();
    PASSES
        .get_or_init(|| {
            let mgr = super::manager()?;
            let decode = pass(&mgr.device, "packed indices", DECODE)?;
            let positions = pass(&mgr.device, "quantised positions", POSITIONS)?;
            let instances = pass(&mgr.device, "instances", INSTANCES)?;
            let (counts, data) = crate::host::host()?.shared_buffer_own(COUNTS_DWORDS as u64 * 4)?;
            crate::host::name(&counts, || "hardware ray tracing, in place: counts".into());
            // SAFETY: the mapping of a buffer of that many bytes.
            unsafe { std::ptr::write_bytes(data, 0, COUNTS_DWORDS * 4) };
            let copies = pool_bytes().and_then(|size| make_positions(mgr, size));
            // SAFETY: a live buffer, held for the process's life.
            let counts_gpu = unsafe { counts.GetGPUVirtualAddress() };
            Some(Passes { decode, positions, instances, counts, counts_gpu, counts_data: data as usize, copies })
        })
        .as_ref()
}

/// The instances that named no host structure, since the start (as the card
/// wrote it last).
fn instance_misses() -> u64 {
    // SAFETY: the persistent mapping of the counts buffer, written by the card.
    passes().map_or(0, |p| u64::from(unsafe { std::ptr::read_volatile(p.counts_data as *const u32) }))
}

/// The bytes [`DECODE`] writes for `triangles` triangles, on 256 bytes: 12 a
/// pair.
fn decoded_indices(triangles: u32) -> u64 {
    (u64::from(triangles.div_ceil(2)) * 12).next_multiple_of(256)
}

/// The console's packed index buffer (DXGI format 53) as 16-bit indices
/// (R16_UINT, what the title's prebuilds are told; an index is one of the
/// buffer's 16-bit values), in triangle order, one pair of triangles a
/// thread: the pair's six indices are three whole dwords at 12 bytes a pair,
/// so no two threads write one dword. The last pair of an odd count has a
/// second triangle of 0 0 0, past the build's index count. At `bias` bytes
/// into t0: a 12-byte header (dword 0 bits 16:0 the block records, dword 1
/// the triangle dwords), the 16-byte block records, a dword per triangle
/// (corners in bits 6:0, 13:7, 20:14, block in 31:21), then the 16-bit
/// indices; a block's base in indices is its record's dword 0 bit 14 << 16 |
/// dword 1 bits 15:0. A triangle past the triangle dwords is 0 0 0. `swap`:
/// corners 0 and 2 change places (the geometry's stride bit 15). Ours, added:
/// a triangle with a corner at or past `vertices` (when not 0) is 0 0 0.
const DECODE: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), UAV(u0)"
cbuffer C : register(b0) { uint triangles; uint swap; uint bias; uint vertices; };
ByteAddressBuffer ib : register(t0);
RWByteAddressBuffer outb : register(u0);
uint u16at(uint o) {
    uint a = bias + o;
    uint w = ib.Load(a & ~3u);
    return (w >> ((a & 2u) * 8u)) & 0xFFFFu;
}
uint3 corners(uint t, uint first, uint words) {
    if (t >= triangles || t >= words) return uint3(0u, 0u, 0u);
    uint tri = ib.Load(bias + first + 4u * t);
    uint2 rec = ib.Load2(bias + 12u + 16u * (tri >> 21));
    uint base = (((rec.x >> 14) & 1u) << 16) | (rec.y & 0xFFFFu);
    uint at = first + 4u * words;
    uint c0 = tri & 0x7Fu;
    uint c1 = (tri >> 7) & 0x7Fu;
    uint c2 = (tri >> 14) & 0x7Fu;
    if (swap != 0u) { uint c = c0; c0 = c2; c2 = c; }
    uint3 v = uint3(u16at(at + 2u * (base + c0)), u16at(at + 2u * (base + c1)), u16at(at + 2u * (base + c2)));
    if (vertices != 0u && (v.x >= vertices || v.y >= vertices || v.z >= vertices)) return uint3(0u, 0u, 0u);
    return v;
}
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint p = id.x;
    if (2u * p >= triangles) return;
    uint blocks = ib.Load(bias) & 0x1FFFFu;
    uint words = ib.Load(bias + 4u);
    uint first = 12u + 16u * blocks;
    uint3 a = corners(2u * p, first, words);
    uint3 b = corners(2u * p + 1u, first, words);
    outb.Store3(12u * p, uint3(a.x | (a.y << 16), a.z | (b.x << 16), b.y | (b.z << 16)));
}
"#;

/// Bytes of vertex format 16's header before the vertex buffer
/// ([`POSITIONS`]).
const HEADER: u64 = 32;

/// The console's vertex format 16, a quantised position of 8 bytes, as the
/// console's builder decodes it, written as R32G32B32_FLOAT for every vertex
/// of a geometry, one vertex a thread. [`HEADER`] bytes before the vertex
/// buffer (at `bias` bytes into t0): the offset (3 floats) and a mode dword,
/// then the scale (3 floats) at -16. A vertex is two dwords d0, d1 at the
/// stride's step: a = d0 bits 31:8, b = d1 bits 15:0 << 8 | d0 bits 7:0, c =
/// d1 bits 31:16, as unsigned integers; p = (a, b, c) * scale + offset per
/// component. The mode orders p's components as x, y, z: 0 (p2, p1, p0), 1
/// (p1, p2, p0), any other (p0, p1, p2). Ours, added: a position not finite
/// or farther than 1e10 becomes NaN (an inactive triangle).
const POSITIONS: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), UAV(u0)"
cbuffer C : register(b0) { uint vertices; uint stride; uint bias; uint unused; };
ByteAddressBuffer vb : register(t0);
RWByteAddressBuffer outb : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint v = id.x;
    if (v >= vertices) return;
    uint4 head = vb.Load4(bias);
    float3 offset = asfloat(head.xyz);
    float3 scale = asfloat(vb.Load3(bias + 16u));
    uint2 d = vb.Load2(bias + 32u + stride * v);
    float3 q = float3(float(d.x >> 8), float(((d.y & 0xFFFFu) << 8) | (d.x & 0xFFu)), float(d.y >> 16));
    float3 p = q * scale + offset;
    float3 o = head.w == 0u ? p.zyx : (head.w == 1u ? p.yzx : p);
    uint3 m = asuint(o) & 0x7FFFFFFFu;
    uint3 bits = (m.x > 0x501502F9u || m.y > 0x501502F9u || m.z > 0x501502F9u) ? uint3(0x7FC00000u, 0x7FC00000u, 0x7FC00000u) : asuint(o);
    outb.Store3(12u * v, bits);
}
"#;

/// The title's instance descriptions (64 bytes, the bottom level's title
/// address at +56) with that address replaced by its host structure's,
/// found in the table of (title, host) pairs sorted by title address, and
/// with the flags byte (+55) cut to the four D3D12 instance flags (the
/// title's can set 0xC0 there, which is no D3D12 flag). An instance whose
/// structure is not there gets mask 0 and no structure (it stays in its
/// place, so instance indices do not move), and is counted.
///
/// Beside the table, a dword an entry (t2), the pool offset of the entry's
/// copy or [`NONE`]; instance i's goes to dword i of the instance array (u2),
/// [`NONE`] for an instance that names no bottom level or one with no host
/// structure. Ours: only when `arrays` is not 0 (a pool is there).
const INSTANCES: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), SRV(t1), SRV(t2), UAV(u0), UAV(u1), UAV(u2)"
cbuffer C : register(b0) { uint count; uint entries; uint bias; uint arrays; };
ByteAddressBuffer src : register(t0);
ByteAddressBuffer table : register(t1);
ByteAddressBuffer copies : register(t2);
RWByteAddressBuffer outb : register(u0);
RWByteAddressBuffer misses : register(u1);
RWByteAddressBuffer arrayb : register(u2);
bool before(uint2 a, uint2 b) { return a.y < b.y || (a.y == b.y && a.x < b.x); }
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint i = id.x;
    if (i >= count) return;
    uint at = bias + 64u * i;
    uint4 d0 = src.Load4(at);
    uint4 d1 = src.Load4(at + 16u);
    uint4 d2 = src.Load4(at + 32u);
    uint4 d3 = src.Load4(at + 48u);
    // Of the flags byte only the four D3D12 instance flags: the title's can hold 0xC0.
    d3.y &= 0x0FFFFFFFu;
    uint2 blas = d3.zw;
    uint copy = 4294967295u;
    if (blas.x != 0u || blas.y != 0u) {
        uint lo = 0u;
        uint hi = entries;
        while (lo < hi) {
            uint mid = (lo + hi) / 2u;
            if (before(table.Load2(16u * mid), blas)) lo = mid + 1u; else hi = mid;
        }
        bool found = false;
        if (lo < entries) {
            uint2 k = table.Load2(16u * lo);
            found = k.x == blas.x && k.y == blas.y;
        }
        if (found) {
            d3.zw = table.Load2(16u * lo + 8u);
            if (arrays != 0u) copy = copies.Load(4u * lo);
        } else {
            d3.x &= 0x00FFFFFFu;
            d3.zw = uint2(0u, 0u);
            uint was;
            misses.InterlockedAdd(0, 1u, was);
        }
    }
    outb.Store4(64u * i, d0);
    outb.Store4(64u * i + 16u, d1);
    outb.Store4(64u * i + 32u, d2);
    outb.Store4(64u * i + 48u, d3);
    if (arrays != 0u) arrayb.Store(4u * i, copy);
}
"#;

/// A bottom level's copy of its triangles' positions ([`Range`]), one
/// geometry a dispatch, from the inputs its build reads: vertices at `vbias`
/// bytes into t0 (stride, count, the DXGI format the build takes: the decoded
/// format 16 is R32G32B32_FLOAT), indices at `ibias` into t1 (2 or 4 bytes;
/// 0: none, the vertices in threes), the Transform3x4 at `tbias` into t2
/// (when `transform`), into u0 from the range's start. A vertex is decoded as
/// D3D12 reads it: UNORM n / (2^b - 1), SNORM max(n / (2^(b-1) - 1), -1), a
/// two-component format's z 0, a fourth component not read. An index past
/// the vertices reads the last vertex (a root view has no bounds). Thread 0
/// writes the geometry's dword of the header (and the first geometry's the
/// count, the last's the total); the threads step by `threads`.
const TRIANGLES: &str = r#"
#define RS "RootConstants(num32BitConstants=16, b0), SRV(t0), SRV(t1), SRV(t2), UAV(u0)"
cbuffer C : register(b0) {
    uint triangles; uint first; uint geometry; uint geometries;
    uint format; uint stride; uint vertices; uint vbias;
    uint index_size; uint ibias; uint transform; uint tbias;
    uint threads; uint unused0; uint unused1; uint unused2;
};
ByteAddressBuffer vb : register(t0);
ByteAddressBuffer ib : register(t1);
ByteAddressBuffer tf : register(t2);
RWByteAddressBuffer outb : register(u0);
uint byte_at(uint a) { return (vb.Load(a & ~3u) >> ((a & 3u) * 8u)) & 0xFFu; }
uint half_at(uint a) { return (vb.Load(a & ~3u) >> ((a & 2u) * 8u)) & 0xFFFFu; }
float unorm16(uint h) { return float(h) / 65535.0; }
float snorm16(uint h) { return max(float(asint(h << 16u) >> 16) / 32767.0, -1.0); }
float unorm8(uint b) { return float(b) / 255.0; }
float snorm8(uint b) { return max(float(asint(b << 24u) >> 24) / 127.0, -1.0); }
float3 vertex(uint v) {
    uint a = vbias + stride * min(v, vertices - 1u);
    if (format == 6u) return asfloat(vb.Load3(a));
    if (format == 10u) return f16tof32(uint3(half_at(a), half_at(a + 2u), half_at(a + 4u)));
    if (format == 34u) return float3(f16tof32(uint2(half_at(a), half_at(a + 2u))), 0.0);
    if (format == 13u) return float3(snorm16(half_at(a)), snorm16(half_at(a + 2u)), snorm16(half_at(a + 4u)));
    if (format == 37u) return float3(snorm16(half_at(a)), snorm16(half_at(a + 2u)), 0.0);
    if (format == 11u) return float3(unorm16(half_at(a)), unorm16(half_at(a + 2u)), unorm16(half_at(a + 4u)));
    if (format == 35u) return float3(unorm16(half_at(a)), unorm16(half_at(a + 2u)), 0.0);
    if (format == 24u) {
        uint w = vb.Load(a);
        return float3(float(w & 0x3FFu), float((w >> 10) & 0x3FFu), float((w >> 20) & 0x3FFu)) / 1023.0;
    }
    if (format == 28u) return float3(unorm8(byte_at(a)), unorm8(byte_at(a + 1u)), unorm8(byte_at(a + 2u)));
    if (format == 31u) return float3(snorm8(byte_at(a)), snorm8(byte_at(a + 1u)), snorm8(byte_at(a + 2u)));
    if (format == 49u) return float3(unorm8(byte_at(a)), unorm8(byte_at(a + 1u)), 0.0);
    if (format == 51u) return float3(snorm8(byte_at(a)), snorm8(byte_at(a + 1u)), 0.0);
    return float3(0.0, 0.0, 0.0);
}
uint index_of(uint k) {
    if (index_size == 0u) return k;
    if (index_size == 2u) {
        uint a = ibias + 2u * k;
        return (ib.Load(a & ~3u) >> ((a & 2u) * 8u)) & 0xFFFFu;
    }
    return ib.Load(ibias + 4u * k);
}
float3 placed(float3 p, float4 r0, float4 r1, float4 r2) {
    if (transform == 0u) return p;
    return float3(dot(r0.xyz, p) + r0.w, dot(r1.xyz, p) + r1.w, dot(r2.xyz, p) + r2.w);
}
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x == 0u) {
        if (geometry == 0u) outb.Store(0u, geometries);
        outb.Store(4u + 4u * geometry, first);
        if (geometry + 1u == geometries) outb.Store(8u + 4u * geometry, first + triangles);
    }
    // The transform is the dispatch's: read once, not per vertex.
    float4 r0 = float4(0.0, 0.0, 0.0, 0.0);
    float4 r1 = float4(0.0, 0.0, 0.0, 0.0);
    float4 r2 = float4(0.0, 0.0, 0.0, 0.0);
    if (transform != 0u && id.x < triangles) {
        r0 = asfloat(tf.Load4(tbias));
        r1 = asfloat(tf.Load4(tbias + 16u));
        r2 = asfloat(tf.Load4(tbias + 32u));
    }
    uint area = 4u * (geometries + 2u);
    for (uint t = id.x; t < triangles; t += threads) {
        float3 p0 = placed(vertex(index_of(3u * t)), r0, r1, r2);
        float3 p1 = placed(vertex(index_of(3u * t + 1u)), r0, r1, r2);
        float3 p2 = placed(vertex(index_of(3u * t + 2u)), r0, r1, r2);
        uint at = area + 36u * (first + t);
        outb.Store3(at, asuint(p0));
        outb.Store3(at + 12u, asuint(p1));
        outb.Store3(at + 24u, asuint(p2));
    }
}
"#;

/// A range of the pool copied to another: `quads` 16-byte units from byte
/// `source` to byte `dest` of u0, the threads stepping by `threads`.
const COPY: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), UAV(u0)"
cbuffer C : register(b0) { uint source; uint dest; uint quads; uint threads; };
RWByteAddressBuffer pool : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    for (uint q = id.x; q < quads; q += threads) {
        pool.Store4(dest + 16u * q, pool.Load4(source + 16u * q));
    }
}
"#;

// ---- the report ----

/// The census's totals ([`super::census::Totals`]) on this path: bottom
/// levels built (builds and rehydrates), updated, top levels built, nothing
/// deferred, evicted or rebuilt (none is), top-level look-ups that found no
/// host structure, compaction copies and their bytes before and after
/// (none deferred), the bytes of structure memory alive (blocks and slabs;
/// of a reserved block, its chunks with memory).
pub(crate) fn census_totals() -> super::census::Totals {
    let (_, arena, _, other) = block_counts();
    let (_, _, _, slabs) = slab_counts();
    let (arena, other) = if reserved() {
        let held = crate::sparse::held_now(Class::Structures).held;
        (arena + other - reserved_block_bytes().min(arena + other), held)
    } else {
        (arena, other)
    };
    super::census::Totals {
        counts: [
            got(C_BUILDS) + got(C_REHYDRATES),
            got(C_UPDATES),
            got(C_TOPS),
            0,
            0,
            0,
            got(C_BOUND_EMPTY),
            got(C_COMPACTED),
            got(C_COMPACTED_FROM),
            got(C_COMPACTED_TO),
            0,
        ],
        waiting: 0,
        bytes: arena + other + slabs,
        compacting: true,
        awaiting: 0,
    }
}

/// The lines of the log every five seconds.
pub(crate) fn report_line() {
    let (arena_n, arena, other_n, other) = block_counts();
    let (leases, leased, slab_n, slab_bytes) = slab_counts();
    let structures = map_read().as_ref().map_or((0, 0), |m| m.values().fold((0, 0), |(b, t), s| if s.top { (b, t + 1) } else { (b + 1, t) }));
    tracing::info!(
        "hardware ray tracing, in place:calls build {} rehydrate {} copy {}; built {} updated {} rehydrated {} top levels {} \
         copies {}; live {} bottom {} top; updates without a structure {}; updates made full builds by mismatch {}, \
         refused by mismatch {}, source elsewhere {} (checks {}); rehydrates over a structure {}; prebuilds \
         bottom {} top {} (with a stream {}); bound host {} (through window B {}) empty {} (no name {}, naming no top \
         level {}, first build not submitted {}); instances naming no host structure {}; tables {}",
        got(C_CALL_BUILDS),
        got(C_CALL_REHYDRATES),
        got(C_CALL_COPIES),
        got(C_BUILDS),
        got(C_UPDATES),
        got(C_REHYDRATES),
        got(C_TOPS),
        got(C_COPIES),
        structures.0,
        structures.1,
        got(C_UPDATE_WITHOUT),
        got(C_MISMATCH_FULL),
        got(C_MISMATCH_REFUSED),
        got(C_SOURCE_ELSEWHERE),
        if checks() { "on" } else { "off" },
        got(C_REHYDRATE_OVER),
        got(C_PREBUILD_BOTTOM),
        got(C_PREBUILD_TOP),
        got(C_PREBUILD_STREAM),
        got(C_BOUND_HOST),
        got(C_BOUND_MOVED),
        got(C_BOUND_EMPTY),
        got(C_BOUND_NONE),
        got(C_BOUND_UNMAPPED),
        got(C_BOUND_UNSHOWN),
        instance_misses(),
        TABLES.load(Ordering::Relaxed),
    );
    tracing::info!(
        "hardware ray tracing, in place,memory: blocks made {} released {} (title's own {}), arena {arena_n} ({} MB), others \
         {other_n} ({} MB); slabs {slab_n} ({} MB) made {} released {}, {leases} ranges ({} MB); set aside {}; the \
         title's failed allocations {}; refused larger {} (copies {}) unplaced {}; frees: ended {} none there {} neither \
         {}; ended with streamed memory {} (unleased {}); scratch none {} ours {} short {} unaligned {}, ours most {} \
         MB; compacted sizes asked {} given {} no copy {} other type {}, copied to the title's readback {}; no memory \
         {}, no list {}; clamped {} sanitised {}",
        got(C_BLOCKS_MADE),
        got(C_BLOCKS_RELEASED),
        got(C_BLOCKS_TITLE),
        arena >> 20,
        other >> 20,
        slab_bytes >> 20,
        got(C_SLABS_MADE),
        got(C_SLABS_RELEASED),
        leased >> 20,
        got(C_ASIDE),
        alloc_failures().map_or_else(|| "not known".to_owned(), |n| n.to_string()),
        got(C_LARGER),
        got(C_LARGER_COPY),
        got(C_UNPLACED),
        got(C_FREED),
        got(C_FREED_OTHER),
        got(C_FREED_NEITHER),
        got(C_ENDED_WITH_MEMORY),
        got(C_ENDED_UNLEASED),
        got(C_SCRATCH_NONE),
        got(C_SCRATCH_OWN),
        got(C_SCRATCH_SHORT),
        got(C_SCRATCH_UNALIGNED),
        SCRATCH_MOST.load(Ordering::Relaxed) >> 20,
        got(C_POST_ASKED),
        got(C_POST_GIVEN),
        got(C_POST_NO_COPY),
        got(C_POST_OTHER_TYPE),
        got(C_POST_COPIED),
        got(C_NO_MEMORY),
        got(C_NO_LIST),
        got(C_CLAMPED),
        got(C_SANITISED),
    );
    if reserved() {
        let (s, p) = (crate::sparse::held_now(Class::Structures), crate::sparse::held_now(Class::Positions));
        tracing::info!(
            "hardware ray tracing, in place,reserved (DARNER_HW_RT_RESERVED=1): structure memory {} MB mapped of {} MB \
             reserved ({} buffers, {} MB idle), positions' pool {} MB mapped of {} MB reserved ({} MB idle)",
            s.held >> 20,
            s.reserved >> 20,
            s.buffers,
            s.idle >> 20,
            p.held >> 20,
            p.reserved >> 20,
            p.idle >> 20,
        );
    }
    tracing::info!(
        "hardware ray tracing, in place,decoded on the card: packed index buffers {}, quantised position buffers {} ({} \
         vertices)",
        got(C_DECODED),
        got(C_POSITIONS),
        got(C_POSITION_VERTICES),
    );
    if let Some((size, used, most, copies, copy_bytes, triangles, arrays, array_bytes)) = ranges()
        .as_ref()
        .map(|p| (p.size, p.used, p.most, p.copies, p.copy_bytes, p.triangles, p.arrays, p.array_bytes))
    {
        let x = |i: usize| POS[i].load(Ordering::Relaxed);
        tracing::info!(
            "hardware ray tracing, in place,positions' pool: {} MB, {} MB used (most {} MB); copies {copies} ({} MB, \
             {triangles} triangles), arrays {arrays} ({} MB); written {} (in place {}, {} triangles), refused {}, \
             copied {}; arrays written {}, refused {}, moved {}",
            size >> 20,
            used >> 20,
            most >> 20,
            copy_bytes >> 20,
            array_bytes >> 20,
            x(X_WRITTEN),
            x(X_IN_PLACE),
            x(X_TRIANGLES),
            x(X_REFUSED),
            x(X_COPIED),
            x(X_ARRAYS),
            x(X_ARRAYS_REFUSED),
            x(X_ARRAYS_MOVED),
        );
    }
    tracing::info!(
        "hardware ray tracing, in place,compaction: copies {} ({} MB to {} MB), of a structure without ALLOW_COMPACTION {}, \
         before the card wrote its size {} (both cloned); updates whose compacted size moved {}; sizes asked of a \
         structure without ALLOW_COMPACTION {}, without a post-build buffer {}",
        got(C_COMPACTED),
        got(C_COMPACTED_FROM) >> 20,
        got(C_COMPACTED_TO) >> 20,
        got(C_COMPACT_UNFLAGGED),
        got(C_COMPACT_UNREAD),
        got(C_UPDATE_RESIZED),
        got(C_POST_UNFLAGGED),
        got(C_POST_NO_BUFFER),
    );
    let set = bisect_set();
    tracing::info!(
        "hardware ray tracing, in place,bisect ({}): rehydrates over a structure built beside it {}, skipped {}; compaction \
         copies made clones {} (refused larger {}), compacted sizes told whole {}; updates made full builds {} (refused {}, \
         our scratch {}); decoded on the CPU: packed index buffers {}, quantised position buffers {}, failed (card then) \
         {}; global barriers before traces {}; build calls with a top level after a bottom level {}; top levels traced \
         after a bottom level they name changed {} (bottom levels so {}, named ones ended {}{})",
        if set.is_empty() { "defaults".to_owned() } else { set.join(" ") },
        got(C_OVER_BESIDE),
        got(C_OVER_SKIPPED),
        got(C_CLONED),
        got(C_CLONED_LARGER),
        got(C_SIZES_WHOLE),
        got(C_REFIT_FULL),
        got(C_REFIT_REFUSED),
        got(C_REFIT_OWN_SCRATCH),
        got(C_CPU_INDICES),
        got(C_CPU_POSITIONS),
        got(C_CPU_FAILED),
        got(C_TRACE_BARRIERS),
        got(C_MIXED),
        got(C_STALE_TRACES),
        got(C_STALE_NAMES),
        got(C_STALE_ENDED),
        if stale_counted() { "" } else { "; not counted: DARNER_HW_RT_INPLACE_STALE=1" },
    );
    let refused: Vec<String> = Refusal::ALL
        .iter()
        .filter_map(|r| {
            let (b, p) = (got(C_REFUSED + r.index()), got(C_PREBUILD_ZERO + r.index()));
            (b + p > 0).then(|| format!("{} {b}/{p}", r.name()))
        })
        .collect();
    if !refused.is_empty() {
        tracing::info!("hardware ray tracing, in place,refused (builds/prebuilds answered 0): {}", refused.join(", "));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ALLOW_COMPACTION, BLOCK_CHUNK, Compaction, Full, GeomKey, Over, POOL_CHUNK, Place, Plan, Refused, Shape, Standing,
        TRIANGLES, a_to_b, b_to_a, compaction_of, instance_names, live_parts, moved, named, no_refit, over_of, plan,
        rehydrate_place, span_bytes, stale,
    };
    use std::collections::BTreeMap;

    /// A geometry of 300 indexed triangles over 200 vertices.
    fn geometry() -> GeomKey {
        GeomKey {
            kind: 0,
            flags: 1,
            index_format: 42,
            index_count: 900,
            vertex_format: 6,
            vertex_count: 200,
            transform: false,
            index_buffer: 0x4_0000_1000,
        }
    }

    /// A bottom level of two geometries built with ALLOW_UPDATE.
    fn bottom() -> Shape {
        Shape::of(0x1, vec![geometry(), GeomKey { index_buffer: 0x4_0000_2000, ..geometry() }], 0)
    }

    /// An update takes a structure of its own flags (the update bit and
    /// ALLOW_COMPACTION aside) and geometries; any geometry field changed, a
    /// geometry more or less, or other flags, it does not. A top level takes
    /// no more instances than it was built with.
    #[test]
    fn an_update_takes_only_the_shape_it_was_built_with() {
        let built = bottom();
        assert!(built.takes(&Shape::of(0x1 | 0x20, built.geometries.clone(), 0)));
        assert!(built.takes(&Shape::of(0x1 | 0x20 | ALLOW_COMPACTION, built.geometries.clone(), 0)));
        assert!(!built.takes(&Shape::of(0x1 | 0x4, built.geometries.clone(), 0)));
        let changed: [fn(&mut GeomKey); 8] = [
            |g| g.kind = 1,
            |g| g.flags = 2,
            |g| g.index_format = 57,
            |g| g.index_count = 897,
            |g| g.vertex_format = 10,
            |g| g.vertex_count = 201,
            |g| g.transform = true,
            |g| g.index_buffer += 0x100,
        ];
        for change in changed {
            let mut geometries = built.geometries.clone();
            change(&mut geometries[1]);
            assert!(!built.takes(&Shape::of(0x21, geometries, 0)));
        }
        assert!(!built.takes(&Shape::of(0x21, built.geometries[..1].to_vec(), 0)));
        let top = Shape::of(0x1, Vec::new(), 64);
        assert!(top.takes(&Shape::of(0x21, Vec::new(), 64)));
        assert!(top.takes(&Shape::of(0x21, Vec::new(), 10)));
        assert!(!top.takes(&Shape::of(0x21, Vec::new(), 65)));
    }

    /// With the checks an update stays one only over a structure of its
    /// level that is updatable, of its shape and within the range; otherwise
    /// a full build where that fits, else refused; a source elsewhere is
    /// refused; a build is refused when larger than its range. Without them,
    /// as before: any updatable structure of the level is updated, no size
    /// checked.
    #[test]
    fn a_build_is_decided_against_what_stands_and_the_range_when_recorded() {
        let built = bottom();
        let asked = Shape::of(0x21, built.geometries.clone(), 0);
        let mut other = asked.clone();
        other.geometries[0].vertex_count = 199;
        let stood = Standing { top: false, updatable: true, size: 4096, shape: &built };
        let stands = Some(stood);
        let (full, range) = (6144, Some(8192));
        // a plain build: fits, or larger than the range; a rehydrate's has no range
        assert_eq!(plan(true, false, false, &built, false, None, full, range), Plan::Full(full, None));
        assert_eq!(plan(true, false, false, &built, false, None, full, Some(6000)), Plan::Refused(Refused::Larger, full));
        assert_eq!(plan(true, false, false, &built, false, None, full, None), Plan::Full(full, None));
        // an update of a matching structure, writing the structure's bytes
        assert_eq!(plan(true, false, true, &asked, false, stands, full, range), Plan::Update(4096));
        assert_eq!(plan(true, false, true, &asked, false, stands, full, Some(4096)), Plan::Update(4096));
        assert_eq!(plan(true, false, true, &asked, false, stands, full, Some(4000)), Plan::Refused(Refused::Larger, 4096));
        // the source at another structure
        assert_eq!(
            plan(true, false, true, &asked, true, stands, full, range),
            Plan::Refused(Refused::SourceElsewhere, full)
        );
        // not matching: a full build where it fits, else refused
        assert_eq!(plan(true, false, true, &other, false, stands, full, range), Plan::Full(full, Some(Full::Mismatch)));
        assert_eq!(
            plan(true, false, true, &other, false, stands, full, Some(5000)),
            Plan::Refused(Refused::Mismatch, full)
        );
        // nothing updatable of the level there
        let unupdatable = Some(Standing { updatable: false, ..stood });
        let other_level = Some(Standing { top: true, ..stood });
        for standing in [None, unupdatable, other_level] {
            assert_eq!(plan(true, false, true, &asked, false, standing, full, range), Plan::Full(full, Some(Full::Without)));
            assert_eq!(
                plan(true, false, true, &asked, false, standing, full, Some(10)),
                Plan::Refused(Refused::Larger, full)
            );
        }
        // without the checks
        assert_eq!(plan(false, false, true, &other, true, stands, full, Some(10)), Plan::Update(4096));
        assert_eq!(plan(false, false, true, &asked, false, None, full, Some(10)), Plan::Full(full, Some(Full::Without)));
        assert_eq!(plan(false, false, false, &built, false, None, full, Some(10)), Plan::Full(full, None));
    }

    /// With `DARNER_HW_RT_RESERVED=1` a build in a reserved block holds the
    /// span of the bytes its plan writes: an update the structure's that
    /// stands, a full build its own; a refused one takes none. A block's chunk
    /// is one tile and the pool's 1 MiB, as the port source has them, so a
    /// 4 KiB update at 62 KiB into a block needs its first two chunks.
    #[test]
    fn a_build_holds_the_bytes_its_plan_writes() {
        let built = bottom();
        let asked = Shape::of(0x21, built.geometries.clone(), 0);
        let stands = Some(Standing { top: false, updatable: true, size: 4096, shape: &built });
        let (full, range) = (6144, Some(8192));
        assert_eq!(span_bytes(plan(true, false, true, &asked, false, stands, full, range)), Some(4096));
        assert_eq!(span_bytes(plan(true, false, false, &built, false, None, full, range)), Some(full));
        assert_eq!(span_bytes(plan(true, false, true, &asked, false, None, full, range)), Some(full));
        assert_eq!(span_bytes(plan(true, false, false, &built, false, None, full, Some(6000))), None);
        assert_eq!(span_bytes(plan(true, false, true, &asked, true, stands, full, range)), None);
        assert_eq!((BLOCK_CHUNK, POOL_CHUNK), (64 << 10, 1 << 20));
        let (at, bytes) = (62 << 10, 4096u64);
        assert_eq!((at / BLOCK_CHUNK, (at + bytes - 1) / BLOCK_CHUNK), (0, 1));
    }

    /// The title's windows of a run with its own pager (A, size, B).
    const W: Option<(u64, u64, u64)> = Some((0x1_8027_0000, 0x6_0000_0000, 0x7_8027_0000));

    /// An address of window A moves to B by the windows' distance and back;
    /// one outside a window, or without windows, does not move.
    #[test]
    fn names_move_between_the_windows() {
        assert_eq!(a_to_b(0x4_a193_0000, W), Some(0xa_a193_0000));
        assert_eq!(b_to_a(0xa_a193_0000, W), Some(0x4_a193_0000));
        // window A's last byte, B's first
        assert_eq!(a_to_b(0x7_8026_ffff, W), Some(0xd_8026_ffff));
        assert_eq!(a_to_b(0x7_8027_0000, W), None);
        assert_eq!(b_to_a(0x7_8027_0000, W), Some(0x1_8027_0000));
        assert_eq!(b_to_a(0xd_8027_0000, W), None);
        // the title's write-combined heap, outside both
        assert_eq!(b_to_a(0xd_9428_e800, W), None);
        assert_eq!(a_to_b(0x4_a193_0000, None), None);
    }

    /// A view's name finds the top level mapped at it, else the one at the
    /// address of A the title moved to B; never a bottom level, never a
    /// name outside window B moved.
    #[test]
    fn a_view_finds_its_top_level_at_its_name_or_moved_back_from_window_b() {
        let m: BTreeMap<u64, bool> = [(0x4_a193_0000, true), (0x4_a193_0900, false), (0xd_9428_e800, true)].into();
        let top = |s: &bool| *s;
        assert_eq!(named(&m, 0xd_9428_e800, W, top).map(|(k, _, moved)| (k, moved)), Some((0xd_9428_e800, false)));
        assert_eq!(named(&m, 0xa_a193_0000, W, top).map(|(k, _, moved)| (k, moved)), Some((0x4_a193_0000, true)));
        assert_eq!(named(&m, 0x4_a193_0000, W, top).map(|(k, _, moved)| (k, moved)), Some((0x4_a193_0000, false)));
        // a bottom level, moved or not; no windows; an unmapped name
        assert!(named(&m, 0xa_a193_0900, W, top).is_none());
        assert!(named(&m, 0x4_a193_0900, W, top).is_none());
        assert!(named(&m, 0xa_a193_0000, None, top).is_none());
        assert!(named(&m, 0xa_a193_1000, W, top).is_none());
    }

    /// The instance table gains an entry at window B for each name in
    /// window A, keeps its order by name with the offsets beside their
    /// entries, and never a second entry of a name it has.
    #[test]
    fn the_instance_table_also_names_window_a_bottom_levels_at_window_b() {
        let mut table = vec![0x4_0000_0000, 0x10, 0x7_a1fc_0100, 0x20, 0xa_0000_0000, 0x30];
        let mut offsets = vec![1, 2, 3];
        moved(&mut table, &mut offsets, W);
        // 0x4_0000_0000 moves to 0xa_0000_0000, which is mapped already
        assert_eq!(table, [0x4_0000_0000, 0x10, 0x7_a1fc_0100, 0x20, 0xa_0000_0000, 0x30]);
        assert_eq!(offsets, [1, 2, 3]);
        let mut table = vec![0x2_0000_0000, 0x10, 0x7_a1fc_0100, 0x20, 0xd_9428_e800, 0x30];
        let mut offsets = vec![1, 2, 3];
        moved(&mut table, &mut offsets, W);
        assert_eq!(table, [0x2_0000_0000, 0x10, 0x7_a1fc_0100, 0x20, 0x8_0000_0000, 0x10, 0xd_9428_e800, 0x30]);
        assert_eq!(offsets, [1, 2, 1, 3]);
        let mut same = table.clone();
        let mut same_offsets = offsets.clone();
        moved(&mut same, &mut same_offsets, None);
        assert_eq!((same, same_offsets), (table, offsets));
    }

    /// The triangles pass reads its transform once, before its loop, and
    /// still compiles (ported from larp (larpcity), commit 8a84753).
    #[test]
    fn triangles_shader_hoists_transform_loads_and_compiles() {
        let loop_pos = TRIANGLES.find("for (uint t = id.x;").expect("triangle loop present");
        let (before_loop, in_loop) = TRIANGLES.split_at(loop_pos);
        assert!(before_loop.contains("if (transform != 0u && id.x < triangles)"));
        assert_eq!(before_loop.matches("tf.Load4(").count(), 3);
        assert_eq!(in_loop.matches("tf.Load4(").count(), 0);
        let code = crate::host::compile(TRIANGLES, windows::core::s!("main"), windows::core::s!("cs_5_1"));
        assert!(code.as_ref().is_ok_and(|c| !c.is_empty()), "TRIANGLES does not compile: {:?}", code.err());
    }

    /// The live table's arrays stay aligned, top levels left out, the
    /// optional holds only where present (ported from larp (larpcity),
    /// commit 33d3e0e, without its spans).
    #[test]
    fn live_parts_keeps_entry_arrays_aligned_and_filters_optional_holds() {
        let buffers = [1u8, 2, 3, 4];
        let leases = [10u8];
        let ranges = [30u8, 40];
        let items = [
            (true, 0x01, 0x101, 99, &buffers[0], Some(&leases[0]), Some(&ranges[0])),
            (false, 0x10, 0x110, 1, &buffers[1], None, None),
            (false, 0x20, 0x220, 2, &buffers[2], Some(&leases[0]), Some(&ranges[0])),
            (false, 0x30, 0x330, 3, &buffers[3], None, Some(&ranges[1])),
        ];
        let (table, offsets, buffers, leases, ranges) = live_parts(items, 3);
        assert_eq!(table, [0x10, 0x110, 0x20, 0x220, 0x30, 0x330]);
        assert_eq!(offsets, [1, 2, 3]);
        assert_eq!(buffers, [2, 3, 4]);
        assert_eq!(leases, [10]);
        assert_eq!(ranges, [30, 40]);
    }

    /// The bisect switches' values: unset is today's behaviour, the named
    /// values theirs, anything else unknown (the caller warns and keeps
    /// today's).
    #[test]
    fn bisect_values_read_as_documented() {
        assert_eq!(over_of(None), Some(Over::Keep));
        assert_eq!(over_of(Some("keep")), Some(Over::Keep));
        assert_eq!(over_of(Some("beside")), Some(Over::Beside));
        assert_eq!(over_of(Some("skip")), Some(Over::Skip));
        assert_eq!(over_of(Some("1")), None);
        assert_eq!(compaction_of(None), Some(Compaction::On));
        assert_eq!(compaction_of(Some("1")), Some(Compaction::On));
        assert_eq!(compaction_of(Some("0")), Some(Compaction::Clone));
        assert_eq!(compaction_of(Some("full")), Some(Compaction::Full));
        assert_eq!(compaction_of(Some("off")), None);
    }

    /// `UPDATES=0` makes updates of both levels full builds, `TLAS_REBUILD=1`
    /// only top levels'.
    #[test]
    fn refits_are_taken_away_by_level() {
        for top in [false, true] {
            assert!(!no_refit(top, false, false));
            assert!(no_refit(top, true, false));
            assert!(no_refit(top, true, true));
        }
        assert!(!no_refit(false, false, true));
        assert!(no_refit(true, false, true));
    }

    /// A rehydrate goes into the standing structure's range only with
    /// `keep`, over one of its level, in a range of ours large enough; with
    /// `beside` always into a new range; with `skip` nowhere where one of
    /// its level stands, else into a new range.
    #[test]
    fn a_rehydrate_over_a_structure_goes_where_the_switch_says() {
        let bottom = Some((false, 4096, true));
        assert_eq!(rehydrate_place(Over::Keep, bottom, false, 4096), Place::Standing);
        assert_eq!(rehydrate_place(Over::Keep, bottom, false, 4097), Place::New);
        assert_eq!(rehydrate_place(Over::Keep, Some((false, 4096, false)), false, 1024), Place::New);
        assert_eq!(rehydrate_place(Over::Keep, Some((true, 4096, true)), false, 1024), Place::New);
        assert_eq!(rehydrate_place(Over::Keep, None, false, 1024), Place::New);
        assert_eq!(rehydrate_place(Over::Beside, bottom, false, 1024), Place::New);
        assert_eq!(rehydrate_place(Over::Beside, None, false, 1024), Place::New);
        assert_eq!(rehydrate_place(Over::Skip, bottom, false, 1024), Place::Skip);
        assert_eq!(rehydrate_place(Over::Skip, bottom, false, 1 << 20), Place::Skip);
        assert_eq!(rehydrate_place(Over::Skip, Some((true, 4096, true)), false, 1024), Place::New);
        assert_eq!(rehydrate_place(Over::Skip, None, false, 1024), Place::New);
    }

    /// The bottom levels a top level's instances name: the qword at +56 of
    /// each 64-byte description, each once, in order, none for 0; a short
    /// tail is not a description.
    #[test]
    fn instance_names_are_read_from_plus_56() {
        let mut bytes = vec![0u8; 4 * 64 + 10];
        for (i, name) in [0x30u64, 0, 0x10, 0x30].iter().enumerate() {
            bytes[i * 64 + 56..i * 64 + 64].copy_from_slice(&name.to_le_bytes());
            bytes[i * 64] = 0xAB;
        }
        assert_eq!(instance_names(&bytes), [0x10, 0x30]);
        assert!(instance_names(&[]).is_empty());
    }

    /// A named bottom level is stale where the same card address holds
    /// another generation (written in place since), not where its name now
    /// maps to another address (built beside it) or the same write; one no
    /// longer mapped is counted apart.
    #[test]
    fn a_top_level_is_stale_only_where_a_bottom_level_was_written_under_it() {
        let names = [(0x100, 0xA000, 5), (0x200, 0xB000, 6), (0x300, 0xC000, 7), (0x400, 0xD000, 8)];
        let now = BTreeMap::from([
            (0x100u64, (0xA000u64, 5u64)),
            (0x200, (0xB000, 9)),
            (0x300, (0xE000, 10)),
        ]);
        assert_eq!(stale(&names, |n| now.get(&n).copied()), (1, 1));
        assert_eq!(stale(&[], |_| None), (0, 0));
    }
}
