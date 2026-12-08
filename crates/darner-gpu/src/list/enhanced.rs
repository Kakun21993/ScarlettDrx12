//! The title's barrier groups passed to the host as enhanced barriers
//! (`DARNER_ENHANCED_BARRIERS`, off by default). Ported from the port source's
//! `*-gpu/src/barriers.rs` and adapted to the layer's texture states.
//!
//! Without the switch a `Barrier` call of the title's (its barrier groups)
//! becomes one unordered access barrier on every resource, or with
//! `DARNER_NARROW_BARRIERS=groups` a few scoped ones; its texture entries'
//! layouts are not looked at, and every use of a texture the layer records
//! (a draw's targets and depth, a table's views, a copy, a clear, a resolve)
//! moves it to the state it needs with a legacy transition of its own.
//!
//! With the switch, one call becomes:
//! - its global and buffer entries as global barriers of one `Barrier` call
//!   (`ID3D12GraphicsCommandList7`), each with its own sync and access;
//!   entries that order nothing on the host (SyncBefore or SyncAfter NONE)
//!   are dropped, a split barrier's first half is dropped and its second
//!   half waits for everything before. A buffer entry names no host
//!   resource: a title buffer's bytes are served by whichever host buffer
//!   holds them (`crate::shadow`), so its sync and access are a global
//!   barrier's. Pairs D3D12 refuses in a global barrier get any access
//!   (the port source's `global_takes`); with `DARNER_ENHANCED_BARRIERS=2` every global
//!   gets any access (the syncs only), a safer step between the two.
//! - its texture entries move the texture's host copy there and then, at
//!   the title's barrier, to the state of the entry's layout after, through
//!   the list's state tracking ([`crate::host::HostList::transition`]), all
//!   in one legacy `ResourceBarrier` call. The layer's own uses that follow
//!   find the texture in the state they need and record nothing: the
//!   per-draw, per-view and per-copy transitions go away wherever the
//!   title's layout is the state the use asks for. Where it is not (a
//!   texture the title reads in GENERIC_READ and the layer copies from, a
//!   depth texture tested and sampled at once), the use still moves it, as
//!   before: the tracking stays the one truth of a texture's state.
//!
//! # Why textures keep legacy states (the layout model)
//!
//! the port source makes every title texture in the title's initial layout
//! (`CreateCommittedResource3`) and passes its texture entries as enhanced
//! texture barriers, so the layer never moves a title texture for a use of
//! its own. D3D12 lets one texture take both legacy and enhanced barriers
//! only through the common state/layout, and in the layer every texture is
//! made in a legacy state and moved by legacy barriers in many places (the
//! list's prelude at submission, the copies of uploads and the copy back,
//! twins, the upscalers and frame generation, the capture, the present,
//! the alias pool's activations). Moving all of those to layouts is the
//! whole of the port source's texture model. So here textures stay in legacy states,
//! which also is the layout model D3D12 gives a texture that only legacy
//! barriers name, and the title's texture layouts drive the same tracking
//! at the title's barrier points; only global ordering goes through
//! enhanced barriers, which name no texture and so mix with legacy ones on
//! any texture. A texture entry for part of a texture (a mip or slice
//! range), into a layout with no legacy state the use would ask for, or for
//! a texture whose host copy is not made yet is left to the uses, as
//! before, and only its ordering is passed (as a global barrier).
//!
//! What is not ported from the port source: textures in enhanced layouts (made in the
//! title's initial layout, texture barriers passed 1:1, the layer's own
//! uses bracketed from and back to the layout each subresource has), the
//! display layout (31) handling, and per-subresource layouts.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;

use super::This;

/// `DARNER_ENHANCED_BARRIERS`: 0 off (unset), 1 the title's accesses
/// passed, 2 syncs only (any access).
pub(crate) fn mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("DARNER_ENHANCED_BARRIERS").as_deref().map(str::trim) {
        Ok("1") => 1,
        Ok("2") => 2,
        // (`DARNER_PORTED_CORE_RECORD`: the title's accesses passed, as 1.)
        _ => u8::from(crate::ported_core_record::barriers()),
    })
}

/// Whether the title's barrier groups go to the host as enhanced barriers:
/// the switch is set and the device has enhanced barriers (else the old
/// path, said once).
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if mode() == 0 {
        return false;
    }
    *ON.get_or_init(|| {
        let supported = crate::host::host().is_some_and(crate::host::place::enhanced_barriers);
        if supported {
            tracing::info!(mode = mode(), "the title's barrier groups go to the host as enhanced barriers (DARNER_ENHANCED_BARRIERS)");
        } else {
            tracing::warn!("DARNER_ENHANCED_BARRIERS is set but the device has no enhanced barriers: the old path is kept");
        }
        supported
    })
}

// D3D12_BARRIER_SYNC bits.
const SYNC_NONE: u32 = 0;
const SYNC_ALL: u32 = 0x1;
const SYNC_COMPUTE_SHADING: u32 = 0x80;
const SYNC_EXECUTE_INDIRECT: u32 = 0x800;
const SYNC_SPLIT: u32 = 0x8000_0000;
// D3D12_BARRIER_ACCESS bits.
const ACCESS_COMMON: u32 = 0;
const ACCESS_UNORDERED_ACCESS: u32 = 0x10;
const ACCESS_SHADER_RESOURCE: u32 = 0x80;
const ACCESS_INDIRECT_ARGUMENT: u32 = 0x200;
const ACCESS_NO_ACCESS: u32 = 0x8000_0000;

/// The sync bits the host knows (as `super::safe_sync`): ALL up to
/// CLEAR_UNORDERED_ACCESS_VIEW, and the acceleration structure ones.
const SYNC_KNOWN: u32 = 0x0180_FFFF;
/// The access bits the host knows: VERTEX_BUFFER up to
/// SHADING_RATE_SOURCE, and the video ones are not the title's.
const ACCESS_KNOWN: u32 = 0x1_FFFF;

/// The accesses each texture layout allows, for the layouts no other
/// contains (the specification's "Layout Access Compatibility", a direct
/// queue's): COMMON, GENERIC_READ, RENDER_TARGET, DEPTH_STENCIL_WRITE,
/// RESOLVE_DEST. (the port source's `LAYOUTS`.)
const LAYOUTS: [u32; 5] = [0x80 | 0x400 | 0x800 | 0x10, 0x80 | 0x800 | 0x40 | 0x2000 | 0x10000, 0x8, 0x20 | 0x40, 0x1000];

/// A texture barrier's first mip level when it names every subresource.
const ALL_SUBRESOURCES: u32 = u32::MAX;

const KIND_GLOBAL: u32 = 0;
const KIND_TEXTURE: u32 = 1;

/// One entry of a title call, read while its groups are live (and written
/// down as these for [`super::thin`]): a global barrier (a global or buffer
/// entry, or what an unreadable group becomes) or a texture entry with its
/// title texture, layout after and whether it names every subresource.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    kind: u32,
    whole: u32,
    sync: [u32; 2],
    access: [u32; 2],
    layout: [u32; 2],
    resource: This,
}
const _: () = assert!(size_of::<Entry>() == 40);

/// Everything before, everything after.
const FULL: Entry = Entry {
    kind: KIND_GLOBAL,
    whole: 0,
    sync: [SYNC_ALL, SYNC_ALL],
    access: [ACCESS_COMMON, ACCESS_COMMON],
    layout: [0, 0],
    resource: std::ptr::null(),
};

/// `D3D12_BARRIER_GROUP` as the title builds it.
#[repr(C)]
struct Group {
    kind: u32,
    count: u32,
    records: *const u8,
}

/// The first four values of every barrier kind, then a texture's layouts,
/// resource and range (`D3D12_TEXTURE_BARRIER`, 64 bytes), or a buffer's
/// resource, offset and size (`D3D12_BUFFER_BARRIER`, 40).
#[repr(C)]
#[derive(Clone, Copy)]
struct TextureRecord {
    sync: [u32; 2],
    access: [u32; 2],
    layout: [u32; 2],
    resource: This,
    sub: [u32; 6],
    flags: u32,
    _pad: u32,
}
const _: () = assert!(size_of::<TextureRecord>() == 64);

/// Whether a sync and access pair is one the host takes as it is.
fn known(sync: [u32; 2], access: [u32; 2]) -> bool {
    let access_ok = |a: u32| a == ACCESS_NO_ACCESS || a & !ACCESS_KNOWN == 0;
    sync.iter().all(|&s| s & !(SYNC_KNOWN | SYNC_SPLIT) == 0) && access.iter().all(|&a| access_ok(a))
}

/// The sync pair of an entry without split halves: `None` for a first half
/// (its second half orders), a second half waits for everything before.
fn unsplit(sync: [u32; 2]) -> Option<[u32; 2]> {
    if sync[1] & SYNC_SPLIT != 0 {
        return None;
    }
    if sync[0] & SYNC_SPLIT != 0 {
        return Some([SYNC_ALL, sync[1]]);
    }
    Some(sync)
}

/// The title's groups `(count, groups)` as entries, in its order. A group
/// that cannot be read becomes [`FULL`]; global and buffer entries that
/// order nothing are dropped (texture entries are kept for their layout).
///
/// # Safety
/// `groups` holds `count` groups of the title, live for the call.
pub(crate) unsafe fn pack(count: u32, groups: *const u8) -> Vec<Entry> {
    let mut out = Vec::new();
    if count == 0 {
        return out;
    }
    if groups.is_null() || count > 256 {
        out.push(FULL);
        return out;
    }
    // SAFETY: the caller's.
    let groups = unsafe { std::slice::from_raw_parts(groups.cast::<Group>(), count as usize) };
    let global = |out: &mut Vec<Entry>, sync: [u32; 2], access: [u32; 2]| {
        if !known(sync, access) {
            out.push(FULL);
            return;
        }
        let Some(sync) = unsplit(sync) else { return };
        if sync[0] == SYNC_NONE || sync[1] == SYNC_NONE {
            return;
        }
        out.push(Entry { kind: KIND_GLOBAL, whole: 0, sync, access, layout: [0, 0], resource: std::ptr::null() });
    };
    for g in groups {
        if g.count == 0 {
            continue;
        }
        if g.records.is_null() || g.count > 4096 {
            out.push(FULL);
            continue;
        }
        match g.kind {
            // Global (16 bytes) and buffer (40) barriers: their four values.
            0 | 2 => {
                let size = if g.kind == 0 { 16 } else { 40 };
                for i in 0..g.count as usize {
                    // SAFETY: `count` barriers of that size, each beginning with four 32-bit values.
                    let [sb, sa, ab, aa] = unsafe { g.records.add(i * size).cast::<[u32; 4]>().read_unaligned() };
                    global(&mut out, [sb, sa], [ab, aa]);
                }
            }
            1 => {
                for i in 0..g.count as usize {
                    // SAFETY: `count` texture barriers.
                    let r = unsafe { g.records.cast::<TextureRecord>().add(i).read_unaligned() };
                    if !known(r.sync, r.access) {
                        out.push(FULL);
                        continue;
                    }
                    // (A first half: the second moves the texture and orders.)
                    let Some(sync) = unsplit(r.sync) else { continue };
                    out.push(Entry {
                        kind: KIND_TEXTURE,
                        whole: u32::from(r.sub[0] == ALL_SUBRESOURCES),
                        sync,
                        access: r.access,
                        layout: r.layout,
                        resource: r.resource,
                    });
                }
            }
            _ => out.push(FULL),
        }
    }
    out
}

/// The layer's state (a legacy one, as its uses ask for it) for a title
/// texture in layout `layout`; `None` for layouts left to the uses
/// (UNDEFINED, the display's, the video ones).
fn layout_state(layout: u32) -> Option<u32> {
    const COMMON: u32 = 0;
    const RENDER_TARGET: u32 = 0x4;
    const UNORDERED_ACCESS: u32 = 0x8;
    const DEPTH_WRITE: u32 = 0x10;
    const DEPTH_READ: u32 = 0x20;
    // Pixel and non-pixel shader resource: what a draw's views ask for.
    const SHADER_RESOURCE: u32 = 0x40 | 0x80;
    const COPY_DEST: u32 = 0x400;
    const COPY_SOURCE: u32 = 0x800;
    const RESOLVE_DEST: u32 = 0x1000;
    const RESOLVE_SOURCE: u32 = 0x2000;
    const SHADING_RATE_SOURCE: u32 = 0x100_0000;
    Some(match layout {
        // COMMON, the direct and compute queues' COMMON.
        0 | 18 | 24 => COMMON,
        // GENERIC_READ (also copy source and depth read; the uses that are
        // not shader reads move it on), SHADER_RESOURCE, the queues' of these.
        1 | 6 | 19 | 21 | 25 | 27 => SHADER_RESOURCE,
        2 => RENDER_TARGET,
        3 | 20 | 26 => UNORDERED_ACCESS,
        4 => DEPTH_WRITE,
        5 => DEPTH_READ,
        7 | 22 | 28 => COPY_SOURCE,
        8 | 23 | 29 => COPY_DEST,
        9 => RESOLVE_SOURCE,
        10 => RESOLVE_DEST,
        11 => SHADING_RATE_SOURCE,
        _ => return None,
    })
}

/// Whether D3D12 takes the access pair in a global barrier: the accesses
/// before and after together must be ones a single texture layout allows,
/// any access before (COMMON) goes with any after alone, NO_ACCESS is no
/// global barrier's. (the port source's `Global::global_takes`.)
fn global_takes(access: [u32; 2]) -> bool {
    let [before, after] = access;
    if before == ACCESS_COMMON || after == ACCESS_COMMON {
        return after == ACCESS_COMMON && before != ACCESS_NO_ACCESS;
    }
    if before == ACCESS_NO_ACCESS || after == ACCESS_NO_ACCESS {
        return false;
    }
    let textures = (before | after) & LAYOUTS.iter().fold(0, |all, l| all | l);
    LAYOUTS.iter().any(|layout| textures & !layout == 0)
}

/// A global barrier for the host of an entry's sync and access: what
/// follows an indirect execution also orders the clamp's compute read of
/// its record (`crate::indirect`), and a pair the host refuses, or any
/// pair in `syncs_only` mode, gets any access. (the port source's `widen` and
/// `host_access`.)
fn host_global(sync: [u32; 2], access: [u32; 2], syncs_only: bool) -> [u32; 4] {
    let mut sync = sync;
    let mut access = access;
    if sync[1] & SYNC_EXECUTE_INDIRECT != 0 {
        sync[1] |= SYNC_COMPUTE_SHADING;
    }
    if access[1] != ACCESS_NO_ACCESS && access[1] & ACCESS_INDIRECT_ARGUMENT != 0 {
        access[1] |= ACCESS_SHADER_RESOURCE | ACCESS_UNORDERED_ACCESS;
    }
    if syncs_only || !global_takes(access) {
        access = [ACCESS_COMMON, ACCESS_COMMON];
    }
    [sync[0], sync[1], access[0], access[1]]
}

/// Since the last frame-rate line: calls, global barriers passed, texture
/// entries moved at the title's barrier (a transition recorded; already
/// there or the list's first use), texture entries left to the uses, calls
/// whose list had no `ID3D12GraphicsCommandList7`.
static STATS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// The counts per frame on the frame-rate line, with the switch on.
pub(crate) fn log(frames: f64) {
    if mode() == 0 || frames <= 0.0 {
        return;
    }
    let s: Vec<f64> = STATS.iter().map(|c| c.swap(0, Relaxed) as f64 / frames).collect();
    tracing::info!(
        "enhanced barriers per frame (DARNER_ENHANCED_BARRIERS={}): {:.1} calls, {:.1} globals; texture entries {:.1} transitioned, {:.1} already there, {:.1} left to the uses; {:.1} without list7",
        mode(),
        s[0],
        s[1],
        s[2],
        s[3],
        s[4],
        s[5],
    );
}

/// Records the entries of one title call on `this`'s host list: the
/// texture entries' moves as one legacy `ResourceBarrier` call, then the
/// global barriers as one `Barrier` call (one unordered access barrier on
/// every resource where the list has no `ID3D12GraphicsCommandList7`).
pub(crate) fn record(this: This, entries: &[Entry]) {
    super::with_state(this, |_, state| state.synced());
    let Some(list) = super::host_list(this) else { return };
    // `DARNER_WAIT_SHARE`: this is no full wait.
    if super::QUIET.get().is_some() {
        super::QUIET.set(Some(0));
    }
    STATS[0].fetch_add(1, Relaxed);
    let syncs_only = mode() == 2;
    let mut globals: Vec<[u32; 4]> = Vec::new();
    let mut push_global = |g: [u32; 4]| {
        if !globals.contains(&g) {
            globals.push(g);
        }
    };
    let mut moves: Vec<D3D12_RESOURCE_BARRIER> = Vec::new();
    for e in entries {
        if e.kind == KIND_TEXTURE {
            let ordering = e.sync[0] != SYNC_NONE && e.sync[1] != SYNC_NONE;
            match move_texture(list, e) {
                Some(Some(barrier)) => {
                    // The transition orders the texture's work itself.
                    moves.push(barrier);
                    STATS[2].fetch_add(1, Relaxed);
                }
                Some(None) => {
                    STATS[3].fetch_add(1, Relaxed);
                    if ordering {
                        push_global(host_global(e.sync, e.access, syncs_only));
                    }
                }
                None => {
                    STATS[4].fetch_add(1, Relaxed);
                    if ordering {
                        push_global(host_global(e.sync, e.access, syncs_only));
                    }
                }
            }
        } else {
            push_global(host_global(e.sync, e.access, syncs_only));
        }
    }
    if !moves.is_empty() {
        crate::marks::marker_with(&list.list, || crate::marks::wait_text("barrier group, texture moves", moves.len(), false));
        // SAFETY: an open list; the textures are held by the list's states.
        unsafe { crate::barstat::rb_for(crate::barstat::Cause::TitleBarrier, &list.list, &moves) };
    }
    // Mode 2 of the alias pool: activations after the moves.
    list.flush_activations();
    if globals.is_empty() {
        return;
    }
    STATS[1].fetch_add(globals.len() as u64, Relaxed);
    super::title_wait(this, true);
    if let Some(list7) = list.list7() {
        let host: Vec<D3D12_GLOBAL_BARRIER> = globals
            .iter()
            .map(|&[sb, sa, ab, aa]| D3D12_GLOBAL_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC(sb as i32),
                SyncAfter: D3D12_BARRIER_SYNC(sa as i32),
                AccessBefore: D3D12_BARRIER_ACCESS(ab as i32),
                AccessAfter: D3D12_BARRIER_ACCESS(aa as i32),
            })
            .collect();
        let group = [D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_GLOBAL,
            NumBarriers: host.len() as u32,
            Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: host.as_ptr() },
        }];
        crate::marks::marker_with(&list.list, || crate::marks::wait_text("barrier group, enhanced global", host.len(), false));
        crate::barstat::work(&list.list, crate::barstat::Work::Other);
        if !crate::gpuskip::skip(crate::gpuskip::Class::Barriers) {
            // SAFETY: an open list; global barriers name no resource.
            unsafe { list7.Barrier(&group) };
        }
    } else {
        STATS[5].fetch_add(1, Relaxed);
        // SAFETY: the same layout; no resource named.
        let barrier = unsafe { std::mem::transmute::<super::Barrier, D3D12_RESOURCE_BARRIER>(super::UAV_BARRIER) };
        crate::marks::marker_with(&list.list, || crate::marks::wait_text("barrier group, enhanced", 1, true));
        // SAFETY: an open list.
        unsafe { crate::barstat::rb_for(crate::barstat::Cause::TitleWait, &list.list, &[barrier]) };
    }
}

/// A texture entry's move of the texture's host copy to the state of its
/// layout after: `None` where it is left to the uses (part of the texture,
/// no state for the layout, no host copy made yet, a state the texture
/// cannot take, as a depth texture's unordered access, which is its
/// twin's); `Some(None)` where nothing is recorded (already there, or the
/// list's first use, which its prelude brings there at submission).
fn move_texture(list: &crate::host::HostList, e: &Entry) -> Option<Option<D3D12_RESOURCE_BARRIER>> {
    if e.whole == 0 || e.resource.is_null() {
        return None;
    }
    let wanted = layout_state(e.layout[1])?;
    let copy = crate::resource::made_copy(e.resource)?;
    if crate::host::legal_for(copy.flags(), wanted) != wanted {
        return None;
    }
    drop(copy);
    // (A state change: for aliased textures, no texel read or written by it.)
    let Some((texture, before)) =
        crate::alias_rt::via(crate::alias_rt::Via::Barrier, || list.transition(e.resource, wanted))
    else {
        return Some(None);
    };
    let after = crate::host::legal_state(texture, wanted);
    if after == before {
        return Some(None);
    }
    Some(Some(crate::host::transition(
        texture,
        D3D12_RESOURCE_STATES(before as i32),
        D3D12_RESOURCE_STATES(after as i32),
    )))
}

/// `DARNER_GROUP_MOVES=1` (off by default): without enhanced barriers, a
/// title barrier group stays one unordered access barrier on every
/// resource ([`super::barrier_groups_known`]), and its texture entries for
/// a whole texture move the texture's host copy to the state of their
/// layout after in the same legacy `ResourceBarrier` call, through the
/// list's state tracking ([`move_texture`], as the switch above does). The
/// uses that follow (a draw's views, a copy) find the texture where they
/// need it and record no transition of their own. Without it every such
/// use moves the texture alone, one call each, after the title's wait.
pub(crate) fn group_moves() -> bool {
    crate::asked_for!("DARNER_GROUP_MOVES")
}

/// `D3D12_BARRIER_LAYOUT_UNDEFINED`.
const LAYOUT_UNDEFINED: u32 = u32::MAX;

/// A texture record as an entry [`moves`] may make: one whole texture,
/// neither half of a split barrier, an ordering and an access on both
/// sides, defined layouts on both, and a layout after with a state other
/// than COMMON (which no use asks for: the next use would move it back).
/// Subresource ranges and the rest are left to the uses, as before.
fn move_entry(r: &TextureRecord) -> Option<Entry> {
    let state = layout_state(r.layout[1])?;
    let defined = r.layout.iter().all(|&l| l != LAYOUT_UNDEFINED);
    let ordered = r.sync.iter().all(|&s| s != SYNC_NONE && s & SYNC_SPLIT == 0);
    let accessed = r.access.iter().all(|&a| a != ACCESS_NO_ACCESS);
    let take = known(r.sync, r.access)
        && ordered
        && accessed
        && defined
        && state != 0
        && r.sub[0] == ALL_SUBRESOURCES
        && !r.resource.is_null();
    take.then_some(Entry {
        kind: KIND_TEXTURE,
        whole: 1,
        sync: r.sync,
        access: r.access,
        layout: r.layout,
        resource: r.resource,
    })
}

/// The texture entries of the title's groups `(count, groups)` that
/// [`moves`] makes ([`move_entry`]), in its order. Read at the title's call,
/// while the groups are live; a written-down list keeps them for its
/// replay ([`super::thin`]).
///
/// # Safety
/// `groups` holds `count` groups of the title, live for the call.
pub(crate) unsafe fn pack_moves(count: u32, groups: *const u8) -> Vec<Entry> {
    let mut out = Vec::new();
    if count == 0 || groups.is_null() || count > 256 {
        return out;
    }
    // SAFETY: the caller's.
    let groups = unsafe { std::slice::from_raw_parts(groups.cast::<Group>(), count as usize) };
    for g in groups.iter().filter(|g| g.kind == 1 && !g.records.is_null() && g.count <= 4096) {
        for i in 0..g.count as usize {
            // SAFETY: `count` texture barriers.
            let r = unsafe { g.records.cast::<TextureRecord>().add(i).read_unaligned() };
            out.extend(move_entry(&r));
        }
    }
    out
}

/// Since the last frame-rate line, with [`group_moves`]: texture entries
/// moved at the title's wait, already there (or the list's first use),
/// left to the uses; transitions the uses still recorded after a title
/// wait ([`use_moved`]); calls with entries.
static MOVES: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

thread_local! {
    /// The host list (its address) whose last title barrier group this
    /// thread passed with [`group_moves`]: a list is recorded (or replayed)
    /// by one thread at a time, its uses after the group on that thread.
    static AFTER_WAIT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The moves of a title barrier group on `list`: of the entries written
/// down at the call (`moves`, a written-down list's), else with
/// [`group_moves`] of the title's groups `(count, groups)`. Empty, and
/// nothing read, with the switch off and nothing written down.
pub(crate) fn group_moves_for(
    list: &crate::host::HostList,
    count: u32,
    groups: *const u8,
    moves: &[Entry],
) -> Vec<D3D12_RESOURCE_BARRIER> {
    let packed;
    let entries = if !moves.is_empty() {
        moves
    } else if group_moves() {
        // (A written-down list's replay has no groups: nothing was there.)
        packed = if count > 0 && !groups.is_null() {
            // SAFETY: the title's groups, for this call.
            unsafe { pack_moves(count, groups) }
        } else {
            Vec::new()
        };
        &packed[..]
    } else {
        return Vec::new();
    };
    AFTER_WAIT.set(std::ptr::from_ref(list) as usize);
    if entries.is_empty() {
        return Vec::new();
    }
    MOVES[4].fetch_add(1, Relaxed);
    let mut out = Vec::with_capacity(entries.len());
    for e in entries {
        match move_texture(list, e) {
            Some(Some(barrier)) => {
                out.push(barrier);
                MOVES[0].fetch_add(1, Relaxed);
            }
            Some(None) => {
                MOVES[1].fetch_add(1, Relaxed);
            }
            None => {
                MOVES[2].fetch_add(1, Relaxed);
            }
        }
    }
    out
}

/// Records `moved` ([`group_moves_for`]) on `list`, after `wait` (the
/// title's unordered access barrier on every resource) in the same call
/// when there is one.
pub(crate) fn record_moves(list: &crate::host::HostList, mut moved: Vec<D3D12_RESOURCE_BARRIER>, wait: Option<D3D12_RESOURCE_BARRIER>) {
    if moved.is_empty() {
        let Some(wait) = wait else { return };
        crate::marks::marker_with(&list.list, || crate::marks::wait_text("barrier group", 1, true));
        // SAFETY: an open list; the barrier names no resource.
        unsafe { crate::barstat::rb(&list.list, &[wait]) };
        return;
    }
    let full = wait.is_some();
    if let Some(wait) = wait {
        moved.insert(0, wait);
    }
    crate::marks::marker_with(&list.list, || crate::marks::wait_text("barrier group, texture moves", moved.len(), full));
    // SAFETY: an open list; the textures are held by the list's states.
    unsafe { crate::barstat::rb(&list.list, &moved) };
    // Mode 2 of the alias pool: activations after the moves.
    list.flush_activations();
}

/// A use on `list` recorded a transition of its own
/// (`super::ensure_state`): counted when a title barrier group was passed on
/// the list before it with [`group_moves`].
pub(crate) fn use_moved(list: &crate::host::HostList) {
    if AFTER_WAIT.get() == std::ptr::from_ref(list) as usize {
        MOVES[3].fetch_add(1, Relaxed);
    }
}

/// The counts per frame on the frame-rate line, with [`group_moves`] on or
/// anything counted (a written-down list's entries, `DARNER_AB`).
pub(crate) fn moves_log(frames: f64) {
    if frames <= 0.0 {
        return;
    }
    let s: Vec<f64> = MOVES.iter().map(|c| c.swap(0, Relaxed) as f64 / frames).collect();
    if !group_moves() && s.iter().all(|&v| v == 0.0) {
        return;
    }
    tracing::info!(
        "title barrier groups per frame (DARNER_GROUP_MOVES={}): {:.1} with whole-texture entries; entries {:.1} moved at the title's wait, \
         {:.1} already there, {:.1} left to the uses; {:.1} transitions the uses still recorded after a title wait",
        u8::from(group_moves()),
        s[4],
        s[0],
        s[1],
        s[2],
        s[3],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(kind: u32, count: u32, records: *const u8) -> Group {
        Group { kind, count, records }
    }

    #[test]
    fn globals_and_buffers_are_passed_and_no_ops_dropped() {
        let globals: [[u32; 4]; 3] = [[0x80, 0x10, 0x10, 0x80], [0, 0x80, 0, 0x80], [0x80, 0, 0x10, 0]];
        let mut buffer = [0u8; 40];
        buffer[..16].copy_from_slice(bytemuck_u32s(&[0x80, 0x800, 0x10, 0x200]).as_slice());
        let groups = [group(0, 3, globals.as_ptr().cast()), group(2, 1, buffer.as_ptr())];
        // SAFETY: live groups.
        let out = unsafe { pack(2, groups.as_ptr().cast()) };
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].sync, out[0].access), ([0x80, 0x10], [0x10, 0x80]));
        assert_eq!((out[1].sync, out[1].access), ([0x80, 0x800], [0x10, 0x200]));
    }

    fn bytemuck_u32s(v: &[u32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    #[test]
    fn unknown_groups_and_values_wait_for_everything() {
        let globals: [[u32; 4]; 1] = [[0x80, 0x10, 0x4000_0000, 0x80]];
        let groups = [group(7, 1, globals.as_ptr().cast()), group(0, 1, globals.as_ptr().cast())];
        // SAFETY: live groups.
        let out = unsafe { pack(2, groups.as_ptr().cast()) };
        assert_eq!(out, vec![FULL, FULL]);
        // SAFETY: null is read as nothing.
        assert_eq!(unsafe { pack(1, std::ptr::null()) }, vec![FULL]);
    }

    #[test]
    fn texture_entries_keep_their_layout_and_split_halves_fold() {
        let t = |sync: [u32; 2], sub0: u32| TextureRecord {
            sync,
            access: [0x8, 0x80],
            layout: [2, 6],
            resource: 0x1000 as This,
            sub: [sub0, 1, 0, 1, 0, 1],
            flags: 0,
            _pad: 0,
        };
        let records = [t([0x40, 0x10], u32::MAX), t([0x40, SYNC_SPLIT], 0), t([SYNC_SPLIT, 0x10], 0), t([0, 0x10], 3)];
        let groups = [group(1, 4, records.as_ptr().cast())];
        // SAFETY: live groups.
        let out = unsafe { pack(1, groups.as_ptr().cast()) };
        assert_eq!(out.len(), 3);
        assert_eq!((out[0].whole, out[0].layout, out[0].sync), (1, [2, 6], [0x40, 0x10]));
        assert_eq!((out[1].whole, out[1].sync), (0, [SYNC_ALL, 0x10]));
        // (No ordering, still a layout.)
        assert_eq!(out[2].sync, [0, 0x10]);
    }

    fn texture(sync: [u32; 2], access: [u32; 2], layout: [u32; 2], sub0: u32) -> TextureRecord {
        TextureRecord { sync, access, layout, resource: 0x1000 as This, sub: [sub0, 1, 0, 1, 0, 1], flags: 0, _pad: 0 }
    }

    #[test]
    fn group_moves_take_whole_textures_with_both_sides_only() {
        let whole = |sync, access, layout| move_entry(&texture(sync, access, layout, ALL_SUBRESOURCES));
        // Render target to shader resource, the whole texture: moved.
        let e = whole([0x40, 0x10], [0x8, 0x80], [2, 6]).expect("a move");
        assert_eq!((e.kind, e.whole, e.layout, e.resource), (KIND_TEXTURE, 1, [2, 6], 0x1000 as This));
        // A mip or slice range: left to the uses.
        assert_eq!(move_entry(&texture([0x40, 0x10], [0x8, 0x80], [2, 6], 0)), None);
        // Either half of a split barrier.
        assert_eq!(whole([0x40, SYNC_SPLIT], [0x8, 0x80], [2, 6]), None);
        assert_eq!(whole([SYNC_SPLIT, 0x10], [0x8, 0x80], [2, 6]), None);
        // A NONE side: sync, access, or an undefined layout.
        assert_eq!(whole([SYNC_NONE, 0x10], [0x8, 0x80], [2, 6]), None);
        assert_eq!(whole([0x40, SYNC_NONE], [0x8, 0x80], [2, 6]), None);
        assert_eq!(whole([0x40, 0x10], [ACCESS_NO_ACCESS, 0x80], [2, 6]), None);
        assert_eq!(whole([0x40, 0x10], [0x8, 0x80], [LAYOUT_UNDEFINED, 6]), None);
        assert_eq!(whole([0x40, 0x10], [0x8, 0x80], [2, LAYOUT_UNDEFINED]), None);
        // Layouts no use asks for: COMMON, the display's.
        assert_eq!(whole([0x40, 0x10], [0x8, 0], [2, 0]), None);
        assert_eq!(whole([0x40, 0x10], [0x8, 0x80], [2, 31]), None);
        // Values the host does not know.
        assert_eq!(whole([0x40, 0x10], [0x4000_0000, 0x80], [2, 6]), None);
        // No texture named.
        let mut r = texture([0x40, 0x10], [0x8, 0x80], [2, 6], ALL_SUBRESOURCES);
        r.resource = std::ptr::null();
        assert_eq!(move_entry(&r), None);
    }

    #[test]
    fn group_moves_read_only_texture_groups_in_order() {
        let records = [
            texture([0x40, 0x10], [0x8, 0x80], [2, 6], ALL_SUBRESOURCES),
            texture([0x40, 0x10], [0x8, 0x80], [2, 6], 3),
            texture([0x80, 0x10], [0x10, 0x8], [3, 2], ALL_SUBRESOURCES),
        ];
        let globals: [[u32; 4]; 1] = [[0x80, 0x10, 0x10, 0x80]];
        let groups = [group(0, 1, globals.as_ptr().cast()), group(1, 3, records.as_ptr().cast()), group(7, 1, globals.as_ptr().cast())];
        // SAFETY: live groups.
        let out = unsafe { pack_moves(3, groups.as_ptr().cast()) };
        assert_eq!(out.iter().map(|e| e.layout[1]).collect::<Vec<_>>(), vec![6, 2]);
        // SAFETY: null is read as nothing.
        assert!(unsafe { pack_moves(1, std::ptr::null()) }.is_empty());
    }

    #[test]
    fn layouts_are_the_states_the_uses_ask_for() {
        assert_eq!(layout_state(2), Some(0x4));
        assert_eq!(layout_state(6), Some(0xc0));
        assert_eq!(layout_state(1), Some(0xc0));
        assert_eq!(layout_state(3), Some(0x8));
        assert_eq!(layout_state(4), Some(0x10));
        assert_eq!(layout_state(8), Some(0x400));
        assert_eq!(layout_state(u32::MAX), None);
        assert_eq!(layout_state(31), None);
    }

    #[test]
    fn globals_the_host_refuses_get_any_access() {
        // Render target to shader resource: no one layout holds both.
        assert_eq!(host_global([0x40, 0x10], [0x8, 0x80], false), [0x40, 0x10, 0, 0]);
        // Unordered access to shader resource: COMMON holds both.
        assert_eq!(host_global([0x80, 0x10], [0x10, 0x80], false), [0x80, 0x10, 0x10, 0x80]);
        assert_eq!(host_global([0x80, 0x10], [0x10, 0x80], true), [0x80, 0x10, 0, 0]);
        // Indirect arguments: the clamp's compute read too.
        assert_eq!(host_global([0x80, 0x800], [0x10, 0x200], false), [0x80, 0x880, 0x10, 0x290]);
        assert!(!global_takes([ACCESS_NO_ACCESS, 0x80]));
        assert!(global_takes([0, 0]));
    }
}
