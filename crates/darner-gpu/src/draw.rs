//! Draws on the host GPU (decision 0007, step 3). A list keeps the state
//! the title sets for its draws (pipeline, descriptor heaps, root
//! arguments, vertex and index buffers, targets); each draw then brings the
//! host list up to date: the host pipeline and our root signature, the
//! user data the translated shaders read, the host copies of the buffers
//! and descriptors they read, and the states of the textures involved.
//! State the host keeps across draws (viewports, scissors, blend factor,
//! stencil reference, topology, targets) is set on the host list as the
//! title sets it.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::host::Trim;

/// 贴花堆碎片整理重定位计算（02384a60fda6f2d0）的调度统计。
/// Direct dispatches of the decal heap's defragment relocations (02384a60fda6f2d0), the groups they named,
/// and indirect dispatches whose group count is not known here.
static DEFRAG_DISPATCHES: AtomicU64 = AtomicU64::new(0);
static DEFRAG_GROUPS: AtomicU64 = AtomicU64::new(0);
static DEFRAG_INDIRECT: AtomicU64 = AtomicU64::new(0);

const DEFRAG_HASH: &str = "02384a60fda6f2d0";

pub(crate) fn defrag_counts() -> (u64, u64, u64) {
    (
        DEFRAG_DISPATCHES.load(Ordering::Relaxed),
        DEFRAG_GROUPS.load(Ordering::Relaxed),
        DEFRAG_INDIRECT.load(Ordering::Relaxed),
    )
}

fn note_defrag(p: &HostPipeline, groups: Option<u64>) {
    let Some(stage) = p.stages.first() else {
        return;
    };
    if stage.shader.hash != DEFRAG_HASH {
        return;
    }
    if let Some(groups) = groups {
        DEFRAG_DISPATCHES.fetch_add(1, Ordering::Relaxed);
        DEFRAG_GROUPS.fetch_add(groups, Ordering::Relaxed);
    } else {
        DEFRAG_INDIRECT.fetch_add(1, Ordering::Relaxed);
    }
}

use darner_shader::emit::{USER_VIEW_ADDRESS, UserData};
use darner_shader::resource::RootIndexedView;
use darner_shader::{ResourceType, RootType, UsedResource};

use crate::descriptor::View;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::core::Interface;

use crate::host::HostList;
use crate::object::This;
use crate::pipeline::host::{HostPipeline, RootViewBinding};

/// Shader interface metadata shared by every pipeline variant and draw.
pub(crate) struct TablePlan {
    groups: Vec<TableGroup>,
    // Direct entries can interleave slots. Preserve their declaration order
    // when recording resource reads, writes, and transitions.
    direct: Vec<(usize, usize)>,
}

struct TableGroup {
    slot: u8,
    has_cbv: bool,
    has_uav: bool,
    max_dword: u32,
    entries: Vec<UsedResource>,
    indexed: Vec<RootIndexedView>,
    // Descriptor number -> first declaration, matching the bind-time search.
    by_descriptor: Vec<(u32, usize)>,
    /// `DARNER_TABLE_CBV_ROOT`: the descriptors (by number) of constant
    /// buffers the shader reads as root views, left out of the entries (sorted).
    rooted: Vec<u32>,
}

impl TablePlan {
    /// The table groups of a stage's used resources; the constant buffers in
    /// `rooted` (the shader reads them as root views, `DARNER_TABLE_CBV_ROOT`)
    /// are none of a group's entries, unless the group is also read at a
    /// descriptor a root constant picks (`indexed`), which could be one of them.
    pub(crate) fn new(used: &[UsedResource], indexed: &[RootIndexedView], rooted: &[darner_shader::emit::TableCbv]) -> Self {
        let mut slots: Vec<_> = used
            .iter()
            .filter(|u| u.root == RootType::Table)
            .map(|u| u.slot)
            .collect();
        slots.sort_unstable();
        slots.dedup();
        let mut groups: Vec<_> = slots
            .iter()
            .map(|&slot| TableGroup {
                slot,
                has_cbv: false,
                has_uav: false,
                max_dword: 0,
                entries: Vec::new(),
                by_descriptor: Vec::new(),
                indexed: indexed.iter().filter(|v| v.table_slot == slot).copied().collect(),
                rooted: Vec::new(),
            })
            .collect();
        let mut direct = Vec::new();
        for &u in used.iter().filter(|u| u.root == RootType::Table) {
            let i = slots
                .binary_search(&u.slot)
                .expect("table slot collected from these declarations");
            let group = &mut groups[i];
            if u.kind == ResourceType::Cbv
                && group.indexed.is_empty()
                && u.table_offset_dwords.is_multiple_of(8)
                && rooted.iter().any(|c| c.slot == u.slot && c.dword == u.table_offset_dwords)
            {
                group.rooted.push(u.table_offset_dwords / 8);
                continue;
            }
            group.has_cbv |= u.kind == ResourceType::Cbv;
            group.has_uav |= u.kind == ResourceType::Uav;
            group.max_dword = group.max_dword.max(u.table_offset_dwords);
            direct.push((i, group.entries.len()));
            group
                .by_descriptor
                .push((u.table_offset_dwords / 8, group.entries.len()));
            group.entries.push(u);
        }
        for group in &mut groups {
            group.by_descriptor.sort_unstable();
            group.by_descriptor.dedup_by_key(|item| item.0);
            group.rooted.sort_unstable();
            group.rooted.dedup();
        }
        // A table every entry of which is a constant buffer read as a root view
        // is no group: nothing reads the table itself.
        let kept: Vec<bool> = groups.iter().map(|g| !g.entries.is_empty() || !g.indexed.is_empty()).collect();
        if kept.contains(&false) {
            let mut at = Vec::with_capacity(kept.len());
            let mut n = 0;
            for &k in &kept {
                at.push(n);
                n += usize::from(k);
            }
            for d in &mut direct {
                d.0 = at[d.0];
            }
            let mut i = 0;
            groups.retain(|_| {
                i += 1;
                kept[i - 1]
            });
        }
        Self { groups, direct }
    }

    /// Whether the table at root parameter `slot` has a declared entry at
    /// record `k` (its descriptor's dword over 8).
    pub(crate) fn declares(&self, slot: u8, k: u32) -> bool {
        self.groups.iter().any(|g| g.slot == slot && g.entry(k).is_some())
    }
}

impl TableGroup {
    fn entry(&self, descriptor: u32) -> Option<&UsedResource> {
        let i = self
            .by_descriptor
            .binary_search_by_key(&descriptor, |item| item.0)
            .ok()?;
        Some(&self.entries[self.by_descriptor[i].1])
    }

    fn needs_snapshot(&self, heap: &crate::descriptor::Heap, host_count: u32, table: u64) -> bool {
        let index_at = |dword: u32| {
            table
                .checked_add(u64::from(dword) * 4)
                .and_then(|end| heap.index(end))
        };
        match index_at(self.max_dword) {
            Some(i) => i >= host_count,
            None => self
                .entries
                .iter()
                .any(|u| index_at(u.table_offset_dwords).is_some_and(|i| i >= host_count)),
        }
    }
}

/// Counts of [`State::tables`] since the last [`table_line`]: groups, of them needing a
/// table of their own, direct entries, known tables found ready, known tables checked
/// again, tables made, their entries, entries a view of the list served, entries made
/// otherwise, tables made of more than 64, entries of tables checked again.
pub(crate) static TABLES: [AtomicU64; 11] = [const { AtomicU64::new(0) }; 11];

/// For the frame-rate line: [`TABLES`] per frame.
pub(crate) fn table_line(frames: f64) {
    let t: Vec<f64> = TABLES.iter().map(|a| a.swap(0, Ordering::Relaxed) as f64 / frames.max(1.0)).collect();
    tracing::info!(
        "descriptor tables per frame: {:.0} groups, {:.0} needing their own table; {:.0} entries mirrored at their place; tables of their own: {:.0} found ready, {:.0} known and checked again ({:.0} entries), {:.0} made ({:.0} of more than 64) with {:.0} entries, of which {:.0} from the list's views, {:.0} made",
        t[0], t[1], t[2], t[3], t[4], t[10], t[5], t[9], t[6], t[7], t[8]
    );
    if darner_shader::emit::table_cbv_root() {
        let r: Vec<f64> = TABLE_CBV_ROOTS.iter().map(|a| a.swap(0, Ordering::Relaxed) as f64 / frames.max(1.0)).collect();
        tracing::info!(
            "tables' constant buffers bound as root views (DARNER_TABLE_CBV_ROOT) per frame: {:.0} in the heap's twin, {:.0} in place, {:.0} copied; {:.0} zeros bound",
            r[TABLE_CBV_TWIN], r[TABLE_CBV_IN_PLACE], r[TABLE_CBV_COPIED], r[TABLE_CBV_ZEROS]
        );
    }
    if keep_tables() {
        let used = KEPT[0].swap(0, Ordering::Relaxed) as f64 / frames.max(1.0);
        let stale = KEPT[1].swap(0, Ordering::Relaxed) as f64 / frames.max(1.0);
        tracing::info!(
            "tables kept across frames (DARNER_KEEP_TABLES) per frame: {used:.0} used again, {stale:.0} dropped as stale; buffer copy changes {}, view epoch {}",
            crate::shadow::changes(),
            crate::descriptor::VIEW_EPOCH.load(Ordering::Relaxed)
        );
    }
    ref_line(frames);
    crate::table_buffers::bind::line(frames);
    crate::descriptor::host::skip_line(frames);
    if heap_memo() {
        let [hits, misses] = HEAP_MEMO.each_ref().map(|a| a.swap(0, Ordering::Relaxed) as f64 / frames.max(1.0));
        tracing::info!("view heap tables per frame (DARNER_HEAP_MEMO): {hits:.0} answers given again, {misses:.0} looked up");
    }
}

/// `DARNER_HEAP_MEMO=1` (off by default): [`State::heap_buffers`] and
/// [`State::heap_strides`] remember their last answer with the host list's recording
/// ([`HostList::recording`]) and the heaps set ([`State::heap_memo`]), and give it again
/// while both are the same, without looking up the heap, its table, or asking the list
/// ([`HostList::first_use`], a lock and a set) again. Forgotten when the heaps are set,
/// and when the state is reset or cleared. Read once.
///
/// After CNF-Larp as carried by Gimzzy-Larp 2.0.0 (GPL-3.0-or-later):
/// `LARP_FAST_HEAP_TABLES` (`draw.rs`, `heap_tables`).
fn heap_memo() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_HEAP_MEMO").is_some_and(|v| v == "1"))
}

/// [`heap_memo`], since the last [`table_line`]: answers given again, answers looked up.
static HEAP_MEMO: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The answer `memo` holds for the list's recording `recording` and the heaps `heaps`.
fn memo_hit(memo: &(u64, [usize; 2], u64), recording: u64, heaps: [usize; 2]) -> Option<u64> {
    (memo.0 == recording && memo.1 == heaps && memo.2 != 0).then_some(memo.2)
}

#[cfg(test)]
mod heap_memo_tests {
    use super::{State, memo_hit};

    #[test]
    fn the_memo_answers_only_for_its_recording_and_heaps() {
        let memo = (7, [0x100, 0x200], 0x9000);
        assert_eq!(memo_hit(&memo, 7, [0x100, 0x200]), Some(0x9000));
        // Another recording of the list (reset since), or another list.
        assert_eq!(memo_hit(&memo, 8, [0x100, 0x200]), None);
        // Other heaps.
        assert_eq!(memo_hit(&memo, 7, [0x300, 0x200]), None);
        assert_eq!(memo_hit(&memo, 7, [0x100, 0]), None);
        // Nothing remembered (or no answer then).
        assert_eq!(memo_hit(&(7, [0x100, 0x200], 0), 7, [0x100, 0x200]), None);
        assert_eq!(memo_hit(&Default::default(), 0, [0; 2]), None);
    }

    #[test]
    fn setting_heaps_clearing_or_resetting_forgets_the_memo() {
        let remembered = [(7, [0x100, 0x200], 0x9000); 2];
        let mut state = State::default();
        state.heap_memo = remembered;
        state.set_heaps(&[]);
        assert_eq!(state.heap_memo, [Default::default(); 2]);
        state.heap_memo = remembered;
        state.clear_state(std::ptr::null_mut());
        assert_eq!(state.heap_memo, [Default::default(); 2]);
        state.heap_memo = remembered;
        state.reset(std::ptr::null_mut());
        assert_eq!(state.heap_memo, [Default::default(); 2]);
    }
}

/// `DARNER_REF_STATS=1` (off by default): where the buffer references draws and
/// dispatches resolve lie, in the graphics heap's twin or elsewhere, and why tables
/// get tables of their own ([`ref_line`]). For the address-offset design: a
/// reference in the twin is its twin address plus an offset.
fn ref_stats() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_REF_STATS").is_some_and(|v| v == "1"))
}

const REF_ROOT_CBV: usize = 0;
const REF_ROOT_VIEW: usize = 1;
const REF_VERTEX: usize = 2;
const REF_INDEX: usize = 3;
const REF_INDIRECT: usize = 4;
const REF_TABLE_CBV: usize = 5;
const REF_TABLE_BUFFER: usize = 6;
const REF_TABLE_TEXTURE: usize = 7;
const REF_KINDS: usize = 8;

/// Per kind of reference: [in a table mirrored at its place or no table: twin,
/// elsewhere; in a table of its own: twin, elsewhere].
static REFS: [AtomicU64; REF_KINDS * 4] = [const { AtomicU64::new(0) }; REF_KINDS * 4];

/// Table groups: 0 of their own for constant buffers, 1 of their own for another
/// reason, 2 of 0 with every constant buffer in the twin, 3 of 2 with every one on
/// 16 bytes, 4 groups whose table lies in the twin, 5 constant buffers in the twin
/// on 256 bytes, 6 in the twin not on 256, 7 constant buffers' bytes in the twin,
/// 8 constant buffers' bytes elsewhere.
static REF_GROUPS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];

/// Table groups at a bind against the last bind of the same table in the list
/// ([`State::note_table_refs`]): by class (own for constant buffers, own as past
/// the host's copy, mirrored in place) times [`RecordsSeen`]; then, both binds
/// with a fill version, [`FillSeen`] at 12 and 13.
static TABLE_RECORDS: [AtomicU64; 14] = [const { AtomicU64::new(0) }; 14];
/// Entries of bound tables against their last sight in the list, by heap
/// address (`DARNER_REF_STATS`): constant same, constant rewritten, other
/// same, other rewritten, first sight.
static ENTRY_RECORDS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// A group's records at a bind against those at the table's last bind: the
/// hashes of its constant buffer entries' records and of its other entries'.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RecordsSeen {
    First = 0,
    Same = 1,
    Constants = 2,
    Others = 3,
}

/// Fill versions against records, both binds described (`DARNER_TABLEFILL`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FillSeen {
    /// The same version with other records: a write the fills did not see.
    SameVersionOtherRecords = 12,
    /// Another version with the same records.
    OtherVersionSameRecords = 13,
}

/// The compare of [`State::note_table_refs`]: `stored` and `now` as (constant
/// records' hash, other records' hash, fill version; 0 not described).
fn records_between(stored: Option<(u64, u64, u64)>, now: (u64, u64, u64)) -> (RecordsSeen, Option<FillSeen>) {
    let Some((constants, others, version)) = stored else {
        return (RecordsSeen::First, None);
    };
    let seen = if others != now.1 {
        RecordsSeen::Others
    } else if constants != now.0 {
        RecordsSeen::Constants
    } else {
        RecordsSeen::Same
    };
    let fill = if version == 0 || now.2 == 0 {
        None
    } else if version == now.2 && seen != RecordsSeen::Same {
        Some(FillSeen::SameVersionOtherRecords)
    } else if version != now.2 && seen == RecordsSeen::Same {
        Some(FillSeen::OtherVersionSameRecords)
    } else {
        None
    };
    (seen, fill)
}

/// Classes of the 65,536-slot chunks of the title's view heap ([`chunk_class`]):
/// 0-4, 5, 6-8, 9 and above.
const CHUNK_CLASSES: usize = 4;
const CHUNK_CLASS_NAMES: [&str; CHUNK_CLASSES] = ["chunks 0-4", "chunk 5", "chunks 6-8", "chunks 9+"];

/// The class of the chunk slot `index` of the title's view heap lies in.
fn chunk_class(index: u32) -> usize {
    match index >> 16 {
        0..=4 => 0,
        5 => 1,
        6..=8 => 2,
        _ => 3,
    }
}

#[cfg(test)]
mod chunk_class_tests {
    use super::chunk_class;

    #[test]
    fn slots_fall_in_their_chunk_class() {
        let chunk = |c: u32| c << 16;
        assert_eq!(chunk_class(0), 0);
        assert_eq!(chunk_class(chunk(5) - 1), 0);
        assert_eq!(chunk_class(chunk(5)), 1);
        assert_eq!(chunk_class(chunk(6) - 1), 1);
        assert_eq!(chunk_class(chunk(6)), 2);
        assert_eq!(chunk_class(chunk(9) - 1), 2);
        assert_eq!(chunk_class(chunk(9)), 3);
        assert_eq!(chunk_class(u32::MAX), 3);
    }
}

/// Outcomes of an entry mirrored at its place ([`State::table_entry`]): the record
/// unchanged with the quick answer, unchanged otherwise, made, nothing to make, and the
/// same entry known in the list already (`DARNER_TABLE_SAME`).
const ENTRY_QUICK: usize = 0;
const ENTRY_UNCHANGED: usize = 1;
const ENTRY_MADE: usize = 2;
const ENTRY_NONE: usize = 3;
const ENTRY_SAME: usize = 4;
const ENTRY_OUTCOMES: usize = 5;

/// `DARNER_REF_STATS`: entries mirrored at their place by [`chunk_class`] times outcome.
static ENTRY_CHUNKS: [AtomicU64; CHUNK_CLASSES * ENTRY_OUTCOMES] =
    [const { AtomicU64::new(0) }; CHUNK_CLASSES * ENTRY_OUTCOMES];

/// `DARNER_REF_STATS`: tables of their own made anew ([`TABLES`] 5 to 8) by the
/// [`chunk_class`] of the title's slot their table begins at, times: tables, their
/// entries, entries from the list's views, entries made otherwise.
static MADE_CHUNKS: [AtomicU64; CHUNK_CLASSES * 4] = [const { AtomicU64::new(0) }; CHUNK_CLASSES * 4];

/// Table groups by the 65,536-slot chunk of the title's view heap their table
/// begins in (the last: that chunk and above).
static REF_CHUNKS: [AtomicU64; 24] = [const { AtomicU64::new(0) }; 24];

/// Pages of 1,024 slots of the title's view heap tables touched, by the frame
/// the title had presented when they were translated: one bitmap per frame of
/// the last four ([`note_ref_page`]); sums of distinct pages per frame and per
/// four frames, and how many frames were summed.
const REF_PAGES: usize = 1 << 11;
struct RefPages {
    frames: [u64; 4],
    maps: [[u64; REF_PAGES / 64]; 4],
}
static REF_PAGE_MAPS: std::sync::Mutex<RefPages> =
    std::sync::Mutex::new(RefPages { frames: [u64::MAX; 4], maps: [[0; REF_PAGES / 64]; 4] });
static REF_PAGE_SUMS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Marks the pages of a table at slot `first` of `n` slots in this frame's map;
/// when a frame's map is reused, adds what it and the four held up to.
fn note_ref_page(first: u32, n: u32) {
    let frame = crate::queue::presented();
    let mut p = REF_PAGE_MAPS.lock().unwrap_or_else(|e| e.into_inner());
    let i = (frame % 4) as usize;
    if p.frames[i] != frame {
        if p.frames[i] != u64::MAX {
            let one: u32 = p.maps[i].iter().map(|w| w.count_ones()).sum();
            let mut all = [0u64; REF_PAGES / 64];
            for m in &p.maps {
                for (a, w) in all.iter_mut().zip(m) {
                    *a |= w;
                }
            }
            let four: u32 = all.iter().map(|w| w.count_ones()).sum();
            REF_PAGE_SUMS[0].fetch_add(u64::from(one), Ordering::Relaxed);
            REF_PAGE_SUMS[1].fetch_add(u64::from(four), Ordering::Relaxed);
            REF_PAGE_SUMS[2].fetch_add(1, Ordering::Relaxed);
        }
        p.frames[i] = frame;
        p.maps[i] = [0; REF_PAGE_MAPS_WORDS];
    }
    let last = first.saturating_add(n.max(1) - 1);
    for page in (first >> 10)..=(last >> 10) {
        let page = (page as usize).min(REF_PAGES - 1);
        p.maps[i][page / 64] |= 1 << (page % 64);
    }
}
const REF_PAGE_MAPS_WORDS: usize = REF_PAGES / 64;

/// Every 500th table start past chunk 5, in the order lists were translated:
/// (frames the title had presented then, slot).
static REF_SAMPLES: std::sync::Mutex<std::collections::VecDeque<(u64, u32)>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());

fn note_ref(kind: usize, address: u64, len: u64, own_table: bool) {
    let twin = crate::heap_twin::contains(address, len.max(1));
    crate::tally::add(&REFS[kind * 4 + usize::from(own_table) * 2 + usize::from(!twin)], 1);
}

/// For [`table_line`]: [`REFS`] and [`REF_GROUPS`] per frame.
fn ref_line(frames: f64) {
    if !ref_stats() {
        return;
    }
    let r: Vec<f64> = REFS.iter().map(|a| a.swap(0, Ordering::Relaxed) as f64 / frames.max(1.0)).collect();
    let g: Vec<f64> = REF_GROUPS.iter().map(|a| a.swap(0, Ordering::Relaxed) as f64 / frames.max(1.0)).collect();
    let k = |kind: usize| format!("{:.0}/{:.0} own {:.0}/{:.0}", r[kind * 4], r[kind * 4 + 1], r[kind * 4 + 2], r[kind * 4 + 3]);
    tracing::info!(
        "buffer references per frame (twin/elsewhere; in tables of their own twin/elsewhere): root constant buffers {}, root views {}, vertex {}, index {}, indirect arguments {}, table constant buffers {}, table buffers {}, table textures {}",
        k(REF_ROOT_CBV), k(REF_ROOT_VIEW), k(REF_VERTEX), k(REF_INDEX), k(REF_INDIRECT), k(REF_TABLE_CBV), k(REF_TABLE_BUFFER), k(REF_TABLE_TEXTURE)
    );
    tracing::info!(
        "tables of their own per frame: {:.0} for constant buffers ({:.0} with all in the twin, {:.0} of them all on 16 bytes), {:.0} for another reason; {:.0} groups' tables in the twin; constant buffers in the twin {:.0} on 256 bytes, {:.0} not; constant buffer bytes {:.0} KB in the twin, {:.0} KB elsewhere",
        g[0], g[2], g[3], g[1], g[4], g[5], g[6], g[7] / 1024.0, g[8] / 1024.0
    );
    let t: Vec<f64> = TABLE_RECORDS.iter().map(|a| a.swap(0, Ordering::Relaxed) as f64 / frames.max(1.0)).collect();
    let c = |class: usize| {
        let t = &t[class * 4..class * 4 + 4];
        format!("{:.0} first, {:.0} same, {:.0} constants differ, {:.0} others differ", t[0], t[1], t[2], t[3])
    };
    tracing::info!(
        "table records between binds per frame (DARNER_REF_STATS): own for constants: {}; past the host's copy: {}; in place: {}; fill versions: same version other records {:.0}, other version same records {:.0}",
        c(0), c(1), c(2), t[12], t[13]
    );
    let e: Vec<f64> = ENTRY_RECORDS.iter().map(|a| a.swap(0, Ordering::Relaxed) as f64 / frames.max(1.0)).collect();
    tracing::info!(
        "table entries between binds per frame, by heap address (DARNER_REF_STATS): constant buffers {:.0} same, {:.0} rewritten; others {:.0} same, {:.0} rewritten; {:.0} first",
        e[0], e[1], e[2], e[3], e[4]
    );
    let c: Vec<String> = REF_CHUNKS
        .iter()
        .map(|a| format!("{:.0}", a.swap(0, Ordering::Relaxed) as f64 / frames.max(1.0)))
        .collect();
    tracing::info!("table groups per frame by 64K-slot chunk of the title's view heap: {}", c.join(" "));
    let per = |a: &AtomicU64| a.swap(0, Ordering::Relaxed) as f64 / frames.max(1.0);
    let o: Vec<f64> = ENTRY_CHUNKS.iter().map(per).collect();
    let m: Vec<f64> = MADE_CHUNKS.iter().map(per).collect();
    let by_class = |row: &dyn Fn(usize) -> String| {
        CHUNK_CLASS_NAMES.iter().enumerate().map(|(k, name)| format!("{name}: {}", row(k))).collect::<Vec<_>>().join("; ")
    };
    tracing::info!(
        "table entries mirrored at their place per frame by chunk of the title's view heap (DARNER_REF_STATS): {}",
        by_class(&|k| {
            let o = &o[k * ENTRY_OUTCOMES..(k + 1) * ENTRY_OUTCOMES];
            format!(
                "{:.0} unchanged (quick), {:.0} unchanged (locked), {:.0} made, {:.0} none, {:.0} known in the list",
                o[ENTRY_QUICK], o[ENTRY_UNCHANGED], o[ENTRY_MADE], o[ENTRY_NONE], o[ENTRY_SAME]
            )
        })
    );
    tracing::info!(
        "tables of their own made per frame by chunk of the title's view heap (DARNER_REF_STATS): {}",
        by_class(&|k| {
            let m = &m[k * 4..k * 4 + 4];
            format!("{:.0} tables, {:.0} entries, {:.0} from the list's views, {:.0} made", m[0], m[1], m[2], m[3])
        })
    );
    let w: Vec<String> = crate::descriptor::WRITE_CHUNKS
        .iter()
        .map(|a| format!("{:.0}", a.swap(0, Ordering::Relaxed) as f64 / frames.max(1.0)))
        .collect();
    tracing::info!("view slots the title wrote per frame by 64K-slot chunk: {}", w.join(" "));
    let w: Vec<String> = crate::descriptor::SYNC_CHUNKS
        .iter()
        .map(|a| format!("{:.0}", a.swap(0, Ordering::Relaxed) as f64 / frames.max(1.0)))
        .collect();
    tracing::info!("view slots the heap sync found changed per frame by 64K-slot chunk: {}", w.join(" "));
    let s: Vec<String> = {
        let mut s = REF_SAMPLES.lock().unwrap_or_else(|e| e.into_inner());
        s.drain(..).map(|(frame, slot)| format!("{frame}:{slot}")).collect()
    };
    tracing::info!("table starts past chunk 5, every 500th (presented:slot): {}", s.join(" "));
    let n = REF_PAGE_SUMS[2].swap(0, Ordering::Relaxed).max(1) as f64;
    tracing::info!(
        "pages of 1,024 view slots tables touched: {:.0} a frame, {:.0} in four frames",
        REF_PAGE_SUMS[0].swap(0, Ordering::Relaxed) as f64 / n,
        REF_PAGE_SUMS[1].swap(0, Ordering::Relaxed) as f64 / n
    );
    crate::viewpages::line();
}

/// A root argument as the title set it.
#[derive(Debug, Clone, Default, PartialEq)]
enum Root {
    #[default]
    None,
    /// A descriptor table's first descriptor (an address in a heap).
    Table(u64),
    Constants(Vec<u32>),
    /// A root view's GPU address.
    View(u64),
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct VertexView {
    address: u64,
    size: u32,
    stride: u32,
}

/// The native output's size from `DARNER_NATIVE_OUTPUT` (`<width>x<height>`,
/// set by the runner with `DARNER_NATIVE_1440P`), 2560x1440 when it is not
/// set or not a size.
#[cfg(any(windows, test))]
fn native_output_size(value: Option<&str>) -> (f32, f32) {
    value
        .and_then(|v| {
            let (w, h) = v.trim().split_once(['x', 'X'])?;
            let (w, h) = (w.trim().parse::<u32>().ok()?, h.trim().parse::<u32>().ok()?);
            (w > 0 && h > 0).then_some((w as f32, h as f32))
        })
        .unwrap_or((2560.0, 1440.0))
}

#[cfg(any(windows, test))]
fn rectangle_vertex_bounds(v: VertexView, count: u32, first: u32) -> Option<(u64, u64, u32)> {
    let stride = u64::from(v.stride);
    let offset = u64::from(first).checked_mul(stride)?;
    let from = v.address.checked_add(offset)?;
    let end = (u64::from(first) + u64::from(count)).checked_mul(stride)?;
    let src_bytes = u64::from(count / 3).checked_mul(3)?.checked_mul(stride)?;
    from.checked_add(src_bytes)?;
    if v.address == 0 || stride == 0 || end > u64::from(v.size) {
        return None;
    }
    let dst_bytes = u32::try_from(u64::from(count / 3).checked_mul(6)?.checked_mul(stride)?).ok()?;
    Some((from, src_bytes, dst_bytes))
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct IndexView {
    address: u64,
    size: u32,
    format: u32,
}

/// Host states of a depth target, and of a texture shaders read.
const DEPTH_WRITE: u32 = 0x10;
const DEPTH_READ: u32 = 0x20;
const SHADER_RESOURCE: u32 = 0x40 | 0x80;

thread_local! {
    /// While a draw is prepared (`State::bind`, then its targets' states):
    /// the depth target the draw only tests (0: none, or one it writes),
    /// and whether a view its shaders read is of that same texture.
    static TESTED_DEPTH: std::cell::Cell<(usize, bool)> =
        const { std::cell::Cell::new((0, false)) };
    /// While a stage's tables are walked (`State::tables`): whether that
    /// stage's shader can store to buffers (`Translated::stores`).
    static STORES: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    /// While a pipeline is bound (`State::bind`): whether the unordered views
    /// of twins it names count as written ([`twin_uav_writes`]).
    static TWIN_UAV_WRITES: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    /// While a stage's tables are walked: whether small placed buffer views
    /// of them are read from copies on the card ([`crate::host::card_copy`]).
    static CARD_TABLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// While `State::early_textures` runs the texture pass: the
    /// milliseconds and the bytes that run may take, in place of the
    /// pass's own per frame.
    static PASS_BUDGET: std::cell::Cell<Option<(u64, u64, bool)>> = const { std::cell::Cell::new(None) };
    /// Entries of tables not made afresh that the list of this epoch
    /// Direct-mapped O(1) cache of table entries this recording epoch
    /// ([`HostList::epoch`]) brought up to date, and whether that read the
    /// tested depth target ([`table_same`]).
    static SAME_ENTRIES: std::cell::RefCell<SameEntryCache> =
        const { std::cell::RefCell::new(SameEntryCache::new()) };
}

/// A table entry as [`SAME_ENTRIES`] knows it: its handle, the heap, read as
/// what, the record, the depth target the draw only tests.
type SameEntry = (u64, usize, ResourceType, [u64; 4], usize);

struct SameEntryCache {
    slots: Vec<(u64, SameEntry, bool)>,
}

impl SameEntryCache {
    const SIZE: usize = 512;

    const fn new() -> Self {
        Self { slots: Vec::new() }
    }

    #[inline]
    fn slot_index(key: &SameEntry) -> usize {
        let mut h = key.0 ^ (key.1 as u64).rotate_left(17) ^ key.3[0].rotate_left(7) ^ key.3[1];
        h = h.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        (h >> (64 - 9)) as usize // 512 slots
    }

    #[inline]
    fn get(&self, epoch: u64, key: &SameEntry) -> Option<bool> {
        if self.slots.is_empty() {
            return None;
        }
        let idx = Self::slot_index(key);
        let (slot_epoch, slot_key, depth) = &self.slots[idx];
        (*slot_epoch == epoch && slot_key == key).then_some(*depth)
    }

    #[inline]
    fn insert(&mut self, epoch: u64, key: SameEntry, depth: bool) {
        if self.slots.is_empty() {
            let empty_key: SameEntry = (0, 0, ResourceType::Cbv, [0; 4], 0);
            self.slots.resize(Self::SIZE, (0, empty_key, false));
        }
        let idx = Self::slot_index(&key);
        self.slots[idx] = (epoch, key, depth);
    }
}

/// Whether the reflections' miss program for opaque surfaces is left out, `keep` being what
/// `DARNER_RAYMISS_KEEP` asked (`None`: unset) and `estimated` whether the reflection stand-in
/// follows the program with `DARNER_RAYMISS_ESTIMATED=1` (`DARNER_AMBIENT_SPECULAR` set,
/// `crate::ambient::specular_on`, and `crate::ambient::on(Role::Miss)`; asked only when `keep` is
/// unset and the title's rays find nothing).
///
/// Left out with ray tracing off, what its rays did not resolve holds earlier frames' bytes, and
/// the reflections feed them back frame after frame (the half-size reflection image is resolved
/// from the frame before): colour noise over a convex mirror and glowing blue patches on a cell
/// floor (a fork's frame capture, 2026-11-29, RTX 4070 Ti SUPER, Series S). It is left out for the
/// sky's light it gives each ray, a white grain on floors at a grazing angle (2026-11-27, the
/// house's parquet); with the stand-in that light is replaced by the estimate along the reflected
/// direction, and the fork's run with it kept had clean floors, mirror and glass. Port of
/// a contributor's fork commit 5c212d21b (fork PR #3580), where it was on whenever the stand-in was.
fn miss_left_out(keep: Option<bool>, estimated: impl FnOnce() -> bool) -> bool {
    match keep {
        Some(keep) => !keep,
        None => !crate::pipeline::rays_found() && !estimated(),
    }
}

#[cfg(test)]
mod miss_tests {
    use super::miss_left_out;

    #[test]
    fn an_explicit_keep_decides_and_the_estimate_is_not_asked() {
        assert!(!miss_left_out(Some(true), || panic!("not asked")));
        assert!(miss_left_out(Some(false), || panic!("not asked")));
    }

    #[test]
    fn unset_the_estimate_runs_the_program_with_ray_tracing_off() {
        // The tests run with no ray tracing: the title's rays find nothing.
        assert!(miss_left_out(None, || false));
        assert!(!miss_left_out(None, || true));
    }
}

/// Whether [`State::bring_bake_sources`] synchronously uploads the exact
/// textures referenced by a decoration bake draw (`DARNER_BAKE_SOURCES=0`: off).
fn bake_sources_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_BAKE_SOURCES").is_none_or(|v| v != "0"))
}

/// Resolves the synchronous full-heap texture pass budget before decoration
/// bakes: when `DARNER_BAKE_SOURCES` is enabled (the default) and
/// `DARNER_BAKE_TEXTURES_MS` is not explicitly set, return `0` so decoration
/// bakes upload only their own referenced sources instead of stalling for up
/// to 1,500 ms uploading thousands of unrelated world textures synchronously.
fn resolve_bake_ms(explicit: Option<u64>, sources_on: bool) -> u64 {
    match explicit {
        Some(ms) => ms,
        None if sources_on => 0,
        None => 1500,
    }
}

/// The milliseconds of every frame the pass that uploads textures picked
/// by index takes before a shader that picks by index has asked for it
/// (`DARNER_EARLY_TEXTURES_MS`, 12; 0: never, as before), and the
/// milliseconds the full-heap pass may take just before a draw of the title's
/// decoration bake (`DARNER_BAKE_TEXTURES_MS`, default 0 when
/// `DARNER_BAKE_SOURCES=1`, else 1500).
///
/// The pass ran only from the first world frame on, where it met some
/// 24,000 slots at once and needed 60-80 frames for them. The title bakes
/// its characters' skin and decorations into textures of its own while it
/// loads, 159-1,165 frames before that (runs 156-174), with a pixel shader
/// that picks its sources by index: whatever was not on the card then was
/// baked as nothing, once, for the run. On the console a texture is there
/// when its bytes are.
fn early_budgets() -> (u64, u64) {
    static MS: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    *MS.get_or_init(|| {
        let parse = |name: &str| std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok());
        (
            parse("DARNER_EARLY_TEXTURES_MS").unwrap_or(12),
            resolve_bake_ms(parse("DARNER_BAKE_TEXTURES_MS"), bake_sources_on()),
        )
    })
}

/// Whether the flights in the air are settled before a bake reads title
/// memory on the CPU (`DARNER_BAKE_SETTLE=0`: no).
///
/// 2026-11-28: skin with colour noise like TV static at night.
fn bake_settle() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_BAKE_SETTLE").is_none_or(|v| v != "0"))
}

/// The title memory (from, to) of the texture a bake's source slot views,
/// all its levels: of a view placed in memory, the bytes its description
/// takes there; of a texture resource, its console memory. `None`: not
/// known (a buffer, no size).
fn bake_source_memory(view: &View) -> Option<(usize, usize)> {
    let (at, len) = match view {
        View::Placed(false, desc_words, desc) => (
            u64::from(desc[10]) | u64::from(desc[11]) << 32,
            crate::resource::placed_bytes_from(desc_words, 0)?,
        ),
        View::Shader(resource, _) => {
            let resource = *resource as This;
            (crate::resource::texture_memory(resource)?.0 as u64, crate::resource::texture_bytes(resource)?)
        }
        _ => return None,
    };
    Some((at as usize, at.saturating_add(len) as usize))
}

/// Whether a draw of the title's bake finds the textures it picks by index
/// as title memory has them at that moment (`DARNER_BAKE_EXACT=0`: as the
/// pass leaves them, as before). The pass looks at a slot whose memory was
/// written or mapped a frame or two later, by when the rest of it has
/// landed, and at one uploaded whole a few frames later again, for a title
/// that fills memory unnoticed: a bake in between took the bytes from before
/// (another texture's), and what it bakes stays: coloured specks all over
/// the waitress's face for the whole diner scene (run n01), none in other
/// runs. So the pass ahead of a bake takes those slots too, and its uploads
/// wait for title memory that is being remapped (`crate::texture` `BAKING`).
fn bake_exact() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_BAKE_EXACT").is_none_or(|v| v != "0"))
}

/// Whether a texture found changed with nothing to tell of it is looked at
/// again in the next frame (`DARNER_RECHECK_SOON=0`: after four, as
/// before).
fn recheck_soon() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_RECHECK_SOON").is_none_or(|v| v != "0"))
}

/// Frames ahead the pass before a bake takes slots from that are due only
/// then ([`bake_exact`]): those of notices (1 and 2), and the first looks
/// again ([`RECHECK_FRAMES`]), these at the frame's first bake alone (a
/// look reads 48 KiB, and a frame bakes up to sixteen times).
const BAKE_AHEAD: [u64; 2] = [12, 2];

/// What [`crate::descriptor::host::HostHeap::texture_news`] said when the
/// pass before a bake last served all there was, plus one (0: it did not):
/// until something is new, the next bakes of the frame need no pass.
static BAKE_SERVED: AtomicU64 = AtomicU64::new(0);

/// The counts [`State::bring_bake_sources`] keeps, since the start: bake
/// draws; sources found; of them, already what title memory holds; slots
/// that showed another view; textures without a host copy yet; host
/// written textures published; sources whose memory is not mapped; host
/// copies that held other bytes; uploads that could not be made.
const BAKE_SOURCE_COUNTS: usize = 9;
static BAKE_SOURCES: [AtomicU64; BAKE_SOURCE_COUNTS] = [const { AtomicU64::new(0) }; BAKE_SOURCE_COUNTS];

/// The records of its decorations a bake reads ([`State::bake_sources`]),
/// from the words of a constant buffer of its: the first and the end record
/// at byte 0x78, if they make a range of at most 256 records.
fn bake_record_range(constants: &[u32]) -> Option<(u32, u32)> {
    const RANGE_AT: usize = 0x78 / 4;
    const MOST_RECORDS: u32 = 256;
    match constants.get(RANGE_AT..RANGE_AT + 2) {
        Some(&[first, end]) if end > first && end - first <= MOST_RECORDS => Some((first, end)),
        _ => None,
    }
}

/// The slot numbers among `words` (each once, in the order they come: the
/// constants' first, at most 1,024): those not 0 that `names_texture` says
/// hold a texture view.
fn bake_candidates(words: Vec<u32>, names_texture: impl Fn(u32) -> bool) -> Vec<u32> {
    const MOST_SOURCES: usize = 1024;
    let mut seen = std::collections::HashSet::new();
    words
        .into_iter()
        .filter(|&w| w != 0 && seen.insert(w) && names_texture(w))
        .take(MOST_SOURCES)
        .collect()
}

/// Says why a bake's source could not be brought up to date (the first
/// 64 times): the bake reads it as it stands.
fn bake_source_failed(index: u32, view: &View, why: &str) {
    static SAID: AtomicU64 = AtomicU64::new(0);
    if SAID.fetch_add(1, Ordering::Relaxed) < 64 {
        let text: String = format!("{view:?}").chars().take(200).collect();
        tracing::warn!(slot = index, frame = crate::frame::current(), "a decoration bake's source was not brought up to date: {why}; {text}");
    }
}

/// Adds one bake's counts to [`BAKE_SOURCES`] and says them: every bake
/// that found a source not up to date (the first 256), and the totals at
/// bakes 1, 2, 4, 8 ...
fn note_bake_sources(frame: u64, n: [u64; BAKE_SOURCE_COUNTS]) {
    static SAID: AtomicU64 = AtomicU64::new(0);
    let all: Vec<u64> = BAKE_SOURCES
        .iter()
        .zip(n)
        .map(|(total, one)| total.fetch_add(one, Ordering::Relaxed) + one)
        .collect();
    let stale = n[3] + n[4] + n[7] + n[5];
    if stale > 0 && SAID.fetch_add(1, Ordering::Relaxed) < 256 {
        tracing::info!(
            frame,
            sources = n[1],
            current = n[2],
            showed_another_view = n[3],
            no_host_copy = n[4],
            other_bytes = n[7],
            host_written_published = n[5],
            not_mapped = n[6],
            failed = n[8],
            "a decoration bake's sources were not what title memory holds: brought up to date before the bake (DARNER_BAKE_SOURCES=0: not)"
        );
    }
    if all[0].is_power_of_two() {
        tracing::info!(
            bakes = all[0],
            sources = all[1],
            current = all[2],
            showed_another_view = all[3],
            no_host_copy = all[4],
            other_bytes = all[7],
            host_written_published = all[5],
            not_mapped = all[6],
            failed = all[8],
            "decoration bakes' sources, since the start"
        );
    }
}

/// Free-threaded wrapper around a reusable upload-only [`HostList`] protected
/// by [`BAKE_UPLOAD`]. D3D12 command allocators, lists, and retained COM
/// resources are free-threaded when externally synchronized.
struct BakeList(HostList);
// SAFETY: accessed exclusively under `BAKE_UPLOAD`'s mutex.
unsafe impl Send for BakeList {}

/// Serializes synchronous one-shot ped/decoration bake uploads across
/// concurrent `DARNER_THIN=1` recording threads and owns the reusable
/// upload-only host command list.
static BAKE_UPLOAD: std::sync::Mutex<Option<BakeList>> = std::sync::Mutex::new(None);

/// Pending descriptor publications for a synchronous bake upload pass: slots
/// stay on `neutral()` (or their previous compatible view) until the dedicated
/// upload list has finished executing on the host GPU.
struct BakeSync {
    publish: Vec<(u32, u64, u64)>,
    keep: Vec<std::sync::Arc<crate::resource::HostTexture>>,
}

/// The pixel shaders of the title's decoration bake, by the first 16 hex digits of their hash as the
/// frame listings print it. They draw into a 256x256 corner of 2048x2048
/// targets and name no texture in a table.
pub(crate) const BAKE_PIXEL_SHADERS: [&str; 13] = [
    "c0a7fe77b1862e10",
    "0d1575a396dfe513",
    "b7cfd8dda91ebb6b",
    "280967ad158cee0b",
    "fa455c8a3c32577b",
    "d126bcae5d5d8d26",
    "fcee612943c008e0",
    // From the port source: one-time env BRDF / area light / hair phase LUT integration
    // (the port source e4d137db, #335): dropped once, these targets stay zeroed (black
    // skin, crushed interiors).
    "a467d848ace5810d",
    "8992ac65c3b6b5eb",
    "f9b6e2728e0628b0",
    "1b86ffadd1d70850",
    "8919e24c5ce2816a",
    "2a0d503ba0532798",
];

/// Geometry stages shared by every ped texture compositor / decoration bake
/// permutation (`vertex 089d6271be6650ef` fullscreen-triangle ped baker and
/// `mesh d4111a6e6ea49d91` decoration projection mesh), catching pixel-shader
/// permutations beyond `BAKE_PIXEL_SHADERS`.
const BAKE_GEOMETRY_SHADERS: [&str; 2] = ["089d6271be6650ef", "d4111a6e6ea49d91"];

/// Whether `shader` is a program of the title's decoration bake.
fn bake_shader(shader: &crate::pipeline::Shader) -> bool {
    let h = shader.hash.as_str();
    BAKE_PIXEL_SHADERS.contains(&h) || BAKE_GEOMETRY_SHADERS.contains(&h)
}

/// Whether a draw with the title pipeline `pipeline` bound gets the pass of
/// its own ahead of a bake ([`State::early_textures`]) by its programs:
/// written-down lists (`crate::list::thin`) translate such draws at the
/// title's call. The bakes [`State::is_bake_draw`] finds by their targets
/// alone are not known at the bind.
pub(crate) fn bake_pipeline(pipeline: This) -> bool {
    early_budgets().1 > 0 && crate::pipeline::shaders_any(pipeline, bake_shader)
}

/// Since the start: early runs of the texture pass, and those of them
/// made for a bake draw.
pub(crate) static EARLY_TEXTURE_PASSES: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Whether a buffer range a shader names through an unordered access view
/// is given to shaders as written (snapshot before the submission, compare
/// and write back after) only if that shader's code can store to buffers.
/// The title binds buffers its shaders only read through such views, and
/// every range declared costs a snapshot and a compare of its bytes: 3.97
/// GB a frame in 31 submissions, 0.49 s of snapshots and 0.28 s of
/// comparing (run 28). On by default; `DARNER_WRITE_SKIP=0` declares
/// every such range, as before.
fn write_skip() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_WRITE_SKIP").is_none_or(|v| v != "0"))
}

/// A run of indirect records clamped in one pass ([`windows`]): the host
/// copy they came from (its number), their kind and stride, the offset of
/// the first in that copy, how many, and the list's scratch buffer that
/// holds them clamped, record `i` at `i * step`.
#[derive(Clone)]
struct Window {
    copy: u64,
    kind: u32,
    stride: u32,
    /// How far apart the records are in the copy, and in the scratch
    /// buffer: what the title walks them by ([`windows`]).
    step: u32,
    base: u64,
    records: u32,
    scratch: ID3D12Resource,
}

/// The most records clamped in one pass ([`windows`]).
const WINDOW_MOST: u64 = 64;

/// Whether indirect draws that read record after record of one argument
/// buffer are clamped a window at a time (`DARNER_INDIRECT_WINDOW=1`; off
/// by default).
///
/// The title issues its mesh draws one record per call, each from the next
/// slot of the same argument buffer: 3,460 a frame in gameplay, and before
/// each our clamp ran as a compute dispatch of its own between two waits,
/// so the card went from drawing to compute and back for every record. In
/// the timing run of the lit scene (run 79) a shadow draw of next to
/// nothing cost 14-16 microseconds, 4,126 records a frame.
///
/// With the switch, when a draw asks for a record a short step after the
/// one drawn before, the clamp takes that record and the ones that step
/// apart after it (16, then twice as many each time, [`WINDOW_MOST`] at
/// most, never past the buffer) into
/// the list's scratch buffer in one pass, and the draws that follow read
/// their record there with no pass of ours and no barrier (the scratch
/// buffer stays readable as arguments until the next clamp), until one of
/// these: a compute
/// dispatch, a direct draw, an indirect call with a count buffer or more
/// than one record, a draw whose shaders can store to buffers, a record
/// outside the window, another host list.
///
/// The step is the one the title is seen to take, not the stride its
/// command signature names: it draws one record a call, for which the
/// stride means nothing, and the title names 12 bytes (the three
/// words of a mesh dispatch) for records it keeps 32 bytes apart (2,173 of
/// a frame's 3,349 mesh records in run 87's listed frame; 283 are 16
/// apart, which ends a window). Walked by the named stride the window
/// never opened: run 87, with the switch, still clamped 5,068 records a
/// frame one at a time.
///
/// What it costs the guard against garbage records: nothing against a
/// hang (every record is bounded as before and charged to the list's
/// budget as before), but the budget is charged when a window is clamped,
/// so also for records of the window's tail that are never drawn. Those
/// hold garbage in this title (slots of all ones: run 93 spent lists'
/// budgets on them and emptied the draws after), so in a window a record
/// that asks for more than can run is left empty and charges nothing
/// (`crate::indirect::bound_ahead`); a tail record that looks real is
/// charged what it asks, a few thousand of 2^27. And arguments the title's CPU side changes are seen as
/// before, at the next submission.
fn windows() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_INDIRECT_WINDOW").is_some_and(|v| v == "1"))
}

/// Whether indirect executions of one record are clamped in batches
/// (`crate::indirect::batch`; `DARNER_INDIRECT_BATCH=0`: each on its own,
/// or in windows ([`windows`])).
///
/// A frame of gameplay has 4,809 indirect executions (a capture: 3,523 mesh
/// draws, 948 dispatches, 338 draws), and with the windows still 2,355
/// clamps: each a dispatch between two full waits, with the scratch buffer
/// moved twice. The replayed frame's 84.6 ms are 75.3 ms with the clamps in
/// 133 passes, and 77.7 ms in the 980 of this.
///
/// A batch is opened by the first execution after a point where arguments
/// may have changed, and all executions up to the next such point read
/// theirs from it, each exactly the record it asks for (windows guess which
/// are next, and clamp what they do not know). Arguments in buffers change
/// by dispatches and by draws whose shaders store to buffers; those end the
/// batch, so the record an execution reads is clamped after all that was
/// recorded before it, and the pass waits for all of it, exactly as the
/// clamp of its own did. Between two executions of a batch is no wait of
/// ours: there is nothing between them to wait for but draws that store to
/// no buffer.
///
/// `DARNER_INDIRECT_BATCH=2`: a dispatch does not end the batch before the
/// title waits for it (a barrier, or a pipeline sync) or draws: what a
/// dispatch writes is not there for a later command without a wait, and
/// dispatches the title runs side by side (its tile classes, up to 92 at a
/// time) are not held up by waits of ours. Off: whether the title has ways
/// to wait that do not pass through its lists' methods is not known. An
/// execution whose record lies in a range shaders were declared to write
/// since the pass ([`HostList::batch_written`]) opens a new batch here too.
///
/// `DARNER_INDIRECT_BATCH=3`: as 2, but neither the title's waits nor its
/// draws end the batch: an execution whose record lies in a range shaders
/// were declared to write since the pass ([`HostList::batch_written`])
/// opens a new one. After a shader that stores by address (it may write
/// anywhere) the batch ends as with 2.
///
/// With `DARNER_AB` (`DARNER_INDIRECT_BATCH=2|3`): a batch opened in one
/// phase may go on in the next, each step deciding by the value then; the
/// log of what shaders wrote ([`HostList::batch_written`]) is begun with 2
/// and 3 alike, answers "written" where none was begun in the list, and one
/// begun at an earlier batch holds every write since, so no way leaves a
/// record clamped before a write it reads.
pub(crate) fn batches() -> u8 {
    crate::valued!("DARNER_INDIRECT_BATCH", u8, |v| match v {
        Some("0") => 0,
        Some("2") => 2,
        Some("3") => 3,
        _ => 1,
    })
}

/// Whether a full wait (a title barrier on buffers, a pipeline sync or
/// barrier group, the wait before a clamp or a batch of clamps) is left out
/// when nothing that writes was recorded in the list since the last one
/// (`DARNER_QUIET_WAITS=1`; off by default).
///
/// Every barrier group and clamp pass is a wait for every earlier shader
/// write, where the card drains its work. The title waits after each of its compute
/// passes, often two or three times in a row with nothing between, and a
/// batch opened after a title wait waits again. What writes: dispatches,
/// draws whose shaders store to buffers or textures, copies, clears and
/// resolves. Draws that only write render targets and depth are not
/// waited for by these (their textures move state at use). The clamps
/// write only their scratch buffers, which move state before the draws
/// read them, and the budget, by atomics; the ambient light brings its own
/// waits. The first wait in each host list is always kept.
pub(crate) fn quiet_waits() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_QUIET_WAITS").is_some_and(|v| v == "1"))
}

/// The records clamped by the pass opened last ([`batches`]).
struct Batch {
    table: crate::indirect::batch::Table,
    scratch: ID3D12Resource,
    /// Dispatches since, which may have written arguments
    /// (`DARNER_INDIRECT_BATCH=2`).
    wrote: bool,
    /// A shader since that stores by address (`DARNER_INDIRECT_BATCH=3`).
    anywhere: bool,
}

/// The host copies arguments were read from last: what a batch opens with,
/// as the executions after the first may read theirs from another one.
static ARGUMENT_COPIES: std::sync::Mutex<Vec<std::sync::Weak<crate::shadow::Shadow>>> = std::sync::Mutex::new(Vec::new());

/// [`ARGUMENT_COPIES`] that live, and `first` put in front of them.
fn argument_copies(first: &std::sync::Arc<crate::shadow::Shadow>) -> Vec<(u64, ID3D12Resource)> {
    let mut copies = ARGUMENT_COPIES.lock().unwrap_or_else(|e| e.into_inner());
    let live: Vec<_> = copies.iter().filter_map(std::sync::Weak::upgrade).filter(|s| s.id() != first.id()).collect();
    *copies = std::iter::once(first)
        .chain(&live)
        .take(crate::indirect::batch::SOURCES)
        .map(std::sync::Arc::downgrade)
        .collect();
    live.iter().map(|s| (s.id(), s.buffer.clone())).collect()
}

/// What one title list has set, and what its host list was last given.
#[derive(Default)]
pub(crate) struct State {
    pipeline: usize,
    /// `OMSetSampleMaskX`'s mask when it leaves samples out (`None`: all).
    sample_mask: Option<u64>,
    /// From the port source: the HUD layout's radar group (`crate::hud_layout`): 1 while
    /// the radar's stencil quad group is drawn, 2 after the radar texture
    /// (its clock and glyph follow), 0 otherwise ([`State::hud_viewport`]).
    hud_radar_group: u8,
    /// View heap, sampler heap.
    heaps: [usize; 2],
    graphics: Vec<Root>,
    compute: Vec<Root>,
    vertex: [VertexView; 32],
    index: IndexView,
    /// Bound render target and depth resources, for their host states.
    targets: Vec<usize>,
    depth: usize,
    /// The host state the bound depth view needs ([`depth_state`]).
    depth_state: u32,
    /// Whether `targets` have already been transitioned to `RENDER_TARGET`
    /// since the last `set_targets`, `synced`, or `reset`.
    targets_synced: bool,
    /// Last host state transitioned for `depth` (0 when invalidated).
    last_depth_state: u32,
    /// The title's primitive topology (the host's may differ).
    topology: u32,
    /// Whether the title has supplied a topology to restore after internal work.
    topology_set: bool,
    /// Host primitive topology currently bound on `host_list`, if known.
    host_topology: Option<u32>,
    host_targets: Option<BoundTargets>,
    /// Smallest effective `(width, height)` across the bound render target and
    /// depth views (`None` when none is bound), for clamping host scissors.
    target_bounds: Option<(i32, i32)>,
    viewports: Vec<D3D12_VIEWPORT>,
    host_viewports_set: bool,
    scissors: Vec<RECT>,
    /// Scissor rectangles last sent to the host list.
    host_scissors: Vec<RECT>,
    host_scissors_set: bool,
    blend: Option<[f32; 4]>,
    host_blend_set: bool,
    stencil: Option<u32>,
    host_stencil_set: bool,
    depth_bounds: Option<[f32; 2]>,
    host_depth_bounds_set: bool,
    /// The indirect records clamped last, if later draws may still read
    /// them ([`windows`]).
    window: Option<Window>,
    /// The records clamped in a batch, if later executions may still read
    /// them ([`batches`]).
    batch: Option<Batch>,
    /// Nothing that writes through shaders, copies or clears was recorded
    /// in this host list since its last full wait ([`quiet_waits`]).
    quiet: bool,
    /// The user data bound last, of the last stage that has some (for the
    /// report of a removed device, `crate::host::indirects`).
    #[cfg(feature = "diagnostics")]
    user: Vec<u32>,
    /// The tables the last bind made afresh for a program the stand-in for
    /// the indirect light follows (`crate::ambient`): root parameter, bytes
    /// into the view heap.
    ambient_tables: Vec<(u8, u32)>,
    /// What the host list has: pipeline, root signature, heaps.
    host_pipeline: usize,
    /// Graphics, compute.
    host_roots: [usize; 2],
    host_heaps: [usize; 2],
    host_heaps_set: bool,
    /// [`heap_memo`]: what [`State::heap_buffers`] and [`State::heap_strides`] last
    /// answered, with the host list's [`HostList::recording`] and the heaps they answered
    /// for (0: nothing).
    heap_memo: [(u64, [usize; 2], u64); 2],
    /// The host list (its address) and its epoch the tracking above is valid
    /// for. Another list, or the same list once its `HostList::reset` gave it
    /// a new epoch, has none of what the tracking says bound: a change here
    /// clears it, so a pipeline whose root signature a previous recording
    /// bound does not skip `Set*RootSignature` on a list without one (#2237).
    host_list: (usize, u64),
    /// The host list's [`HostList::rests`] when this state last bound: a
    /// rest pipeline since replaced the pipeline and graphics root
    /// signature it bound (`crate::mesh_rest`).
    host_rests: u64,
    /// Tables made afresh in this list: (table, slot count, contents) → first
    /// dynamic slot.
    fresh_tables: std::collections::HashMap<(u64, u32, u64), FreshTable, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    /// `DARNER_REF_STATS`: the tables bound in this list → their group's
    /// constant records' hash, other records' hash and fill version at the
    /// last bind ([`records_between`]).
    table_records: std::collections::HashMap<u64, (u64, u64, u64), std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    /// `DARNER_TABLE_BUFFERS=shader`: the title index the last bind passed per
    /// (compute, root parameter), with the table it is of
    /// ([`State::table_binds`]); [`State::host_word`] gives it while that
    /// table is bound there, else `u32::MAX`.
    table_index: Vec<(bool, u8, u64, u32)>,
    /// The dynamic slots the list holds: title heap, host heap id, first,
    /// count; given back when the list has run, is reset or released.
    dynamic: Vec<(usize, u64, u32, u32)>,
    /// Active per-list 32-slot dynamic descriptor slab:
    /// (title heap, host heap id, next slot, remaining slots).
    /// The slab's full range is already recorded in `dynamic`.
    dyn_slab: (usize, u64, u32, u32),
    /// Root SRVs bound as one-view tables in this list: (title heap, title
    /// address; 0 for none) → dynamic slot, and the host copy the slot
    /// shows: later draws of the list bring that one up to date, whatever
    /// copy the address would find by then (`shadow.rs` `tails`).
    root_srv_slots: std::collections::HashMap<
        (usize, u64),
        RootSlot,
        std::hash::BuildHasherDefault<crate::host::AddressHash>,
    >,
    /// Root UAVs bound as one-view tables in this list, likewise.
    root_uav_slots: std::collections::HashMap<
        (usize, u64),
        RootSlot,
        std::hash::BuildHasherDefault<crate::host::AddressHash>,
    >,
    /// Tables another list made this frame that this one uses as they are
    /// ([`SharedTables`]): title heap, host heap id, first dynamic slot; let
    /// go when the dynamic slots are given back.
    shared: Vec<(usize, u64, u32)>,
    /// Root views the list bound at a 256-aligned address (root SRVs, CBVs
    /// not copied to scratch): (address, SRV) → list epoch, count of buffer
    /// changes, GPU address, bytes. The same view again before either
    /// moves finds the same copy and asks the refresh the list already
    /// holds, so it is bound without looking (`DARNER_ROOT_SAME`).
    root_views: std::collections::HashMap<(u64, u64), (u64, u64, u64, u64), std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    /// The tails of host copies the list's root SRV tables asked to be
    /// brought up to date: host copy → list epoch, lowest address asked.
    /// A tail runs to the copy's end, so a later ask from at or above that
    /// address is already covered and one below it needs only the bytes up
    /// to it. Forgotten when the epoch moves (it moves at every title
    /// write the list records, and at more). The copies are held by
    /// `root_srv_slots`, so a key is not another copy's.
    root_tails: darner_core::FastHashMap<usize, (u64, u64)>,
    /// The versions of the tables the title filled (`DARNER_TABLEFILL`).
    tablefill: crate::tablefill::ListTables,
    /// The list ran and its dynamic slots were given back.
    tables_gone: bool,
    /// This recording, for [`crate::descriptor::host::HostHeap::make_listed`]
    /// (0: it has none yet).
    recording: u64,
    /// See [`State::rebinds`].
    rebinds: [u64; 2],
    /// `DARNER_ROOT_ARG_SKIP`, `DARNER_ROOT_ARG_RANGE`: the root arguments
    /// the host list holds since its root signature was last set
    /// ([`crate::root_args`]).
    root_args: crate::root_args::RootArgs,
    /// Calls to `SetGraphicsRootSignature` / `SetComputeRootSignature` on the host list (tests).
    #[cfg(test)]
    pub(crate) root_binds: [u64; 2],
    /// `DARNER_BARRIER_STATS`: the title's waits and dispatches in this list.
    pub(crate) bar: crate::barstat::Track,
    /// `DARNER_PORTED_CORE_RECORD`: what the host list's input buffers and
    /// the note of its depth target were recorded from
    /// ([`crate::ported_core_record::Recorded`]).
    recorded: crate::ported_core_record::Recorded,
    /// Persistent per-state scratch buffers reused by `memory_ready` across binds.
    scratch_addresses: Vec<u64>,
    scratch_written: Vec<u64>,
    scratch_constants: Vec<u32>,
}

impl Drop for State {
    fn drop(&mut self) {
        crate::descriptor::release_dynamic_batch(&self.dynamic, true);
        for &(heap, id, first) in &self.shared {
            SharedTables::let_go(heap, id, first, true);
        }
    }
}

impl State {
    /// Gives back only dynamic slots once this detached list's host fence
    /// has completed. Leave backing state to the original cleanup point.
    pub(crate) fn release_landed_slots(&mut self) {
        if !self.tables_gone {
            self.release_dynamic_slots();
        }
    }

    fn release_dynamic_slots(&mut self) {
        // On the relay, a landed flight's: with `DARNER_RELEASE_ASIDE`, given back by a thread
        // of their own (`crate::descriptor::release_aside`).
        if crate::descriptor::release_aside() {
            crate::descriptor::release_dynamic_aside(std::mem::take(&mut self.dynamic));
            self.dyn_slab = (0, 0, 0, 0);
            return;
        }
        // One `SHADER_HEAPS` read and one heap lock per (heap, id), not per range: most
        // ranges are one slot, and the per-range locks cost several ms a frame (issue 4591).
        crate::descriptor::release_dynamic_batch(&self.dynamic, true);
        self.dynamic.clear();
        self.dyn_slab = (0, 0, 0, 0);
    }

    /// The list's submission has run (submissions are waited for): the
    /// dynamic slots its tables were made in are given back, not kept
    /// until the title resets the list. A frame of the opening cutscene
    /// asks for 12,500 tables; held until the resets they ran the 131,072
    /// slots out, and up to 4,900 draws a frame went without their tables.
    /// shortcut: a list the title runs a second time without a reset then
    /// reads slots others may have taken (logged once).
    pub(crate) fn tables_done(&mut self, retire_resources: bool) {
        self.recorded.forget();
        if self.tables_gone && self.dynamic.is_empty() && self.shared.is_empty() {
            return;
        }
        if self.tables_gone {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!("a list ran again after its descriptor tables were given back"));
        }
        crate::descriptor::release_dynamic_batch(&self.dynamic, retire_resources);
        self.dynamic.trim();
        self.dyn_slab = (0, 0, 0, 0);
        for (heap, id, first) in self.shared.drain(..) {
            SharedTables::let_go(heap, id, first, retire_resources);
        }
        self.fresh_tables.trim();
        self.table_records.trim();
        self.recording = 0;
        self.root_srv_slots.trim();
        self.root_uav_slots.trim();
        self.root_views.trim();
        self.root_tails.trim();
        self.tables_gone = true;
    }
}

/// An experiment on the title's scissor rectangles (`DARNER_SCISSOR_TEST=full`):
/// they are all widened to the whole target. The title's room at
/// the start of the prologue lost its walls in five runs of seven, and in
/// those runs the player's body and the world outside were cut by one
/// rectangle around the window (run 85, frame 2046): one run with this on
/// says whether the walls are drawn and cut away by such a rectangle, or
/// not drawn at all. Off by default: a rectangle the title sets is part of
/// its picture.
fn scissor_test() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("DARNER_SCISSOR_TEST").as_deref() == Ok("full"))
}

/// An experiment on mesh draws (`DARNER_MESH_TEST`): 1 for `skip` (none
/// is issued), 2 for `scissor` (each runs its shaders but rasterises one
/// pixel), 0 otherwise. It tells a card hung by a mesh shader from one hung
/// by what the shader's triangles cover.
fn mesh_test() -> u8 {
    static ON: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("DARNER_MESH_TEST").as_deref() {
        Ok("skip") => 1,
        Ok("scissor") => 2,
        _ => 0,
    })
}

/// `DARNER_MESH_TEST=keep:<hex digits>[:<hex digits>]`: only the mesh
/// draws whose mesh shader's hash ends in one of the first digits (and
/// whose digit before it is one of the second, if given) are issued: a
/// search for the shaders that stop the card.
fn mesh_kept(pipeline: usize) -> bool {
    static KEEP: std::sync::OnceLock<Option<(String, String)>> = std::sync::OnceLock::new();
    let Some((last, before)) = KEEP.get_or_init(|| {
        let value = std::env::var("DARNER_MESH_TEST").ok()?;
        let mut parts = value.strip_prefix("keep:")?.split(':');
        Some((parts.next()?.to_owned(), parts.next().unwrap_or("").to_owned()))
    }) else {
        return true;
    };
    let Some(p) = crate::pipeline::host_pipeline(pipeline as This) else {
        return true;
    };
    let Some(at) = p.name.find("mesh ") else {
        return true;
    };
    let hash = p.name[at + 5..].as_bytes();
    if hash.len() < 16 {
        return true;
    }
    last.as_bytes().contains(&hash[15]) && (before.is_empty() || before.as_bytes().contains(&hash[14]))
}

/// Draws recorded on the host GPU since the last frame line.
static DRAWN: AtomicU64 = AtomicU64::new(0);

/// Draws run on the host so far.
pub(crate) fn drawn() -> u64 {
    DRAWN.load(Ordering::Relaxed)
}

/// The draws traced since the last present (diagnostics builds, with
/// debug logging for this module): logged when the frame comes out black.
#[cfg(feature = "diagnostics")]
static FRAME: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The draws traced since the last call.
#[cfg(feature = "diagnostics")]
pub(crate) fn take_frame() -> Vec<String> {
    std::mem::take(&mut *FRAME.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Whether draws under the console's sample mask use the pixel shader that discards the
/// pixels it leaves out (#1407; `DARNER_SAMPLE_MASK=0`: not).
fn sample_mask_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_SAMPLE_MASK").is_none_or(|v| v != "0"))
}

/// The draws dropped since [`take_dropped`].
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn dropped_now() -> u64 {
    DROPPED.load(Ordering::Relaxed).saturating_sub(DROPPED_TAKEN.load(Ordering::Relaxed))
}

/// Draws, mesh dispatches and dispatches recorded but not run on the host
/// (no host pipeline) since the last call.
pub(crate) fn take_dropped() -> u64 {
    let all = DROPPED.load(Ordering::Relaxed);
    all.saturating_sub(DROPPED_TAKEN.swap(all, Ordering::Relaxed))
}

/// Draws, mesh dispatches and dispatches dropped since the start.
pub(crate) fn dropped_all() -> u64 {
    DROPPED.load(Ordering::Relaxed)
}

/// Draws and dispatches not run on purpose since the start: of a pipeline left out by design
/// (`pipeline::is_left_out`, also in the frame line's left-out count) or a stage of the
/// ray-tracing structure builder while it is off. Kept out of [`DROPPED`], which the F2 advisor
/// reads as shaders that cannot be converted yet (old tracker #250: 3,124 shown with RT off and no
/// shader failing).
static SKIPPED: AtomicU64 = AtomicU64::new(0);

/// Counts a draw or dispatch of `pipeline` that did not run: [`SKIPPED`] when that was on
/// purpose, else [`DROPPED`].
fn not_run(pipeline: This) {
    let on_purpose = crate::pipeline::is_left_out(pipeline)
        || (crate::pipeline::is_builder(pipeline) && !crate::pipeline::builder_runs());
    if on_purpose { &SKIPPED } else { &DROPPED }.fetch_add(1, Ordering::Relaxed);
}
/// A root SRV's dynamic slot in a list, and the host copy it shows.
type RootSlot = (u32, Option<std::sync::Arc<crate::shadow::Shadow>>);

/// Buffer views of the heap whose slot showed another host buffer than
/// the copy the pass brought up to date for them, since the start
/// (diagnostics; for the memory line). It stays 0 while the pass and the
/// slots agree; with `DARNER_VIEW_EXTENT=0` it counts the views that were
/// read stale. With growing windows (`crate::shadow::grow`) the pass then
/// makes the slot again; what is counted is what it found before that.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_VIEWS_ELSEWHERE: AtomicU64 = AtomicU64::new(0);
// The counters below are kept with growing windows only (diagnostics, for
// the memory line "heap slots elsewhere").
/// Of [`HEAP_VIEWS_ELSEWHERE`], the ones whose slot made again still showed
/// another copy: `make` and `buffer_copy` look the copy up differently.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_VIEWS_STILL_ELSEWHERE: AtomicU64 = AtomicU64::new(0);
/// The heap pass's slots that showed another copy, by (kind of the copy
/// shown) * 5 + (kind of the copy found), `crate::shadow::copy_kind`.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_ELSEWHERE_WHY: [AtomicU64; 25] = [const { AtomicU64::new(0) }; 25];
/// Of them, the views that begin outside their buffer.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_ELSEWHERE_OUTSIDE: AtomicU64 = AtomicU64::new(0);
/// Slots made again on the longer window that show nothing since.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_MADE_AGAIN_NULL: AtomicU64 = AtomicU64::new(0);
/// The distinct slots that showed another copy.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_ELSEWHERE_SLOTS: std::sync::Mutex<std::collections::BTreeSet<u32>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());
/// Slots looked at, and passes, since the start.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_LOOKS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Passes over the view heap's buffer views for shaders that pick them by
/// index ([`State::heap_buffers`]), and the microseconds they took.
pub(crate) static HEAP_BUFFER_PASSES: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_BUFFER_MICROS: AtomicU64 = AtomicU64::new(0);
/// From the port source (for its memory line, `crate::host`): buffer views the pass
/// looked at, and the host copies it refreshed ([`heap_buffer_pass`]).
pub(crate) static HEAP_PASS_VIEWS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// From the port source: of the views looked at, by what named them: the slot was
/// written; a release ended its view; the host copies of its memory changed;
/// a pass over every slot; the sweep's share. Darner's pass
/// ([`heap_buffer_pass`]) counts only "written" (0) and "every slot" (3).
pub(crate) static HEAP_PASS_WHY: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// From the port source: what its event-driven pass's sweep found that no event had
/// named. Darner's pass has no such sweep: these stay 0 (kept for the
/// report that reads them).
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_SWEEP_FOUND: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// From the port source: draws that recorded their vertex buffers or index buffer on
/// the host list, and draws that found both as recorded. Darner sets them
/// on every draw: nothing counts here yet.
#[cfg(feature = "diagnostics")]
static INPUT_SETS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// The diagnostics report's line of [`INPUT_SETS`] (from the port source).
#[cfg(feature = "diagnostics")]
pub(crate) fn input_report(frames: f64) {
    let n = |k: usize| INPUT_SETS[k].swap(0, Ordering::Relaxed) as f64 / frames;
    tracing::debug!(
        "vertex and index buffers per frame: draws that recorded them on their host list {:.0}, draws that found them as \
         recorded {:.0}",
        n(0),
        n(1)
    );
}

/// Diagnostics (from the port source): the quad sample mask's counts ([`quad_report`]).
/// Darner draws a quad mask with `USER_PIXEL_MASK` in the masked pixel
/// shaders ([`State::set_sample_mask`]); the set counts and the port source's variant
/// counts (from `crate::pipeline`) are kept here.
#[cfg(feature = "diagnostics")]
#[derive(Clone, Copy)]
enum QuadN {
    /// Per frame: masks set, of them not all enabled.
    Set,
    SetOther,
    /// Since the start: pixel programs' variants translated, of programs the
    /// console depth-tests before they run, of those storing through views;
    /// variant pipelines made, of them given a pixel stage.
    Translated,
    TranslatedFirst,
    TranslatedFirstStores,
    Made,
    MadeStage,
}

#[cfg(feature = "diagnostics")]
static QUAD: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

#[cfg(feature = "diagnostics")]
fn quad_count(n: QuadN, by: u64) {
    QUAD[n as usize].fetch_add(by, Ordering::Relaxed);
}

/// Diagnostics: a pixel program's quad mask variant was translated; whether the
/// console depth-tests the program before it runs, and whether it stores.
#[cfg(feature = "diagnostics")]
pub(crate) fn quad_variant_translated(first: bool, stores: bool) {
    quad_count(QuadN::Translated, 1);
    if first {
        quad_count(QuadN::TranslatedFirst, 1);
        if stores {
            quad_count(QuadN::TranslatedFirstStores, 1);
        }
    }
}

/// Diagnostics: a quad mask variant pipeline was made; whether it was given a
/// pixel stage.
#[cfg(feature = "diagnostics")]
pub(crate) fn quad_variant_made(stage: bool) {
    quad_count(QuadN::Made, 1);
    if stage {
        quad_count(QuadN::MadeStage, 1);
    }
}

/// Diagnostics: each distinct quad sample mask value, the first time it is set
/// (at most 1,024 of them).
#[cfg(feature = "diagnostics")]
fn quad_value_seen(mask: u64) {
    static SEEN: std::sync::Mutex<Option<std::collections::HashSet<u64>>> = std::sync::Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let seen = seen.get_or_insert_with(Default::default);
    if seen.len() < 1024 && seen.insert(mask) {
        let fields = [0, 1, 2, 3].map(|i| format!("{:#06x}", (mask >> (16 * i)) & 0xffff));
        tracing::debug!(
            frame = crate::frame::current(),
            "quad sample mask: first set: {mask:#018x} (by pixel of the quad, x even y even, x odd y even, x even y \
             odd, x odd y odd: {})",
            fields.join(" ")
        );
    }
}

/// The quad sample mask line (diagnostics), per frame and since the start.
#[cfg(feature = "diagnostics")]
fn quad_report(frames: f64) {
    use QuadN::*;
    let take = |n: QuadN| QUAD[n as usize].swap(0, Ordering::Relaxed) as f64 / frames;
    let [set, other] = [Set, SetOther].map(take);
    let total = |n: QuadN| QUAD[n as usize].load(Ordering::Relaxed);
    tracing::debug!(
        "  quad sample mask, per frame: {set:.1} set ({other:.1} not all enabled); since the start: {} pixel \
         programs' variants translated ({} of programs the console depth-tests before they run, {} of those storing \
         through views), {} variant pipelines made ({} given a pixel stage)",
        total(Translated),
        total(TranslatedFirst),
        total(TranslatedFirstStores),
        total(Made),
        total(MadeStage),
    );
}

/// The indirect lines (diagnostics, from the port source): the quad sample mask's.
/// (the port source's split-dispatch and list-block root view lines have no Darner
/// counterpart.)
#[cfg(feature = "diagnostics")]
pub(crate) fn window_report(frames: f64) {
    quad_report(frames);
}
/// Of the passes, nanoseconds since the last frame line: looking at slots,
/// the spans and refreshes of their copies, the texture side.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_SPLIT: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Passes after which every buffer slot of the heap was looked at again.
const HEAP_ROUND: u64 = 16;

/// Whether the slots looked at again for no write are a part of them at
/// every pass, each slot at every sixteenth (`DARNER_HEAP_SPREAD=0`: all of
/// them at every sixteenth pass, as before).
///
/// All at once was some 115 ms on a thread that records the frame, every
/// sixteenth frame (72,000 slots; run record-1: 11 ms a pass in the lines
/// without such a pass, 22 in those of ten frames with one). A slot is
/// looked at as often as before.
fn heap_spread() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_HEAP_SPREAD").is_none_or(|v| v != "0"))
}

/// Whether the spans of the pass's copies are made from an id each copy keeps
/// in [`HeapRanges`], not from a table of all the views
/// (`DARNER_HEAP_COPY_IDS=1`; off by default).
fn heap_copy_ids() -> bool {
    crate::asked_for!("DARNER_HEAP_COPY_IDS")
}

/// Whether the part of the others a pass looks at again is found by the
/// list of its slots, not forgotten and made again (`DARNER_HEAP_GATHER_QUICK=1`;
/// off by default).
fn heap_gather_quick() -> bool {
    crate::asked_for!("DARNER_HEAP_GATHER_QUICK")
}

/// What tells host copies apart in [`HeapRanges`].
trait CopyKey {
    fn copy_key(&self) -> usize;
}

impl<S> CopyKey for std::sync::Arc<S> {
    fn copy_key(&self) -> usize {
        std::sync::Arc::as_ptr(self) as usize
    }
}

#[cfg(test)]
impl CopyKey for () {
    fn copy_key(&self) -> usize {
        0
    }
}

#[cfg(test)]
impl CopyKey for u8 {
    fn copy_key(&self) -> usize {
        usize::from(*self)
    }
}

#[cfg(test)]
impl CopyKey for bool {
    fn copy_key(&self) -> usize {
        usize::from(*self)
    }
}

/// The span of one copy in a pass, by id.
#[derive(Clone, Copy, Default)]
struct IdSpan {
    /// The call of `spans` that made it.
    stamp: u64,
    from: u64,
    to: u64,
    /// Index into `dense` of the first entry found with the copy.
    first: u32,
}

/// A small number per host copy that some slot holds (`DARNER_HEAP_COPY_IDS`).
/// The copy's entries hold it (an `Arc`), so its address, the key, is not
/// another copy's while its id is in use.
#[derive(Default)]
struct CopyIds {
    on: bool,
    /// The id of each entry of `dense`, parallel to it.
    of: Vec<u32>,
    /// By id: the key, and the number of entries that have it.
    table: Vec<(usize, u32)>,
    by_key: crate::host::ByCopy<u32>,
    free: Vec<u32>,
    /// By id, for `spans`.
    spans: Vec<IdSpan>,
    stamp: u64,
}

impl CopyIds {
    /// One more entry has `key`.
    fn take(&mut self, key: usize) -> u32 {
        if let Some(&id) = self.by_key.get(&key) {
            self.table[id as usize].1 += 1;
            return id;
        }
        let id = match self.free.pop() {
            Some(id) => {
                self.table[id as usize] = (key, 1);
                id
            }
            None => {
                self.table.push((key, 1));
                (self.table.len() - 1) as u32
            }
        };
        self.by_key.insert(key, id);
        id
    }

    /// One entry less has `id`; call it while that entry is still held.
    fn release(&mut self, id: u32) {
        let entry = &mut self.table[id as usize];
        entry.1 -= 1;
        if entry.1 == 0 {
            self.by_key.remove(&entry.0);
            self.free.push(id);
        }
    }

    fn clear(&mut self) {
        self.of.clear();
        self.table.clear();
        self.by_key.clear();
        self.free.clear();
    }
}

/// The host copy and range the buffer view of each of a heap's slots reads
/// ([`State::heap_buffers`]), by slot.
struct HeapRanges<T> {
    /// Index into `dense` per slot (`u32::MAX` = empty).
    index: Vec<u32>,
    /// Tightly packed `(slot, (T, from, to))` for active slots only.
    dense: Vec<(u32, (T, u64, u64))>,
    ids: CopyIds,
}

impl<T> Default for HeapRanges<T> {
    fn default() -> Self {
        Self { index: Vec::new(), dense: Vec::new(), ids: CopyIds::default() }
    }
}

/// Descriptor-derived references belong to the heap that produced them.
#[derive(Default)]
pub(crate) struct BufferSweep {
    passes: u64,
    ranges: HeapRanges<std::sync::Arc<crate::shadow::Shadow>>,
    // Last refresh frame and covered interval for throttled, unwatched copies.
    unwatched: darner_core::FastHashMap<u64, (u64, u64, u64)>,
    last_spans: usize,
    /// With `DARNER_PORTED_CORE_DESC=1`: the slots by what names them, and
    /// their copies' spans (`crate::ported_core_desc`).
    picks: crate::ported_core_desc::Picks<std::sync::Arc<crate::shadow::Shadow>>,
}

impl<T: CopyKey> HeapRanges<T> {
    /// Keeps an id for each copy from now on (`DARNER_HEAP_COPY_IDS`): only
    /// while nothing is held, and for good.
    fn enable_ids(&mut self) {
        if !self.ids.on && self.dense.is_empty() {
            self.ids.on = true;
        }
    }

    fn ids_on(&self) -> bool {
        self.ids.on
    }

    fn clear(&mut self) {
        self.index.fill(u32::MAX);
        self.dense.clear();
        self.ids.clear();
    }

    fn remove(&mut self, slot: usize) {
        if slot >= self.index.len() {
            return;
        }
        let idx = self.index[slot];
        if idx == u32::MAX {
            return;
        }
        self.index[slot] = u32::MAX;
        let idx = idx as usize;
        if self.ids.on {
            // (The entry is still held.)
            let id = self.ids.of[idx];
            self.ids.release(id);
            self.ids.of.swap_remove(idx);
        }
        self.dense.swap_remove(idx);
        if let Some((moved_slot, _)) = self.dense.get(idx) {
            self.index[*moved_slot as usize] = idx as u32;
        }
    }

    fn set(&mut self, slot: u32, range: Option<(T, u64, u64)>) {
        let slot_idx = slot as usize;
        let Some(range) = range else {
            self.remove(slot_idx);
            return;
        };
        if slot_idx >= self.index.len() {
            self.index.resize(slot_idx + 1, u32::MAX);
        }
        let idx = self.index[slot_idx];
        if idx == u32::MAX {
            self.index[slot_idx] = self.dense.len() as u32;
            if self.ids.on {
                let id = self.ids.take(range.0.copy_key());
                self.ids.of.push(id);
            }
            self.dense.push((slot, range));
        } else {
            let idx = idx as usize;
            if self.ids.on {
                let key = range.0.copy_key();
                // The same copy keeps its id; another takes the new one first.
                if self.dense[idx].1.0.copy_key() != key {
                    let id = self.ids.take(key);
                    self.ids.release(self.ids.of[idx]);
                    self.ids.of[idx] = id;
                }
            }
            self.dense[idx].1 = range;
        }
    }

    /// Forgets the slots of one of `parts` parts
    /// (`HostHeap::buffer_slots_of`).
    fn forget_part(&mut self, part: u32, parts: u32) {
        let mut slot = part as usize;
        let step = parts as usize;
        while slot < self.index.len() {
            self.remove(slot);
            slot += step;
        }
    }

    /// Forgets the slots of one of `parts` parts that `listed` (ascending)
    /// does not name; the others keep what they hold until they are set.
    fn keep_part(&mut self, part: u32, parts: u32, listed: &[u32]) {
        let mut slot = part as usize;
        let step = parts as usize;
        let mut next = 0;
        while slot < self.index.len() {
            if self.index[slot] != u32::MAX {
                while next < listed.len() && (listed[next] as usize) < slot {
                    next += 1;
                }
                if listed.get(next).is_none_or(|&s| s as usize != slot) {
                    self.remove(slot);
                }
            }
            slot += step;
        }
    }

    /// What slot `slot` holds now.
    fn get(&self, slot: u32) -> Option<&(T, u64, u64)> {
        let idx = *self.index.get(slot as usize)?;
        if idx == u32::MAX { None } else { self.dense.get(idx as usize).map(|(_, r)| r) }
    }

    fn ranges(&self) -> impl Iterator<Item = &(T, u64, u64)> {
        self.dense.iter().map(|(_, r)| r)
    }

    /// The kept ranges with their slots, packed, in no order.
    fn packed(&self) -> &[(u32, (T, u64, u64))] {
        &self.dense
    }

    #[cfg(test)]
    fn is_none(&self, slot: u32) -> bool {
        self.index.get(slot as usize).is_none_or(|&idx| idx == u32::MAX)
    }

    /// The slots whose kept copy `f` picks.
    fn slots_where(&self, f: impl Fn(&T) -> bool) -> Vec<u32> {
        let mut slots: Vec<u32> = self.dense.iter().filter(|(_, (copy, ..))| f(copy)).map(|&(slot, _)| slot).collect();
        // (`dense` is in no order once a slot was removed.)
        slots.sort_unstable();
        slots
    }
}

impl<S> HeapRanges<std::sync::Arc<S>> {
    /// Per host copy, the span its views cover, from the ids (only with
    /// them on).
    fn spans(&mut self) -> Vec<(std::sync::Arc<S>, u64, u64)> {
        let HeapRanges { dense, ids, .. } = self;
        ids.stamp += 1;
        let stamp = ids.stamp;
        if ids.spans.len() < ids.table.len() {
            ids.spans.resize(ids.table.len(), IdSpan::default());
        }
        let mut order = Vec::with_capacity(ids.by_key.len());
        for (i, ((_, (_, from, to)), &id)) in dense.iter().zip(&ids.of).enumerate() {
            let span = &mut ids.spans[id as usize];
            if span.stamp == stamp {
                span.from = span.from.min(*from);
                span.to = span.to.max(*to);
            } else {
                *span = IdSpan { stamp, from: *from, to: *to, first: i as u32 };
                order.push(id);
            }
        }
        order
            .into_iter()
            .map(|id| {
                let span = &ids.spans[id as usize];
                (dense[span.first as usize].1.0.clone(), span.from, span.to)
            })
            .collect()
    }
}

#[cfg(test)]
mod heap_range_tests {
    use super::{HEAP_ROUND, HeapRanges};

    /// Round by round every slot is looked at again once, whatever was
    /// written between, and what a slot holds is what was found last.
    #[test]
    fn every_slot_is_looked_at_again_in_a_round() {
        const SLOTS: u32 = 1000;
        let mut ranges = HeapRanges::default();
        ranges.set(7, None);
        assert_eq!(ranges.ranges().count(), 0);
        for slot in (0..SLOTS).step_by(3) {
            ranges.set(slot, Some(((), 0, 1)));
        }
        let parts = HEAP_ROUND as u32;
        for pass in 1..=HEAP_ROUND {
            let part = (pass % HEAP_ROUND) as u32;
            ranges.forget_part(part, parts);
            for slot in (0..SLOTS).step_by(3).filter(|slot| slot % parts == part) {
                assert!(ranges.is_none(slot), "slot {slot} not forgotten");
                ranges.set(slot, Some(((), pass, pass)));
            }
            assert_eq!(ranges.ranges().count(), SLOTS.div_ceil(3) as usize);
        }
        assert!(ranges.ranges().all(|r| r.1 != 0), "a slot not looked at in a round");
        ranges.set(3, None);
        assert_eq!(ranges.ranges().count(), SLOTS.div_ceil(3) as usize - 1);
    }

    /// A slot's range is found by its number, and not once it is removed
    /// (or set to nothing), moved or past the end.
    #[test]
    fn a_slot_holds_what_was_set() {
        let mut ranges = HeapRanges::default();
        assert!(ranges.get(0).is_none());
        ranges.set(3, Some((1u8, 10, 20)));
        ranges.set(8, Some((2u8, 30, 40)));
        ranges.set(5, Some((3u8, 50, 60)));
        assert_eq!(ranges.get(3), Some(&(1, 10, 20)));
        assert_eq!(ranges.get(8), Some(&(2, 30, 40)));
        assert!(ranges.get(4).is_none());
        assert!(ranges.get(1000).is_none());
        ranges.set(3, Some((4u8, 11, 21)));
        assert_eq!(ranges.get(3), Some(&(4, 11, 21)));
        // The last of `dense` takes the place of a removed one.
        ranges.set(3, None);
        assert!(ranges.get(3).is_none());
        assert_eq!(ranges.get(5), Some(&(3, 50, 60)));
        assert_eq!(ranges.get(8), Some(&(2, 30, 40)));
    }

    /// The slots whose kept copy is a window taken over are found, and
    /// those forgotten for this pass's part are not.
    #[test]
    fn the_slots_on_a_window_taken_over_are_found() {
        let mut ranges = HeapRanges::default();
        ranges.set(2, Some((false, 0, 1)));
        ranges.set(5, Some((true, 0, 1)));
        ranges.set(9, Some((true, 4, 8)));
        ranges.set(12, None);
        assert_eq!(ranges.slots_where(|&taken| taken), [5, 9]);
        assert_eq!(ranges.slots_where(|&taken| !taken), [2]);
        // Part 1 of 4 is 1, 5, 9: the pass looks at those anyway.
        ranges.forget_part(1, 4);
        assert!(ranges.slots_where(|&taken| taken).is_empty());
    }

    /// A part kept by the list of its slots and then set from the looks
    /// holds what the part forgotten and set from the same looks holds.
    #[test]
    fn a_part_kept_by_its_list_is_a_part_forgotten() {
        const PARTS: u32 = 16;
        for ids in [false, true] {
            for part in [0, 3, 15] {
                let start = || {
                    let mut ranges = HeapRanges::default();
                    if ids {
                        ranges.enable_ids();
                    }
                    for slot in (0..300u32).filter(|slot| slot % 3 != 1) {
                        ranges.set(slot, Some(((slot % 5) as u8, u64::from(slot), u64::from(slot) + 10)));
                    }
                    ranges
                };
                // Listed: some held, some not held; the held odd ones are not.
                let listed: Vec<u32> = (0..320u32).filter(|slot| slot % PARTS == part && (slot % 2 == 0 || slot % 3 == 1)).collect();
                let looks = |slot: u32| match slot % 4 {
                    0 => None,
                    1 => Some(((slot % 5) as u8, u64::from(slot) + 1, u64::from(slot) + 20)),
                    2 => Some((7, u64::from(slot), u64::from(slot) + 30)),
                    _ => Some(((slot % 5) as u8, u64::from(slot), u64::from(slot) + 10)),
                };
                let (mut forgot, mut kept) = (start(), start());
                forgot.forget_part(part, PARTS);
                kept.keep_part(part, PARTS, &listed);
                for &slot in &listed {
                    forgot.set(slot, looks(slot));
                    kept.set(slot, looks(slot));
                }
                for slot in 0..330 {
                    assert_eq!(forgot.get(slot), kept.get(slot), "slot {slot}, part {part}, ids {ids}");
                }
                assert_eq!(forgot.ranges().count(), kept.ranges().count());
                if ids {
                    let counted: u32 = kept.ids.table.iter().map(|entry| entry.1).sum();
                    assert_eq!(counted as usize, kept.packed().len());
                }
            }
        }
    }

    /// The spans of 4,400 copies from the ranges of 72,000 slots, as a pass
    /// makes them, by slot and from the table they were in. Run with
    /// `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn spans_of_a_pass() {
        use std::collections::HashMap;
        use std::sync::Arc;
        let copies: Vec<Arc<u64>> = (0..4400).map(Arc::new).collect();
        let (mut table, mut slots) = (HashMap::new(), HeapRanges::default());
        for slot in 0..72_000u32 {
            let copy = &copies[slot as usize * 7919 % 4400];
            table.insert(slot, (copy.clone(), u64::from(slot), u64::from(slot) + 64));
            slots.set(slot, Some((copy.clone(), u64::from(slot), u64::from(slot) + 64)));
        }
        fn join<S: std::hash::BuildHasher + Default>(ranges: &mut dyn Iterator<Item = &(Arc<u64>, u64, u64)>) -> usize {
            let mut spans: HashMap<usize, (Arc<u64>, u64, u64), S> = HashMap::default();
            for (copy, from, to) in ranges {
                let span = spans.entry(Arc::as_ptr(copy) as usize).or_insert_with(|| (copy.clone(), *from, *to));
                span.1 = span.1.min(*from);
                span.2 = span.2.max(*to);
            }
            spans.len()
        }
        let best = |f: &mut dyn FnMut() -> usize| {
            (0..30)
                .map(|_| {
                    let t = std::time::Instant::now();
                    assert_eq!(f(), 4400);
                    t.elapsed().as_secs_f64() * 1e3
                })
                .fold(f64::MAX, f64::min)
        };
        println!(
            "{:.2} ms from the table, {:.2} ms by slot",
            best(&mut || join::<std::hash::RandomState>(&mut table.values())),
            best(&mut || join::<std::hash::BuildHasherDefault<crate::host::AddressHash>>(&mut slots.ranges())),
        );
    }
}

#[cfg(test)]
mod heap_copy_ids_tests {
    use super::HeapRanges;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    /// The spans by id are those of one look at the ranges, and the ids add up.
    fn check(ranges: &mut HeapRanges<Arc<u32>>) {
        let mut want: BTreeMap<u32, (u64, u64)> = BTreeMap::new();
        for (copy, from, to) in ranges.ranges() {
            let span = want.entry(**copy).or_insert((*from, *to));
            *span = (span.0.min(*from), span.1.max(*to));
        }
        let got: BTreeMap<u32, (u64, u64)> = ranges.spans().into_iter().map(|(copy, from, to)| (*copy, (from, to))).collect();
        assert_eq!(got, want);
        let ids = &ranges.ids;
        assert_eq!(ids.of.len(), ranges.dense.len());
        let counted: u32 = ids.table.iter().map(|entry| entry.1).sum();
        assert_eq!(counted as usize, ranges.dense.len());
        assert_eq!(ids.by_key.len(), ids.table.iter().filter(|entry| entry.1 != 0).count());
        for (&key, &id) in &ids.by_key {
            assert_eq!(ids.table[id as usize].0, key);
            assert!(ids.table[id as usize].1 > 0);
        }
        for ((_, (copy, ..)), &id) in ranges.dense.iter().zip(&ids.of) {
            assert_eq!(ids.table[id as usize].0, Arc::as_ptr(copy) as usize);
        }
        assert!(ids.free.iter().all(|&id| ids.table[id as usize].1 == 0));
    }

    #[test]
    fn heap_copy_ids_give_the_spans_of_one_look() {
        let copies: Vec<Arc<u32>> = (0..12).map(Arc::new).collect();
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut ranges: HeapRanges<Arc<u32>> = HeapRanges::default();
        ranges.enable_ids();
        assert!(ranges.ids_on());
        check(&mut ranges);
        for step in 0..4000 {
            let slot = (next() % 200) as u32;
            let from = next() % 1000;
            let range = (from, from + 1 + next() % 100);
            match next() % 20 {
                0..=7 => ranges.set(slot, Some((copies[(next() % 12) as usize].clone(), range.0, range.1))),
                8..=12 => {
                    // The copy the slot holds, if any, with another range.
                    let copy = ranges.get(slot).map_or_else(|| copies[0].clone(), |held| held.0.clone());
                    ranges.set(slot, Some((copy, range.0, range.1)));
                }
                13..=16 => ranges.set(slot, None),
                17 | 18 => ranges.forget_part((next() % 8) as u32, 8),
                _ => {
                    if next() % 4 == 0 {
                        ranges.clear();
                    }
                }
            }
            if step % 24 == 0 {
                check(&mut ranges);
            }
        }
        check(&mut ranges);
        ranges.clear();
        check(&mut ranges);
        // (No entry, no id holds a copy any more.)
        assert!(copies.iter().all(|copy| Arc::strong_count(copy) == 1));
    }
}

/// Textures brought up to date for shaders that pick them by index
/// ([`State::heap_textures`]), the bytes of their memory, and the slots
/// still waiting.
pub(crate) static HEAP_TEXTURES: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_TEXTURE_BYTES: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_TEXTURES_WAITING: AtomicU64 = AtomicU64::new(0);
/// Passes that made no texture because the card had no room
/// (`crate::resource::room`), for the memory line.
pub(crate) static HEAP_TEXTURES_FULL: AtomicU64 = AtomicU64::new(0);
/// The last time an exhausted texture queue asked for idle reclamation.
static LAST_IDLE_RECLAIM: AtomicU64 = AtomicU64::new(0);
static IDLE_RECLAIM_REQUESTED: AtomicBool = AtomicBool::new(false);

fn idle_reclaim_due(now: u64, last: u64) -> bool {
    now.saturating_sub(last) >= 250
}

pub(crate) fn request_idle_reclaim() {
    let now = crate::host::now_ms();
    let last = LAST_IDLE_RECLAIM.load(Ordering::Relaxed);
    if idle_reclaim_due(now, last)
        && LAST_IDLE_RECLAIM
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        IDLE_RECLAIM_REQUESTED.store(true, Ordering::Relaxed);
    }
}

pub(crate) fn take_idle_reclaim_request() -> bool {
    IDLE_RECLAIM_REQUESTED.swap(false, Ordering::Relaxed)
}

#[cfg(test)]
mod idle_reclaim_tests {
    use super::idle_reclaim_due;

    #[test]
    fn idle_reclaim_is_throttled_for_250_ms() {
        assert!(!idle_reclaim_due(249, 0));
        assert!(idle_reclaim_due(250, 0));
        assert!(idle_reclaim_due(500, 250));
        assert!(!idle_reclaim_due(200, 250));
    }
}

/// Textures a pass makes from their small levels for want of room at most
/// (`crate::resource::make_small`; 256 KiB each at most by default).
const SMALL_PER_PASS: u32 = 512;

/// With `DARNER_TEX_PARK=1`: bytes of whole copies a pass lets be made for
/// want of room at most (in a card hole, else parked in the PC's memory);
/// past it the slot waits for the next pass, as a slot past
/// [`SMALL_PER_PASS`] did.
const PARK_PER_PASS: u64 = 512 << 20;

/// `DARNER_TEX_PARK_CHECK=1` (off): slots made at once are looked at for a
/// copy no upload has filled yet (`crate::resource::PARK_CHECK`).
fn park_check() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("DARNER_TEX_PARK_CHECK"))
}

/// Since the start: slots that waited a pass for [`PARK_PER_PASS`].
pub(crate) static PARK_PASS_FULL: AtomicU64 = AtomicU64::new(0);
/// Since the start: slots held back for want of card room (`Told::Held`, or
/// left due for the next pass). With `DARNER_TEX_PARK=1`: none.
pub(crate) static SLOTS_HELD: AtomicU64 = AtomicU64::new(0);
/// Since the start, with `DARNER_TEX_PARK=1`: slots made with no card room
/// whose texture could not be parked or was not found as one the park
/// weighs (a view of another kind, a placed view with no resource found,
/// one not parkable): made all the same, the texture pool placing the copy
/// where there is room (a card hole, else a parked block) or the card
/// taking it as before. Held, they were the flashing distant trees of runs
/// 153554 and 152833 (33,025 and 82,189 "card past 97 %").
pub(crate) static PARK_THROUGH: AtomicU64 = AtomicU64::new(0);

/// Bytes (whole console layouts) of textures made small that a pass with room
/// lets grow to their levels at most (`crate::resource::grow_small`).
const GROW_PER_PASS: u64 = 64 << 20;
/// [`GROW_PER_PASS`] with texture residency (`DARNER_TEX_RESIDENCY=1`),
/// which keeps the room for them.
const GROW_PER_PASS_RESIDENCY: u64 = 256 << 20;
/// Free bytes of the texture pool kept when copies made small grow there with
/// the card short of room (`grow_small`).
const GROW_KEEP_FREE: u64 = 512 << 20;

/// Frames after a whole upload of a texture picked by index at which its
/// memory is looked at again, each counted from the look before.
const RECHECK_FRAMES: [u64; 5] = [4, 12, 40, 120, 400];

/// Slots with no host texture at all admitted just over the 72% room line.
pub(crate) static HEAP_TEXTURES_FIRST_FULL: AtomicU64 = AtomicU64::new(0);

/// First uploads are bounded in one window so a whole frame of faces cannot
/// commit together. The room check charges the texture's actual bytes: a
/// 12 KiB face must not reserve 64 MiB and shut out the other faces before
/// either the window or the 80% ceiling is near.
fn first_upload_window_ms() -> u64 {
    static MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("DARNER_TEXTURE_FIRST_UPLOAD_WINDOW_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(5000)
            .max(1)
    })
}

fn first_upload_window_bytes() -> u64 {
    static MB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MB.get_or_init(|| {
        std::env::var("DARNER_TEXTURE_FIRST_UPLOAD_WINDOW_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(128)
            .saturating_mul(1 << 20)
    })
}

static FIRST_UPLOAD_WINDOW: std::sync::Mutex<(u64, u64)> = std::sync::Mutex::new((0, 0));

/// First-upload window admission; a commit deferral stops the pass for retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowAdmission {
    Admitted,
    Full,
    CommitDeferred,
}

fn first_upload_reserve(bytes: u64, memory: Option<[u64; 4]>, has_commit: bool) -> WindowAdmission {
    let now = crate::host::now_ms() / first_upload_window_ms();
    let cap = first_upload_window_cap(memory);
    let mut window = FIRST_UPLOAD_WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    first_upload_admission(&mut window, now, bytes, cap, has_commit)
}

/// Without an explicit `DARNER_TEXTURE_FIRST_UPLOAD_WINDOW_MB`, the window
/// spends the real headroom under the hard guards, not a flat 128 MiB. Each
/// upload is still checked against `room_for_first_upload`, so the 72% line
/// and 80% ceiling remain the binding limits as the window drains.
fn first_upload_window_cap(memory: Option<[u64; 4]>) -> u64 {
    static EXPLICIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *EXPLICIT.get_or_init(|| std::env::var_os("DARNER_TEXTURE_FIRST_UPLOAD_WINDOW_MB").is_some()) {
        first_upload_window_bytes()
    } else {
        crate::resource::first_upload_headroom(memory)
    }
}

/// The accounting in [`first_upload_reserve`], kept separate so a test can
/// prove that small faces do not use a 64 MiB room-check floor as their cost.
fn first_upload_admission(
    window: &mut (u64, u64),
    now: u64,
    bytes: u64,
    cap: u64,
    has_commit: bool,
) -> WindowAdmission {
    if window.0 != now {
        *window = (now, 0);
    }
    let Some(spent) = window.1.checked_add(bytes).filter(|&spent| spent <= cap) else {
        return WindowAdmission::Full;
    };
    if !has_commit {
        return WindowAdmission::CommitDeferred;
    }
    window.1 = spent;
    WindowAdmission::Admitted
}

#[cfg(test)]
mod first_upload_window_tests {
    use super::{WindowAdmission, first_upload_admission};

    fn first_upload_spend(window: &mut (u64, u64), now: u64, bytes: u64, cap: u64) -> bool {
        first_upload_admission(window, now, bytes, cap, true) == WindowAdmission::Admitted
    }

    #[test]
    fn first_upload_deferred_for_commit_preserves_the_exact_remaining_allowance() {
        let mut window = (7, 40);
        let admit = |w: &mut (u64, u64), bytes, commit| first_upload_admission(w, 7, bytes, 100, commit);
        assert_eq!(admit(&mut window, 60, false), WindowAdmission::CommitDeferred);
        assert_eq!(window, (7, 40));
        assert_eq!(admit(&mut window, 61, true), WindowAdmission::Full);
        assert_eq!(admit(&mut window, 60, true), WindowAdmission::Admitted);
        assert_eq!(window, (7, 100));
    }

    #[test]
    fn small_first_uploads_share_the_window_by_their_own_bytes() {
        let cap = 128 << 20;
        let mut window = (7, 0);
        assert!(first_upload_spend(&mut window, 7, 12 << 10, cap));
        assert!(first_upload_spend(&mut window, 7, 217 << 10, cap));
        let spent = (12 + 217) << 10;
        assert_eq!(window, (7, spent));
        assert!(first_upload_spend(&mut window, 7, 64 << 20, cap));
        let spent = spent + (64 << 20);
        assert_eq!(window.1, spent);
        assert!(!first_upload_spend(&mut window, 7, 64 << 20, cap));
        assert_eq!(window.1, spent, "a refused upload must not spend again");
        assert!(first_upload_spend(&mut window, 8, 64 << 20, cap));
    }

    #[test]
    fn a_ceiling_sized_window_admits_a_backlog() {
        let cap = 956 << 20;
        let mut window = (7, 0);
        let each = 217 << 10;
        for _ in 0..4000 {
            assert!(first_upload_spend(&mut window, 7, each, cap));
        }
        let spent = window.1;
        assert_eq!(spent, 4000 * each);
        assert!(!first_upload_spend(&mut window, 7, cap - spent + 1, cap));
    }

    #[test]
    fn a_refused_window_opener_starves_no_smaller_face() {
        let cap = 128 << 20;
        let mut window = (7, 0);
        // The window's first request is past the cap: refused, nothing spent.
        assert!(!first_upload_spend(&mut window, 7, 256 << 20, cap));
        assert_eq!(window, (7, 0));
        // The smaller faces of the same window still go.
        assert!(first_upload_spend(&mut window, 7, 12 << 10, cap));
        assert_eq!(window.1, 12 << 10);
    }

    #[test]
    fn placed_buffer_is_excluded_from_texture_check() {
        let mut buf = [0u32; 14];
        buf[0] = 1; // D3D12_RESOURCE_DIMENSION_BUFFER
        let mut tex2d = [0u32; 14];
        tex2d[0] = 3; // D3D12_RESOURCE_DIMENSION_TEXTURE2D
        assert_eq!(crate::resource::placed_bytes(&buf), None);
        assert_ne!(buf[0], tex2d[0]);
    }
}

/// The look count of a slot a look found changed with nothing told of it
/// ([`painted_every`]): looked at again every so many frames for good,
/// not by [`RECHECK_FRAMES`].
const PAINTED: u8 = u8::MAX;

/// How many frames apart a texture picked by index is looked at once a look
/// found it changed with nothing to tell of it (`DARNER_PAINTED_EVERY=<frames>`;
/// 0 or unset: as before, by [`RECHECK_FRAMES`], and no more after the last).
///
/// Such a texture is one the title paints through another view of its pages
/// (all of 191 in a run on an RTX 3080 Ti had blocks shown elsewhere): six
/// slots, changed again and again 13 to 53 frames after their upload, the
/// next looks of the schedule after one at the next frame. Between looks it
/// was shown as it was up to 40 frames before (three seconds at 12 frames a
/// second), and after the fifth look found it as it was, until its slot was
/// written again. A look reads 48 KiB.
fn painted_every() -> u64 {
    static EVERY: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *EVERY.get_or_init(|| std::env::var("DARNER_PAINTED_EVERY").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0).min(120))
}

/// The memory (start addresses) of textures a look found painted, with
/// [`painted_every`]: one uploaded there again starts at that pace, under
/// whatever slot, and not by [`RECHECK_FRAMES`]. The mark is a slot's, and a
/// slot written again lost it: in a run on an RTX 3080 Ti such textures were
/// found changed for the first time 56 and 176 frames after their upload,
/// at the schedule's second and third looks, shown as they were before for
/// up to that long. At most [`PAINTED_AT_MOST`] addresses; memory used again
/// for another texture costs that one a look a frame.
static PAINTED_AT: std::sync::Mutex<Option<std::collections::HashSet<u64>>> = std::sync::Mutex::new(None);

const PAINTED_AT_MOST: usize = 4096;

/// `at` holds a texture a look found painted ([`PAINTED_AT`]).
fn painted_at(at: u64) {
    let mut set = PAINTED_AT.lock().unwrap_or_else(|e| e.into_inner());
    let set = set.get_or_insert_with(Default::default);
    if set.len() >= PAINTED_AT_MOST {
        set.clear();
    }
    set.insert(at);
}

/// The wait and look count of an upload's first look: at [`painted_every`]'s
/// pace for memory found painted before ([`PAINTED_AT`]), else as given.
fn first_look(at: u64, wait: u64, looks: u8) -> (u64, u8) {
    if painted_every() > 0
        && PAINTED_AT.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|set| set.contains(&at))
    {
        (painted_every(), PAINTED)
    } else {
        (wait, looks)
    }
}

/// Looks at uploaded textures picked by index that found the memory as it
/// was, and that found it changed (uploaded again), since the start.
pub(crate) static HEAP_TEXTURES_RECHECKED: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Uploads of textures already on the card made while it had no room for
/// new ones, since the start.
pub(crate) static HEAP_TEXTURES_REUPLOADED_FULL: AtomicU64 = AtomicU64::new(0);

/// Whether a pass over the textures picked by index on a full card holds
/// back the slots that need a new host copy (`DARNER_FULL_CARD_PASS=0`:
/// no, as before: they stay due, each pass looks at the same ones again
/// and stops at the 257th). Held back, such a slot is looked at again
/// after about four seconds or as soon as the card has room, and the pass
/// goes on to the slots behind it: the ones whose host copy exists and
/// only wants bringing up to date, and the ones whose memory went (letting
/// their host copies go is what makes room). What is uploaded while the
/// card has room is the same either way.
fn full_card_pass() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_FULL_CARD_PASS").is_none_or(|v| v != "0"))
}

/// Whether a texture that has its host copy is still brought up to date
/// while the card has no room for new ones (`DARNER_REUPLOAD_WHEN_FULL=0`:
/// no).
fn reupload_when_full() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_REUPLOAD_WHEN_FULL").is_none_or(|v| v != "0"))
}

/// Whether textures picked by index are looked at again after their upload
/// (`DARNER_HEAP_RECHECK=0`: no).
fn heap_recheck() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_HEAP_RECHECK").is_none_or(|v| v != "0"))
}
/// Times a placed texture's slot was passed over because its memory is not
/// mapped.
pub(crate) static HEAP_TEXTURES_SAME: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_TEXTURES_AWAY: AtomicU64 = AtomicU64::new(0);
/// Slots the pass found up to date already: their texture is uploaded by
/// the draws that read it through a table (it has a staging buffer).
pub(crate) static HEAP_TEXTURES_TABLED: AtomicU64 = AtomicU64::new(0);
/// The queue of textures picked by index at the last pass
/// (`TextureQueue::census`): slots in it, due, waiting for their memory,
/// uploaded in part, the frames the oldest due one has waited, and those
/// uploaded whole that wait for a look again; then, for the benchmark
/// record, due slots not uploaded since their last write whose memory no
/// look found missing (late on the layer's side) and those a look found not
/// mapped (late on the title's), and the slots held back for card room.
pub(crate) static HEAP_TEXTURES_QUEUE: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
/// The pace frame (`crate::frame::current`) of the pass that stored
/// [`HEAP_TEXTURES_QUEUE`], plus one (0: no pass yet), while the benchmark
/// record is on: stored after it, with Release, so a reader that loads it
/// first (Acquire) sees, in each cell, that pass's census or a later one's.
/// Not one pass's census as a whole: passes run on several recording
/// threads at once and their stores can interleave, so a reader may see
/// cells of two censuses a moment apart (the late counts then need not add
/// up to the due one).
pub(crate) static HEAP_TEXTURES_CENSUS_PACE: AtomicU64 = AtomicU64::new(0);
/// Since the start, for the benchmark record (while it is on): the pass over
/// textures picked by index, nanoseconds from its entry to its end, and
/// passes that ran to their end (one returning early is in neither). Never
/// swapped.
pub(crate) static TEX_PASS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Since the start: looks at a slot uploaded in part that found no more of
/// its memory mapped; uploads of textures not all mapped; and of those,
/// the ones whose first page was not there (asked by the first page alone,
/// as before, they counted as not there at all).
pub(crate) static HEAP_TEXTURES_PARTLY: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Microseconds the pass over textures picked by index spent, since the
/// last 5-second line, on: looks again at slots uploaded whole (a
/// fingerprint of 48 KiB), asking how much of a texture's memory is mapped,
/// asking whether a host copy holds what memory holds (a digest of all of
/// it), staging uploads (`readable`); the passes in all; making host copies
/// (`resource::host_resource`: creation, residency); and making the slots'
/// views (`mirror`, the placed texture's resource). In the first runs with
/// the line (2026-11-26 16:52) the first four were a third of the passes'
/// time. The pass stops at `DARNER_TEXTURE_STAGE_MS` (16 in
/// the launcher), and in play it ran 18-20 ms a frame for about 20
/// textures: these say what took the time.
/// In nanoseconds: in microseconds each call lost what it took below the
/// next whole one, and a slot asks five or six such short questions.
pub(crate) static HEAP_TEXTURE_NANOS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// `f`'s result, its time added to [`HEAP_TEXTURE_NANOS`]' place `slot`.
fn timed<T>(slot: usize, f: impl FnOnce() -> T) -> T {
    let started = std::time::Instant::now();
    let out = f();
    HEAP_TEXTURE_NANOS[slot].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    out
}

/// Nanoseconds of the pass over textures picked by index outside the parts
/// of [`HEAP_TEXTURE_NANOS`], since the last 5-second line (2026-11-26 in a
/// cutscene: 846 of 1,408 ms were none of those): telling the queue what
/// came of each slot (`TextureQueue`, its lock included); reading the slots'
/// records (the view a slot holds, what its host slot was made from);
/// fingerprints made after an upload or a look that found the host copy
/// the same (for the looks again, `RECHECK_FRAMES`); handing first uploads
/// to the copy queue ahead (`texture::ahead`: the staging buffer is made
/// here); slots shown after their upload, flipped, or made at once; asking
/// whether a staged texture's memory is all there (`texture::staged`); the
/// other checks of an upload (the device, the staging map, the commit
/// reserve); and the pass's work before its loop over the slots (not in
/// [`HEAP_TEXTURE_NANOS`]' place 4: what was due made due, the slots due
/// found and ordered, the flips and remade views of earlier uploads).
pub(crate) static HEAP_TEXTURE_REST: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

/// `f`'s result, its time added to [`HEAP_TEXTURE_REST`]' place `slot`.
fn rest<T>(slot: usize, f: impl FnOnce() -> T) -> T {
    let started = std::time::Instant::now();
    let out = f();
    HEAP_TEXTURE_REST[slot].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    out
}

/// Slots the pass took up since the last 5-second line, and what came of
/// them: looked at again after an upload and found unchanged; memory not
/// mapped; no more of it mapped than at its upload in part; nothing to
/// bring up to date (a texture the host writes, no texture); held back for
/// want of room on the card; the host copy held those bytes; uploaded by
/// the copy queue ahead; uploaded in the pass's list; read through tables
/// (the draws upload it). Places: [`slot_outcome`].
pub(crate) static HEAP_TEXTURE_SLOTS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
/// Places of [`HEAP_TEXTURE_SLOTS`].
mod slot_outcome {
    pub(super) const TAKEN: usize = 0;
    pub(super) const UNCHANGED: usize = 1;
    pub(super) const AWAY: usize = 2;
    pub(super) const NO_MORE: usize = 3;
    pub(super) const NOTHING: usize = 4;
    pub(super) const HELD: usize = 5;
    pub(super) const SAME: usize = 6;
    pub(super) const AHEAD: usize = 7;
    pub(super) const LISTED: usize = 8;
    pub(super) const TABLED: usize = 9;
}

fn outcome(which: usize) {
    HEAP_TEXTURE_SLOTS[which].fetch_add(1, Ordering::Relaxed);
}

/// Whether the pass over textures picked by index tells the queue what came
/// of its slots a batch at a time ([`Tells`]), and takes what the queue
/// knows of a slot looked at again with the slots due
/// (`HostHeap::texture_slots_due_known`; `DARNER_QUEUE_BATCH=0`: each told
/// and asked at its turn, a take of the queue's lock each, as before).
fn queue_batch() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_QUEUE_BATCH").is_none_or(|v| v != "0"))
}

/// What the pass over textures picked by index found of its slots, told to
/// the queue [`Tells::BATCH`] slots at a time and when the pass ends
/// (`HostHeap::texture_slots_told`): a take of the queue's lock for a batch,
/// where each slot took it once or twice (90,000-250,000 slots in 5 s of a
/// cutscene, log-20261126-233017, while the recording threads took it for
/// every record they made). A slot's entry is told of after a few more slots'
/// work, as it would be if the pass's thread had been held up for that long;
/// the queue drops what is told of a write that is not the one it holds
/// (`TextureQueue::same`), as before. With [`queue_batch`] off, each at once.
struct Tells<'a> {
    host: &'a crate::descriptor::host::HostHeap,
    told: Vec<(u32, u64, u64, crate::descriptor::host::Told)>,
    rechecks: Vec<crate::descriptor::host::TextureRecheck<'a>>,
}

impl Tells<'_> {
    /// Few slots' work (some microseconds each), so that a pass that takes
    /// the slots due meanwhile on another thread finds few of these told
    /// late.
    const BATCH: usize = 64;

    fn tell(&mut self, index: u32, write: u64, what: crate::descriptor::host::Told) {
        use crate::descriptor::host::Told;
        let host = self.host;
        if !queue_batch() {
            rest(0, || match what {
                Told::Done(again) => host.texture_slot_done(index, write, again),
                Told::Recheck(due, at, print, looks, uploaded) => {
                    host.texture_slot_recheck(index, write, due, at, print, looks, uploaded);
                }
                Told::Later(frame, most) => host.texture_slot_later(index, write, frame, most),
                Told::Held(due) => host.texture_slot_held(index, write, due),
            });
            return;
        }
        self.told.push((index, write, crate::frame::current(), what));
        if self.told.len() >= Self::BATCH {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if !self.told.is_empty() {
            let host = self.host;
            rest(0, || host.texture_slots_told(&mut self.told));
        }
        self.rechecks.clear();
    }
}

impl Drop for Tells<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}

/// `DARNER_STREAM_STAGES`: the pass serves slot `index`, at `memory`; the
/// first time if it was not looked at before and nothing of it was
/// uploaded in part before (`crate::stagetimes::served`).
fn stage_served(
    host: &crate::descriptor::host::HostHeap,
    index: u32,
    looked_before: bool,
    memory: impl FnOnce() -> Option<(u64, u64)>,
) {
    if crate::stagetimes::on() && !looked_before && rest(0, || host.texture_slot_mapped(index)) == 0 {
        crate::stagetimes::served(memory());
    }
}

/// `DARNER_STREAM_STAGES`: what the pass found of slot `index`, for a slot
/// that shows a stand-in (`crate::stagetimes::standwait::saw`).
fn stage_saw(host: &crate::descriptor::host::HostHeap, index: u32, what: u16) {
    crate::stagetimes::standwait::saw(std::ptr::from_ref(host) as usize, index, what);
}

/// Of [`HEAP_TEXTURE_REST`]' place 4 (slots shown after their upload,
/// flipped or made at once), since the last 5-second line: nanoseconds and
/// calls of slots made at once (`HostHeap::mirror` by the pass), of slots
/// shown after their upload (`texture_slot_show_after`), and of slots
/// flipped (`texture_slot_flip`, or made at once as they show an earlier
/// view of the same texture): [ns made, ns after, ns flipped, made, after,
/// flipped].
pub(crate) static HEAP_TEXTURE_SHOWN: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// `f`'s result, its time added to [`HEAP_TEXTURE_REST`]' place 4 and to
/// [`HEAP_TEXTURE_SHOWN`]' place `which`.
fn shown<T>(which: usize, f: impl FnOnce() -> T) -> T {
    let started = std::time::Instant::now();
    let out = f();
    let ns = started.elapsed().as_nanos() as u64;
    HEAP_TEXTURE_REST[4].fetch_add(ns, Ordering::Relaxed);
    HEAP_TEXTURE_SHOWN[which].fetch_add(ns, Ordering::Relaxed);
    HEAP_TEXTURE_SHOWN[3 + which].fetch_add(1, Ordering::Relaxed);
    out
}

/// Of the slots the pass found nothing to bring up to date for
/// ([`slot_outcome::NOTHING`]), since the last 5-second line: views of a
/// texture object the host renders to or writes (the queue held them for
/// nothing: a host texture is never uploaded); slots with no texture view
/// or no texture the host can make; slots whose host texture is the host's
/// own (a target, depth or unordered access texture placed in title
/// memory); and of all these, the ones the pass made at once.
pub(crate) static HEAP_TEXTURE_NOTHING: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Of [`HEAP_TEXTURE_REST`]' place 7 (the passes' work before their loops),
/// since the last 5-second line, in nanoseconds: slots made due (room on the
/// card again, memory mapped, unmapped or written, levels waiting); views
/// made again and slots flipped after earlier uploads; the slots due taken
/// from the queue and ordered. (The rest of it: budgets, counts, the card
/// accounting line.)
pub(crate) static HEAP_TEXTURE_BEFORE: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// `f`'s result, its time added to [`HEAP_TEXTURE_BEFORE`]' place `slot`.
fn before<T>(slot: usize, f: impl FnOnce() -> T) -> T {
    let started = std::time::Instant::now();
    let out = f();
    HEAP_TEXTURE_BEFORE[slot].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    out
}

/// Passes since the last 5-second line by kind (the frame's, from
/// [`State::heap_buffers`]; the early one at a frame's first draw; before a
/// bake draw), their loops' nanoseconds by kind, and the passes that stopped
/// at their time and at their bytes.
pub(crate) static HEAP_TEXTURE_PASSES: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
static DROPPED: AtomicU64 = AtomicU64::new(0);
/// What [`DROPPED`] was at the last [`take_dropped`].
static DROPPED_TAKEN: AtomicU64 = AtomicU64::new(0);

static TABLE_SLOT_DROPS: AtomicU64 = AtomicU64::new(0);

/// Direct and indirect bind calls dropped because a fresh descriptor table
/// could not obtain its contiguous dynamic slots, since the last report.
pub(crate) fn take_table_slot_drops() -> u64 {
    TABLE_SLOT_DROPS.swap(0, Ordering::Relaxed)
}

/// Marks the last traced draw as not run on the host.
#[cfg(feature = "diagnostics")]
fn dropped(pipeline: usize) {
    crate::pipeline::note_drop(pipeline as This);
    if let Some(last) = FRAME.lock().unwrap_or_else(|e| e.into_inner()).last_mut() {
        last.push_str(" DROPPED");
    }
}

/// Dispatches run on the host so far.
static DISPATCHED: AtomicU64 = AtomicU64::new(0);

pub(crate) fn dispatched() -> u64 {
    DISPATCHED.load(Ordering::Relaxed)
}

/// What a render target or depth view of the host is made from: the host
/// texture, and [`crate::descriptor::RtvRecord::key`].
type TargetKey = (usize, (usize, [u32; 7]));

struct BoundTargets {
    keys: (Vec<TargetKey>, Option<TargetKey>),
    colour: Vec<(Option<ID3D12Resource>, Option<D3D12_RENDER_TARGET_VIEW_DESC>)>,
    depth: Option<(ID3D12Resource, Option<D3D12_DEPTH_STENCIL_VIEW_DESC>)>,
}

impl BoundTargets {
    fn restore(&self, list: &HostList, host: &crate::host::Host) {
        let handles = self.colour.iter().map(|(texture, desc)| {
            if let Some(texture) = texture {
                list.keep(texture);
            }
            host.rtv(texture.as_ref(), desc.as_ref())
        });
        let mut inline = [D3D12_CPU_DESCRIPTOR_HANDLE::default(); 8];
        let overflow;
        let rtvs = if handles.len() <= inline.len() {
            let len = handles.len();
            for (to, from) in inline.iter_mut().zip(handles) {
                *to = from;
            }
            &inline[..len]
        } else {
            overflow = handles.collect::<Vec<_>>();
            &overflow
        };
        let dsv = self.depth.as_ref().map(|(texture, desc)| {
            list.keep(texture);
            host.dsv(texture, desc.as_ref())
        });
        // SAFETY: an open list and descriptors that still name the original attachments.
        unsafe {
            list.list.OMSetRenderTargets(
                rtvs.len() as u32,
                (!rtvs.is_empty()).then_some(rtvs.as_ptr()),
                false,
                dsv.as_ref().map(std::ptr::from_ref),
            )
        };
    }
}

type ViewAddresses = Few<((u8, u32), u64), 8>;

/// Resolve each descriptor once per stage. Use the same address for page
/// preparation and both words bound to the shader, including split pairs.
fn snapshot_view_addresses(user_data: &[UserData], mut resolve: impl FnMut(u8, u32) -> u64) -> ViewAddresses {
    let mut addresses = ViewAddresses::default();
    for u in user_data {
        let RootType::Other(kind) = u.root else { continue };
        if !(USER_VIEW_ADDRESS..=USER_VIEW_ADDRESS + 1).contains(&kind) {
            continue;
        }
        let key = (u.slot, u.dword);
        if !addresses.iter().any(|&(found, _)| found == key) {
            addresses.push((key, resolve(u.slot, u.dword)));
        }
    }
    addresses
}

/// The host address of a root view: its buffer's host copy, or for a
/// constant buffer not 256-byte aligned there (the console needs 16) a
/// copy in upload memory.
/// shortcut: a root view has no size; constant buffers are taken as 64 KiB
/// (cut at their buffer's end), other views as all that is left of their
/// buffer. (They were taken as 1 MiB: 1,452 of the 2,021 mesh vertex
/// streams of a cutscene frame reach further, and what lay past the first
/// megabyte was never brought up to date - meshes without bodies, exploded
/// triangles. `DARNER_ROOT_VIEW_MB` sets a limit again.)
fn root_view(list: &HostList, address: u64, srv: bool) -> Option<u64> {
    root_view_len(list, address, srv).map(|(gpu, _)| gpu)
}

/// [`root_view`], with the bytes asked to be brought up to date (none for a
/// constant buffer copied to scratch).
fn root_view_len(list: &HostList, address: u64, srv: bool) -> Option<(u64, Option<u64>)> {
    static LIMIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let limit = *LIMIT.get_or_init(|| {
        std::env::var("DARNER_ROOT_VIEW_MB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map_or(u64::MAX, |mb| mb << 20)
    });
    let (shadow, len) = if srv {
        let shadow = crate::shadow::find(address, 1)?;
        let len = shadow.left(address).min(limit);
        (Some(shadow), len)
    } else {
        match crate::shadow::find_root_cbv(address)? {
            crate::shadow::RootCbv::Shadow(shadow) => {
                let len = shadow.left(address).min(crate::shadow::ROOT_CBV_LEN);
                (Some(shadow), len)
            }
            crate::shadow::RootCbv::Scratch(len) => (None, len),
        }
    };
    if let Some(shadow) = shadow {
        let gpu = shadow.gpu(address);
        if srv || gpu % 256 == 0 {
            // (A root SRV gives no length: to the window's end, `crate::winreads`' wide.)
            if srv {
                shadow.refresh_wide(list, address, len);
            } else {
                shadow.refresh(list, address, len);
            }
            #[cfg(feature = "diagnostics")]
            crate::book::root(gpu, len);
            return Some((gpu, Some(len)));
        }
        // `DARNER_PORTED_CORE_OWNED_READS`: memory the GPU owns, from its host copy.
        if let Some(gpu) = crate::ported_core_owned_reads::root_constant(list, &shadow, address, len) {
            return Some((gpu, None));
        }
    }
    if let Some((_, gpu)) = list.place_constant(address as usize, len as usize) {
        return Some((gpu, None));
    }
    list.fill_scratch(address as *const u8, len).map(|gpu| (gpu, None))
}

macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

/// Sets root argument `slot`: whether that changed it.
fn set(roots: &mut Vec<Root>, slot: u32, root: Root) -> bool {
    let slot = slot as usize;
    if roots.len() <= slot {
        roots.resize(slot + 1, Root::None);
    }
    let changed = roots[slot] != root;
    roots[slot] = root;
    changed
}

/// [`State::rebinds`]'s counts: of root constants, of the rest.
const CONSTANTS: usize = 0;
const OTHERS: usize = 1;

/// With `DARNER_SUBMIT_DETAIL=1`, what a pass keeps to class its slots: the
/// written ones, and what its part held before it was forgotten.
struct SlotWatch {
    /// The slots of the changed list, a bit each.
    changed: Vec<u64>,
    /// This pass's part and the number of parts, if it has one.
    part: Option<(u32, u32)>,
    /// What the slots of the part held: copy, from, to.
    before: std::collections::HashMap<u32, (usize, u64, u64)>,
}

impl SlotWatch {
    fn new(
        changed: &[u32],
        ranges: &HeapRanges<std::sync::Arc<crate::shadow::Shadow>>,
        part: Option<(u32, u32)>,
    ) -> Self {
        let mut bits = Vec::new();
        for &slot in changed {
            let word = slot as usize / 64;
            if word >= bits.len() {
                bits.resize(word + 1, 0u64);
            }
            bits[word] |= 1 << (slot % 64);
        }
        let before = part.map_or_else(Default::default, |(part, parts)| {
            ranges
                .packed()
                .iter()
                .filter(|(slot, _)| slot % parts == part)
                .map(|(slot, (copy, from, to))| (*slot, (std::sync::Arc::as_ptr(copy) as usize, *from, *to)))
                .collect()
        });
        SlotWatch { changed: bits, part, before }
    }

    fn is_changed(&self, slot: u32) -> bool {
        self.changed.get(slot as usize / 64).is_some_and(|w| w & (1 << (slot % 64)) != 0)
    }

    /// What the look found for `slot` against what it held before (see
    /// `submit_detail::heap_slots_found`). The first look of a slot in this
    /// pass's part compares with what the part held; any other, with what
    /// `ranges` holds (for a slot looked at twice, what the first look
    /// found). `done`: the slots noted in this pass, a bit each.
    fn class(
        &self,
        slot: u32,
        now: Option<&(std::sync::Arc<crate::shadow::Shadow>, u64, u64)>,
        ranges: &HeapRanges<std::sync::Arc<crate::shadow::Shadow>>,
        done: &mut Vec<u64>,
    ) -> usize {
        let word = slot as usize / 64;
        if word >= done.len() {
            done.resize(word + 1, 0);
        }
        let again = done[word] & (1 << (slot % 64)) != 0;
        done[word] |= 1 << (slot % 64);
        let kept = |(copy, from, to): &(std::sync::Arc<crate::shadow::Shadow>, u64, u64)| (std::sync::Arc::as_ptr(copy) as usize, *from, *to);
        let before = match self.part {
            Some((part, parts)) if slot % parts == part && !again => self.before.get(&slot).copied(),
            _ => ranges.get(slot).map(kept),
        };
        match (now.map(kept), before) {
            (None, None) => 0,
            (None, Some(_)) => 1,
            (Some(_), None) => 3,
            (Some(now), Some(before)) if now == before => 2,
            (Some(_), Some(_)) => 4,
        }
    }
}

/// The pass over the buffer views of `heap` that shaders pick by index
/// ([`State::heap_buffers`]): their host slots are made, and the host copies
/// they show are to be refreshed.
fn heap_buffer_pass(heap: &crate::descriptor::Heap, host: &crate::descriptor::host::HostHeap, frame: u64) -> Vec<crate::host::aside::Refresh> {
    let started = std::time::Instant::now();
    // Per host heap: the host copy and range each slot's buffer view
    // reads, kept from pass to pass. Only the slots written since the
    // last pass are looked at again (83,000 slots a pass otherwise, 0.1 s
    // at best); all of them every 16 passes, because a view of a
    // released resource goes stale without a write, and a slot written
    // before its memory had a host copy is only made then.
    let mut kept = host.buffer_sweep.lock().unwrap_or_else(|e| e.into_inner());
    let detail = crate::host::submit_detail::on();
    let slotted = crate::host::submit_detail::slots();
    let locked = detail.then(std::time::Instant::now);
    let BufferSweep { passes, ranges, unwatched, last_spans, picks } = &mut *kept;
    if heap_copy_ids() {
        ranges.enable_ids();
    }
    let changed = host.buffer_changes();
    // (the port source, `DARNER_PORTED_CORE_DESC=1`) The slots an event named since the
    // last pass, and no round over the others (`crate::ported_core_desc`).
    let ported = crate::ported_core_desc::on();
    let (changed, named) = if ported {
        let (slots, all, why) = picks.begin(frame, changed, || host.buffer_slots());
        (Vec::new(), Some((slots, all, why)))
    } else {
        (changed, None)
    };
    let all = named.as_ref().map_or(*passes == 0 || (*passes % HEAP_ROUND == 0 && !heap_spread()), |n| n.1);
    // What the details below take from the gather figure: the slots'
    // classes are made here, outside it.
    let mut watched = std::time::Duration::ZERO;
    let mut lists = [0u64; 3];
    let mut watch = None;
    let mut slots = if let Some((slots, all, _)) = named.as_ref() {
        if *all {
            ranges.clear();
        }
        slots.clone()
    } else if all {
        ranges.clear();
        host.buffer_slots()
    } else if heap_spread() {
        // The written ones, and this pass's part of the others.
        let (part, parts) = ((*passes % HEAP_ROUND) as u32, HEAP_ROUND as u32);
        let begun = detail.then(std::time::Instant::now);
        watch = slotted.then(|| SlotWatch::new(&changed, ranges, Some((part, parts))));
        watched += begun.map_or_else(Default::default, |at| at.elapsed());
        let mut slots = if heap_gather_quick() && !crate::shadow::grow() {
            // What the part holds stays until its slot is looked at
            // again; what is no longer a buffer slot goes now.
            let slots = host.buffer_slots_part(part, parts);
            ranges.keep_part(part, parts, &slots);
            slots
        } else {
            ranges.forget_part(part, parts);
            host.buffer_slots_of(part, parts)
        };
        let begun = detail.then(std::time::Instant::now);
        if let Some(watch) = &watch {
            let overlap = slots.iter().filter(|&&slot| watch.is_changed(slot)).count();
            lists = [changed.len() as u64, slots.len() as u64, overlap as u64];
        }
        watched += begun.map_or_else(Default::default, |at| at.elapsed());
        slots.extend(changed);
        slots
    } else {
        let begun = detail.then(std::time::Instant::now);
        watch = slotted.then(|| SlotWatch::new(&changed, ranges, None));
        lists[0] = changed.len() as u64;
        watched += begun.map_or_else(Default::default, |at| at.elapsed());
        changed
    };
    *passes += 1;
    // (the port source's memory line: the slots looked at, by why: written, or every slot.)
    HEAP_PASS_VIEWS[0].fetch_add(slots.len() as u64, Ordering::Relaxed);
    if let Some((_, _, why)) = named {
        // (By what named them; the fifth: left to a draw's table at the last look.)
        for (count, n) in HEAP_PASS_WHY.iter().zip(why) {
            count.fetch_add(n, Ordering::Relaxed);
        }
    } else {
        HEAP_PASS_WHY[if all { 3 } else { 0 }].fetch_add(slots.len() as u64, Ordering::Relaxed);
    }
    #[cfg(feature = "diagnostics")]
    if crate::shadow::grow() {
        HEAP_LOOKS[1].fetch_add(1, Ordering::Relaxed);
    }
    // Slots kept on a window a longer one took the place of are looked at
    // now, not at their turn in the round (up to HEAP_ROUND passes later):
    // `look` makes them again on the longer one (`crate::shadow::grow`).
    // Meanwhile what shaders write through the one is not in the other
    // before the copy back and a refresh, a frame late.
    if !all && crate::shadow::grow() && crate::shadow::any_taken_over() {
        slots.extend(ranges.slots_where(|copy| copy.is_taken_over()));
        slots.sort_unstable();
        slots.dedup();
    }
    // Whether the device was there before the pass: a view that removes
    // it is named below.
    static GONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let alive = !GONE.load(Ordering::Relaxed) && crate::descriptor::host::device_removed().is_none();
    let mut unordered = Vec::new();
    // (The pass's parts for its once-a-second line, `crate::ported_core_desc::line`.)
    let chosen = std::time::Instant::now();
    crate::ported_core_desc::spent(crate::ported_core_desc::Part::Choose, (chosen - started).as_micros() as u64);
    /// The title's heap, for the threads that look.
    struct Shared<'a>(&'a crate::descriptor::Heap);
    // SAFETY: a heap is free-threaded (its methods are called by any thread of
    // the title's), and it lives until all of them have looked.
    unsafe impl Sync for Shared<'_> {}
    impl Shared<'_> {
        fn handle(&self, index: u32) -> Option<u64> {
            self.0.handle(index)
        }
    }
    let heap = Shared(heap);
    // What a slot of the title's shows: its copy and range, and whether it is
    // an unordered view.
    // `find`: where the nanoseconds in `buffer_copy` are added, if asked.
    let look = |batch: &mut crate::descriptor::host::QueueFlusher<'_>, index: u32, mut find: Option<&mut u64>| {
        #[cfg(feature = "diagnostics")]
        if crate::shadow::grow() {
            HEAP_LOOKS[0].fetch_add(1, Ordering::Relaxed);
        }
        // A draw's table's: the draw brings what it reads up to date.
        if host.copied_tabled(index, frame) {
            return None;
        }
        let mut view = batch.mirror_for_pass(index, heap.handle(index)?)?;
        // A slot made on a window a longer one took the place of is made
        // again on the longer one (`crate::shadow::grow`).
        if host.shows_taken_over(index) {
            host.make_again(index);
            view = batch.mirror_for_pass(index, heap.handle(index)?)?;
            crate::shadow::GROWN[1].fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            if host.shown(index).is_none() {
                HEAP_MADE_AGAIN_NULL.fetch_add(1, Ordering::Relaxed);
            }
        }
        // The copy the slot shows (`buffer_copy`), not the one the
        // view's range alone would find.
        let found_at = find.is_some().then(std::time::Instant::now);
        let copy = crate::descriptor::host::buffer_copy(&view);
        if let (Some(find), Some(at)) = (find.as_deref_mut(), found_at) {
            *find += at.elapsed().as_nanos() as u64;
        }
        let (mut shadow, mut address, mut len) = copy?;
        #[cfg(feature = "diagnostics")]
        if host.shows(index, &shadow.buffer) == Some(false) {
            HEAP_VIEWS_ELSEWHERE.fetch_add(1, Ordering::Relaxed);
            if crate::shadow::grow() {
                if let Some(shown) = host.shown(index) {
                    let why = crate::shadow::copy_kind(&shown) * 5 + crate::shadow::copy_kind(&shadow.buffer);
                    HEAP_ELSEWHERE_WHY[why].fetch_add(1, Ordering::Relaxed);
                }
                if crate::descriptor::host::view_outside_buffer(&view) {
                    HEAP_ELSEWHERE_OUTSIDE.fetch_add(1, Ordering::Relaxed);
                }
                HEAP_ELSEWHERE_SLOTS.lock().unwrap_or_else(|e| e.into_inner()).insert(index);
            }
        }
        // With growing windows the slot may show another copy than the one
        // brought up to date for it: a takeover between the look above and
        // here, a view's own bytes whose window moved (`view_home` counts
        // from the window's start), a title buffer made or let go since the
        // slot was. Made again once, on what is found now; what it showed is
        // retired by `keep`.
        if crate::shadow::grow() && host.shows(index, &shadow.buffer) == Some(false) {
            host.make_again(index);
            view = host.mirror(index, heap.handle(index)?, true)?;
            let found_at = find.is_some().then(std::time::Instant::now);
            let copy = crate::descriptor::host::buffer_copy(&view);
            if let (Some(find), Some(at)) = (find.as_deref_mut(), found_at) {
                *find += at.elapsed().as_nanos() as u64;
            }
            (shadow, address, len) = copy?;
            #[cfg(feature = "diagnostics")]
            if host.shows(index, &shadow.buffer) == Some(false) {
                HEAP_VIEWS_STILL_ELSEWHERE.fetch_add(1, Ordering::Relaxed);
            }
        }
        let written = crate::picked::on() && view_kind(&view) == Some(ResourceType::Uav);
        Some(((shadow, address, address + len), written))
    };
    let gathered = detail.then(std::time::Instant::now);
    // Some slots at a time, on several threads.
    const AT_A_TIME: usize = 256;
    let parts: Vec<&[u32]> = slots.chunks(AT_A_TIME).collect();
    let found: Vec<std::sync::OnceLock<Vec<_>>> = parts.iter().map(|_| Default::default()).collect();
    crate::land::each_view(false, parts.len(), &|n| {
        let mut batch = crate::descriptor::host::QueueFlusher::new(host);
        // (ported) What names the slot from here on, read after the look.
        type Shows = Option<((std::sync::Arc<crate::shadow::Shadow>, u64, u64), bool)>;
        let kept_of = |index: u32, shows: &Shows| {
            ported.then(|| crate::ported_core_desc::look(host, index, heap.handle(index), frame, shows.as_ref().map(|s| &s.0)))
        };
        let Some(watch) = &watch else {
            let looked: Vec<_> = parts[n]
                .iter()
                .map(|&index| {
                    let shows = look(&mut batch, index, None);
                    let kept = kept_of(index, &shows);
                    (index, shows, kept)
                })
                .collect();
            let _ = found[n].set(looked);
            return;
        };
        // Per kind of slot (rota, changed), by what the look did: nothing
        // (in a table a draw reads), found it made from the record it
        // looked at, made it, had no record to make it from. And the
        // nanoseconds in `buffer_copy`.
        let (mut counts, mut ns, mut find) = ([[0u64; 4]; 2], [[0u64; 4]; 2], [0u64; 2]);
        let looked: Vec<_> = parts[n]
            .iter()
            .map(|&index| {
                let kind = usize::from(watch.is_changed(index));
                let tabled = host.copied_tabled(index, frame);
                let handle = if tabled { None } else { heap.handle(index) };
                let current = handle.is_some_and(|handle| host.made_from(index, handle));
                let recorded = handle.is_some_and(crate::descriptor::host::has_record);
                let at = std::time::Instant::now();
                let shows = look(&mut batch, index, Some(&mut find[kind]));
                let took = at.elapsed().as_nanos() as u64;
                let how = if tabled { 0 } else if current { 1 } else if recorded { 2 } else { 3 };
                counts[kind][how] += 1;
                ns[kind][how] += took;
                let kept = kept_of(index, &shows);
                (index, shows, kept)
            })
            .collect();
        crate::host::submit_detail::heap_slots_looked(&counts, &ns, find);
        let _ = found[n].set(looked);
    });
    let seen_slots = detail.then(std::time::Instant::now);
    if alive
        && let Some(why) = crate::descriptor::host::device_removed()
        && !GONE.swap(true, Ordering::Relaxed)
    {
        tracing::error!(why, "the host device went while buffer views of the heap were made");
        crate::host::log_removal_context();
    }
    let after = std::time::Instant::now();
    crate::ported_core_desc::spent(crate::ported_core_desc::Part::Looks, (after - chosen).as_micros() as u64);
    let (mut done, mut classes) = (Vec::new(), [[0u64; 5]; 2]);
    for (index, shows, kept) in found.into_iter().filter_map(std::sync::OnceLock::into_inner).flatten() {
        let range = shows.map(|(range, written)| {
            if written {
                unordered.push(range.clone());
            }
            range
        });
        if let Some(watch) = &watch {
            classes[usize::from(watch.is_changed(index))][watch.class(index, range.as_ref(), ranges, &mut done)] += 1;
        }
        ranges.set(index, range);
        if let Some(kept) = kept {
            picks.looked(index, kept);
        }
    }
    if watch.is_some() {
        crate::host::submit_detail::heap_slots_found(lists, &classes);
    }
    if crate::picked::on() {
        crate::picked::shown(unordered, all);
    }
    let noted = detail.then(std::time::Instant::now);
    #[cfg(feature = "diagnostics")]
    let looked = std::time::Instant::now();
    // Per host copy, the span its picked views cover.
    let mut views = 0u32;
    let measured = crate::winreads::on();
    static LOGGED: AtomicU64 = AtomicU64::new(0);
    // The log line at the end: the first pass and every growth of the set by half. The bytes
    // are summed only for it (the port source, 56af558): `None` when it is not written.
    let grown = |views: u32| {
        let seen = LOGGED.load(Ordering::Relaxed);
        u64::from(views) > seen + seen / 2
    };
    let (copies, bytes, found): (usize, Option<u64>, _);
    // `crate::winused`: each kept view's own range is named here, before the pass's refreshes
    // are queued; the spans below (lowest to highest per copy) are refreshed but not named, so
    // other data between two buffers of a window is not taken for read.
    if crate::winused::kept() {
        let _naming = crate::winused::naming(crate::winused::Namer::Heap);
        for (shadow, from, to) in ranges.ranges() {
            shadow.name_used(*from, to.saturating_sub(*from));
        }
    }
    // (`every` and the loops that use it are in `heap_listing`.)
    static EVERY: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let every = *EVERY.get_or_init(|| {
        std::env::var("DARNER_UNWATCHED_FRAMES").ok().and_then(|v| v.parse().ok()).unwrap_or(1)
    });
    if ported && !measured {
        // (ported) The spans as the slots' looks left them: one step a copy,
        // not one a slot.
        views = picks.views();
        let mut spans: crate::host::ByCopy<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)> =
            std::collections::HashMap::with_capacity_and_hasher(picks.copies(), Default::default());
        for (shadow, from, to) in picks.spans() {
            crate::shadow::heap_used(shadow);
            spans.insert(std::sync::Arc::as_ptr(shadow) as usize, (shadow.clone(), from, to));
        }
        copies = spans.len();
        *last_spans = copies;
        bytes = grown(views).then(|| spans.values().map(|s| s.2 - s.1).sum::<u64>());
        found = heap_listing(spans.into_values(), unwatched, frame, every);
    } else if ranges.ids_on() && !measured {
        views = ranges.packed().len() as u32;
        let spans = ranges.spans();
        spans.iter().for_each(|(shadow, ..)| crate::shadow::heap_used(shadow));
        copies = spans.len();
        bytes = grown(views).then(|| spans.iter().map(|s| s.2 - s.1).sum::<u64>());
        *last_spans = copies;
        found = heap_listing(spans.into_iter(), unwatched, frame, every);
    } else {
        let mut spans: crate::host::ByCopy<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)> =
            std::collections::HashMap::with_capacity_and_hasher(*last_spans, Default::default());
        for (shadow, from, to) in ranges.ranges() {
            views += 1;
            // Each view shaders may pick (whether one does is not known): `crate::winreads`' wide.
            if measured {
                crate::winreads::read(shadow, *from, to - from, crate::winreads::Kind::Wide);
            }
            let key = std::sync::Arc::as_ptr(shadow) as usize;
            let span = spans.entry(key).or_insert_with(|| {
                crate::shadow::heap_used(shadow);
                (shadow.clone(), *from, *to)
            });
            span.1 = span.1.min(*from);
            span.2 = span.2.max(*to);
        }
        copies = spans.len();
        *last_spans = copies;
        bytes = grown(views).then(|| spans.values().map(|s| s.2 - s.1).sum::<u64>());
        found = heap_listing(spans.into_values(), unwatched, frame, every);
    }
    HEAP_PASS_VIEWS[1].fetch_add(copies as u64, Ordering::Relaxed);
    let listed = detail.then(std::time::Instant::now);
    drop(kept);
    #[cfg(feature = "diagnostics")]
    let refreshed = std::time::Instant::now();
    crate::watch::look_at_holes();
    if let (Some(locked), Some(gathered), Some(seen_slots), Some(noted), Some(listed)) = (locked, gathered, seen_slots, noted, listed) {
        crate::host::submit_detail::heap_pass(
            slots.len() as u64,
            u64::from(views),
            [locked - started, (gathered - locked).saturating_sub(watched), seen_slots - gathered, noted - seen_slots, listed - noted, listed.elapsed()],
        );
    }
    #[cfg(feature = "diagnostics")]
    for (sum, time) in HEAP_SPLIT.iter().zip([looked - started, refreshed - looked]) {
        sum.fetch_add(time.as_nanos() as u64, Ordering::Relaxed);
    }
    if let Some(bytes) = bytes {
        LOGGED.store(u64::from(views), Ordering::Relaxed);
        tracing::info!(
            slots = slots.len(),
            views,
            copies,
            mb = bytes >> 20,
            ms = started.elapsed().as_millis(),
            "buffer views of the heap made ready for shaders that pick them by index"
        );
    }
    crate::ported_core_desc::spent(crate::ported_core_desc::Part::After, after.elapsed().as_micros() as u64);
    crate::ported_core_desc::spent(crate::ported_core_desc::Part::Whole, started.elapsed().as_micros() as u64);
    found
}

/// What the pass hands on: per host copy, the span its picked views cover,
/// cut to what the copy has, and (with `every` above 1) not again for the
/// copies that are not write-watched, within `every` frames.
fn heap_listing(
    spans: impl ExactSizeIterator<Item = (std::sync::Arc<crate::shadow::Shadow>, u64, u64)>,
    unwatched: &mut darner_core::FastHashMap<u64, (u64, u64, u64)>,
    frame: u64,
    every: u64,
) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)> {
    // Memory that is not write-watched is copied whole by every refresh.
    // It was once refreshed only every 120 frames (unmapped pages read
    // one by one cost 14 GB a frame in run 11, before they were
    // remembered): streamed geometry then drew from stale buffers, and
    // the garbage ended runs (the card stopped answering 14-90 frames
    // into the opening cutscene; with every frame it ran on). The pass
    // costs some 30 ms a frame this way.
    let mut found = Vec::with_capacity(spans.len());
    if every > 1 {
        let mut next_unwatched =
            darner_core::FastHashMap::with_capacity_and_hasher(unwatched.len(), Default::default());
        for (shadow, from, to) in spans {
            if shadow.unwatched() {
                let id = shadow.id();
                if let Some(&(last, low, high)) = unwatched.get(&id)
                    && frame >= last && frame - last < every && low <= from && to <= high
                {
                    next_unwatched.insert(id, (last, low, high));
                    continue;
                }
                next_unwatched.insert(id, (frame, from, to));
            }
            let end = to.min(from + shadow.left(from));
            found.push((shadow, from, end));
        }
        *unwatched = next_unwatched;
    } else {
        if !unwatched.is_empty() {
            unwatched.clear();
        }
        for (shadow, from, to) in spans {
            let end = to.min(from + shadow.left(from));
            found.push((shadow, from, end));
        }
    }
    found
}

fn f32_array_eq<const N: usize>(a: &[f32; N], b: &[f32; N]) -> bool {
    a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
}

fn viewports_eq(a: &[D3D12_VIEWPORT], b: &[D3D12_VIEWPORT]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            x.TopLeftX.to_bits() == y.TopLeftX.to_bits()
                && x.TopLeftY.to_bits() == y.TopLeftY.to_bits()
                && x.Width.to_bits() == y.Width.to_bits()
                && x.Height.to_bits() == y.Height.to_bits()
                && x.MinDepth.to_bits() == y.MinDepth.to_bits()
                && x.MaxDepth.to_bits() == y.MaxDepth.to_bits()
        })
}

impl State {
    pub(crate) fn reset(&mut self, pipeline: This) {
        self.recorded.forget();
        for (heap, id, first, n) in self.dynamic.drain(..) {
            crate::descriptor::release_dynamic(heap, id, first, n, true);
        }
        self.dyn_slab = (0, 0, 0, 0);
        for (heap, id, first) in self.shared.drain(..) {
            SharedTables::let_go(heap, id, first, true);
        }
        self.pipeline = pipeline as usize;
        self.heaps = [0; 2];
        self.graphics.clear();
        self.compute.clear();
        self.vertex = Default::default();
        self.index = IndexView::default();
        self.targets.clear();
        self.depth = 0;
        self.depth_state = 0;
        self.targets_synced = false;
        self.last_depth_state = 0;
        self.topology = 0;
        self.topology_set = false;
        self.host_topology = None;
        self.host_targets = None;
        self.target_bounds = None;
        self.viewports.clear();
        self.host_viewports_set = false;
        self.scissors.clear();
        self.host_scissors.clear();
        self.host_scissors_set = false;
        self.blend = None;
        self.host_blend_set = false;
        self.stencil = None;
        self.host_stencil_set = false;
        self.depth_bounds = None;
        self.host_depth_bounds_set = false;
        self.window = None;
        self.batch = None;
        #[cfg(feature = "diagnostics")]
        self.user.clear();
        self.ambient_tables.clear();
        self.host_pipeline = 0;
        self.host_roots = [0; 2];
        self.host_heaps = [0; 2];
        self.host_heaps_set = false;
        self.heap_memo = Default::default();
        self.fresh_tables.trim();
        self.table_records.trim();
        self.root_srv_slots.trim();
        self.root_uav_slots.trim();
        self.root_views.trim();
        self.root_tails.trim();
        self.tables_gone = false;
        self.recording = 0;
        self.rebinds = [0; 2];
        self.hud_radar_group = 0;
        if crate::tablefill::active() {
            self.tablefill.reset();
        }
    }

    /// From the port source (`State::clear`, for its spare states of lists that have
    /// run): as dropping the state and taking `State::default()`; the drop
    /// gives the dynamic slots and shared tables back first. (the port source kept the
    /// containers' capacity; Darner's state does not keep a pool of them.)
    pub(crate) fn clear(&mut self) {
        drop(std::mem::take(self));
    }

    /// From the port source: the list handed `[at, at + len)` out to the title
    /// (`list.rs`, `allocate_upload`). The port source showed root views inside such
    /// blocks from the list's upload memory; Darner reads those blocks as it
    /// reads any title memory (`list.rs`'s own handling of
    /// `allocate_upload`), so nothing is kept here.
    #[allow(dead_code)]
    pub(crate) fn upload_block(&mut self, at: u64, len: u64) {
        let _ = (at, len);
    }

    /// From the port source: the title's quad sample mask (slot 142, vt+0x470). Darner
    /// draws it through the masked pixel shaders ([`Self::set_sample_mask`]);
    /// The port source's diagnostics counts are kept.
    #[allow(dead_code)]
    pub(crate) fn set_quad_mask(&mut self, mask: u64) {
        self.set_sample_mask(mask);
        #[cfg(feature = "diagnostics")]
        {
            quad_count(QuadN::Set, 1);
            if mask != u64::MAX {
                quad_count(QuadN::SetOther, 1);
            }
            quad_value_seen(mask);
        }
    }

    /// From the port source: work of the layer's recorded on the host list set its own
    /// compute root signature and pipeline (`crate::rt`): the next dispatch
    /// sets the title's again.
    pub(crate) fn host_compute_lost(&mut self) {
        self.host_pipeline = 0;
        self.host_roots[1] = 0;
        self.root_args.clear_compute();
    }

    /// From the port source: something not of ours recorded into `list` and left it in
    /// a state of its own (NGX, `crate::dlss`; `crate::fsr`,
    /// `crate::sharpen`): as after a cut ([`Self::replay`]), the next draw or
    /// dispatch sets the heaps, root signatures and pipeline, and the
    /// fixed-function state the title set is set again.
    pub(crate) fn after_foreign(&mut self, list: &HostList) {
        self.replay(list);
    }

    /// From the port source: a title draw on `list`, recorded on the host if `ran`. The
    /// title's occlusion queries open there are told when it was not
    /// (Darner's way, `HostList::taint_queries`, as its own draws do).
    #[allow(dead_code)]
    pub(crate) fn queried(&self, list: &HostList, ran: bool) {
        if !ran {
            list.taint_queries();
        }
    }

    /// Clears guest and cached host bindings within a recording, retaining
    /// resources and descriptor-table allocations needed by previously
    /// recorded commands.
    pub(crate) fn clear_state(&mut self, pipeline: This) {
        self.recorded.forget();
        self.pipeline = pipeline as usize;
        self.sample_mask = None;
        self.heaps = [0; 2];
        self.graphics.clear();
        self.compute.clear();
        self.vertex = Default::default();
        self.index = IndexView::default();
        self.targets.clear();
        self.depth = 0;
        self.depth_state = 0;
        self.targets_synced = false;
        self.last_depth_state = 0;
        self.topology = 0;
        self.topology_set = false;
        self.host_topology = None;
        self.host_targets = None;
        self.target_bounds = None;
        self.viewports.clear();
        self.host_viewports_set = false;
        self.scissors.clear();
        self.host_scissors.clear();
        self.host_scissors_set = false;
        self.blend = None;
        self.host_blend_set = false;
        self.stencil = None;
        self.host_stencil_set = false;
        self.depth_bounds = None;
        self.host_depth_bounds_set = false;
        self.window = None;
        self.batch = None;
        #[cfg(feature = "diagnostics")]
        self.user.clear();
        self.ambient_tables.clear();
        self.host_pipeline = 0;
        self.host_roots = [0; 2];
        self.host_heaps = [0; 2];
        self.host_heaps_set = false;
        self.hud_radar_group = 0;
        self.heap_memo = Default::default();
    }

    /// The title's topology; console-only ones become host lists (see
    /// [`crate::primitive`]).
    pub(crate) fn set_topology(&mut self, list: &HostList, topology: u32) {
        self.follow_host_list(list);
        self.rested(list);
        self.topology = topology;
        self.topology_set = true;
        let host = match topology {
            RECTANGLES => 4,
            TRIANGLE_FAN | LINE_LOOP | QUADS | QUAD_STRIP => {
                once!(topology, "console topology drawn as a triangle list");
                4
            }
            t => t,
        };
        if self.host_topology == Some(host) {
            return;
        }
        self.host_topology = Some(host);
        // SAFETY: an open list.
        unsafe {
            list.list
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY(host as i32))
        };
    }

    /// `OMSetSampleMaskX(mask)`: the mask later draws are made under
    /// ([`State::pixel_mask`]).
    pub(crate) fn set_sample_mask(&mut self, mask: u64) {
        self.sample_mask = (mask != u64::MAX).then_some(mask);
    }

    /// The pixels of each 2x2 quad the sample mask keeps, as the masked
    /// pixel shaders read them (`darner_shader::emit::USER_PIXEL_MASK`):
    /// bit `i` is sample 0 of pixel `i` (16 mask bits a pixel). `None` when
    /// it keeps all four.
    fn pixel_mask(&self) -> Option<u32> {
        let mask = self.sample_mask?;
        let pixels = (0..4).fold(0, |m, i| m | (((mask >> (16 * i)) & 1) as u32) << i);
        (pixels != 0xf).then_some(pixels)
    }

    /// The rest pipeline was bound on `list` since this state last bound
    /// (`crate::mesh_rest`): what it replaced is set again by the next bind.
    fn rested(&mut self, list: &HostList) {
        let rests = list.rests();
        if self.host_rests == rests {
            return;
        }
        self.host_rests = rests;
        self.host_pipeline = 0;
        self.host_roots[0] = 0;
        if crate::mesh_rest::mode() == crate::mesh_rest::Mode::Draw {
            self.host_topology = None;
            if self.topology_set {
                self.set_topology(list, self.topology);
            }
        }
    }

    pub(crate) fn set_pipeline(&mut self, pipeline: This) {
        self.rebound(OTHERS, self.pipeline != pipeline as usize);
        self.pipeline = pipeline as usize;
    }

    pub(crate) fn set_heaps(&mut self, heaps: &[This]) {
        let was = std::mem::take(&mut self.heaps);
        self.heap_memo = Default::default();
        for &h in heaps {
            if !h.is_null() {
                let samplers = crate::descriptor::heap(h).samplers();
                self.heaps[usize::from(samplers)] = h as usize;
            }
        }
        self.rebound(OTHERS, was != self.heaps);
    }

    /// The title changed (`changed`) what the next draw or dispatch binds:
    /// root constants ([`CONSTANTS`]) or the rest ([`OTHERS`]).
    fn rebound(&mut self, what: usize, changed: bool) {
        self.rebinds[what] += u64::from(changed);
    }

    /// The times the title changed what the next draw or dispatch binds:
    /// root constants, and the rest (pipeline, heaps, tables, root views,
    /// vertex and index buffers). Setting what is set changes nothing
    /// ([`crate::indirect::merge`]).
    pub(crate) fn rebinds(&self) -> [u64; 2] {
        self.rebinds
    }

    #[cfg(test)]
    pub(crate) fn host_roots(&self) -> [usize; 2] {
        self.host_roots
    }

    fn roots(&mut self, compute: bool) -> &mut Vec<Root> {
        if compute {
            &mut self.compute
        } else {
            &mut self.graphics
        }
    }

    pub(crate) fn set_table(&mut self, compute: bool, slot: u32, handle: u64) {
        // (`DARNER_TABLEFILL`: the slot may carry the tag of a fill.)
        let (slot, filled) = if crate::tablefill::active() {
            let (slot, filled) = crate::tablefill::untag(slot, handle);
            self.tablefill.bound(compute, slot, handle, filled);
            (slot, filled)
        } else {
            (slot, false)
        };
        if crate::transient_census::on() {
            crate::transient_census::table_bound(handle, filled);
        }
        let changed = set(self.roots(compute), slot, Root::Table(handle));
        self.rebound(OTHERS, changed);
    }

    pub(crate) fn set_view(&mut self, compute: bool, slot: u32, address: u64) {
        let changed = set(self.roots(compute), slot, Root::View(address));
        self.rebound(OTHERS, changed);
    }

    pub(crate) fn set_constants(&mut self, compute: bool, slot: u32, values: &[u32], offset: u32) {
        let roots = self.roots(compute);
        let s = slot as usize;
        let mut changed = false;
        if !matches!(roots.get(s), Some(Root::Constants(_))) {
            changed = set(roots, slot, Root::Constants(Vec::new()));
        }
        if let Root::Constants(c) = &mut roots[s] {
            let end = offset as usize + values.len();
            if c.len() < end {
                c.resize(end, 0);
                changed = true;
            }
            changed |= c[offset as usize..end] != *values;
            c[offset as usize..end].copy_from_slice(values);
        }
        self.rebound(CONSTANTS, changed);
    }

    pub(crate) fn set_vertex_buffers(&mut self, start: u32, views: &[VertexView]) {
        let mut changed = false;
        for (i, v) in views.iter().enumerate() {
            if let Some(slot) = self.vertex.get_mut(start as usize + i) {
                changed |= *slot != *v;
                *slot = *v;
            }
        }
        if changed {
            self.recorded.vertex_set();
        }
        self.rebound(OTHERS, changed);
    }

    pub(crate) fn clear_vertex_buffers(&mut self, start: u32, count: u32) {
        let mut changed = false;
        for slot in self.vertex.iter_mut().skip(start as usize).take(count as usize) {
            changed |= *slot != VertexView::default();
            *slot = VertexView::default();
        }
        if changed {
            self.recorded.vertex_set();
        }
        self.rebound(OTHERS, changed);
    }

    pub(crate) fn set_index_buffer(&mut self, view: Option<&IndexView>) {
        let index = view.copied().unwrap_or_default();
        if self.index != index {
            self.recorded.index_set();
        }
        self.rebound(OTHERS, self.index != index);
        self.index = index;
    }

    /// Render targets and depth, set on the host list at once, unless it has
    /// the same ones already: the title sets the same targets again and
    /// again, each time a host view per target and a call of the driver
    /// (25,662 times in a frame of another fork). `DARNER_BIND_CACHE=0`
    /// sets them every time.
    pub(crate) fn set_targets(&mut self, list: &HostList, handles: &[u64], depth: u64) {
        let Some(host) = crate::host::host() else {
            return;
        };
        self.recorded.targets_set();
        self.targets_synced = false;
        self.last_depth_state = 0;
        self.targets.clear();
        let mut views = Few::<_, 8>::default();
        let mut keys = Few::<_, 8>::default();
        for &h in handles {
            let Some(record) = crate::descriptor::rtv_record(h) else {
                once!(
                    handle = format_args!("{h:#x}"),
                    "render target without a recorded view"
                );
                continue;
            };
            let Some(texture) = crate::resource::host_resource(record.resource) else {
                // A typed null view (or a target without a host copy) still
                // takes its slot: left out, the next live target would move
                // into it and the pixel shader's outputs reach the wrong
                // targets.
                // shortcut: a view without a description or a format has no
                // null view to stand for it and is left out, as before.
                let null = record
                    .desc()
                    .filter(|d| d.Format.0 != 0 && d.ViewDimension.0 != 0);
                if let Some(desc) = null {
                    views.push((None, Some(desc)));
                    keys.push((0, record.key()));
                }
                continue;
            };
            self.targets.push(record.resource as usize);
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(record.resource);
            views.push((Some(texture), record.desc()));
            keys.push((texture.as_raw() as usize, record.key()));
        }
        self.depth = 0;
        self.depth_state = DEPTH_WRITE;
        let dsv = crate::descriptor::dsv_record(depth).and_then(|record| {
            let texture = crate::resource::host_resource(record.resource)?;
            let desc = record.depth_desc();
            self.depth = record.resource as usize;
            self.depth_state = depth_state(texture, desc.as_ref());
            if crate::resource::depth_and_unordered(record.resource) {
                crate::resource::DEPTH_UNORDERED[1].fetch_add(1, Ordering::Relaxed);
            }
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(record.resource);
            Some((texture, record.key(), desc))
        });
        let depth_key = dsv.as_ref().map(|&(texture, key, _)| (texture.as_raw() as usize, key));
        static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *CACHE.get_or_init(|| std::env::var("DARNER_BIND_CACHE").map_or(true, |v| v != "0"))
            && self.host_targets.as_ref().is_some_and(|bound| {
                bound.keys.0.as_slice() == &*keys && bound.keys.1 == depth_key
            })
        {
            return;
        }
        let mut bounds: Option<(i32, i32)> = None;
        let mut fold_bounds = |(w, h): (i32, i32)| {
            bounds = Some(match bounds {
                Some((bw, bh)) => (bw.min(w), bh.min(h)),
                None => (w, h),
            });
        };
        for &(texture, ref desc) in views.iter() {
            if let Some(t) = texture
                && let Some(b) = rtv_bounds(t, desc.as_ref())
            {
                fold_bounds(b);
            }
        }
        if let Some((texture, _, desc)) = &dsv {
            fold_bounds(dsv_bounds(texture, desc.as_ref()));
        }
        let bounds_changed = self.target_bounds != bounds;
        self.target_bounds = bounds;
        let bound = BoundTargets {
            keys: (keys.to_vec(), depth_key),
            colour: views.iter().map(|&(texture, desc)| (texture.cloned(), desc)).collect(),
            depth: dsv.map(|(texture, _, desc)| (texture.clone(), desc)),
        };
        bound.restore(list, host);
        self.host_targets = Some(bound);
        self.follow_host_list(list);
        if bounds_changed {
            self.sync_scissors(list, false);
        }
    }

    /// Viewports, scissors, the blend factor and the stencil reference: set
    /// on the host list at once, and kept for [`State::replay`].
    pub(crate) fn set_viewports(&mut self, list: &HostList, viewports: &[D3D12_VIEWPORT]) {
        self.follow_host_list(list);
        #[cfg(feature = "diagnostics")]
        if let Some(v) = viewports.first() {
            crate::host::spans::viewport(v.Width as u32, v.Height as u32);
        }
        if self.host_viewports_set && viewports_eq(&self.viewports, viewports) {
            return;
        }
        self.viewports.clear();
        self.viewports.extend_from_slice(viewports);
        self.host_viewports_set = true;
        crate::draw::viewports(list, viewports);
    }

    pub(crate) fn set_scissors(&mut self, list: &HostList, rects: &[RECT]) {
        self.follow_host_list(list);
        self.scissors.clear();
        self.scissors.extend_from_slice(rects);
        if rects.is_empty() {
            if self.host_scissors_set && self.host_scissors.is_empty() {
                return;
            }
            self.host_scissors.clear();
            self.host_scissors_set = true;
            crate::draw::scissors(list, rects);
            return;
        }
        self.sync_scissors(list, false);
    }

    /// Sends `self.scissors` to `list`, clamped to `self.target_bounds` when a
    /// render target or depth buffer is bound so viewport/scissor render area
    /// never exceeds the bound target (`D3D12_MESSAGE_ID_DRAW_POTENTIALLY_OUTSIDE_OF_VALID_RENDER_AREA`).
    fn sync_scissors(&mut self, list: &HostList, force: bool) {
        if self.scissors.is_empty() {
            return;
        }
        let full = RECT {
            left: 0,
            top: 0,
            right: 16384,
            bottom: 16384,
        };
        let mut clamped: Few<RECT, 16> = Few::default();
        for &r in &self.scissors {
            let base = if scissor_test() { full } else { r };
            clamped.push(clamp_scissor(base, self.target_bounds));
        }
        if force || !self.host_scissors_set || self.host_scissors.as_slice() != &*clamped {
            self.host_scissors.clear();
            self.host_scissors.extend_from_slice(&clamped);
            self.host_scissors_set = true;
            crate::draw::scissors(list, &clamped);
        }
    }

    pub(crate) fn set_blend_factor(&mut self, list: &HostList, factor: Option<&[f32; 4]>) {
        self.follow_host_list(list);
        let next = factor.copied();
        let same = match (self.blend, next) {
            (Some(a), Some(b)) => f32_array_eq(&a, &b),
            (None, None) => true,
            _ => false,
        };
        if self.host_blend_set && same {
            return;
        }
        self.blend = next;
        self.host_blend_set = true;
        crate::draw::blend_factor(list, factor);
    }

    pub(crate) fn set_stencil_ref(&mut self, list: &HostList, reference: u32) {
        self.follow_host_list(list);
        if self.host_stencil_set && self.stencil == Some(reference) {
            return;
        }
        self.stencil = Some(reference);
        self.host_stencil_set = true;
        crate::draw::stencil_ref(list, reference);
    }

    pub(crate) fn set_depth_bounds(&mut self, list: &HostList, min: f32, max: f32) {
        self.follow_host_list(list);
        if self.host_depth_bounds_set && self.depth_bounds.is_some_and(|b| f32_array_eq(&b, &[min, max])) {
            return;
        }
        self.depth_bounds = Some([min, max]);
        self.host_depth_bounds_set = true;
        crate::draw::depth_bounds(list, min, max);
    }

    /// Restore guest bindings after a list cut or an internal depth pass.
    /// The next draw or dispatch sets its pipeline, heaps and root arguments.
    pub(crate) fn replay(&mut self, list: &HostList) {
        self.recorded.forget();
        self.host_list = (std::ptr::from_ref(list) as usize, list.epoch());
        self.targets_synced = false;
        self.last_depth_state = 0;
        self.host_pipeline = 0;
        self.host_roots = [0; 2];
        self.root_args.clear();
        self.host_heaps = [0; 2];
        self.host_heaps_set = false;
        self.host_topology = None;
        self.host_viewports_set = false;
        self.host_scissors_set = false;
        self.host_blend_set = false;
        self.host_stencil_set = false;
        self.host_depth_bounds_set = false;
        if self.topology_set {
            self.set_topology(list, self.topology);
        }
        self.host_scissors.clear();
        if let (Some(targets), Some(host)) = (&self.host_targets, crate::host::host()) {
            targets.restore(list, host);
        }
        if !self.viewports.is_empty() {
            crate::draw::viewports(list, &self.viewports);
            self.host_viewports_set = true;
        }
        if !self.scissors.is_empty() && self.host_scissors.is_empty() {
            self.sync_scissors(list, true);
        }
        if let Some(factor) = self.blend {
            crate::draw::blend_factor(list, Some(&factor));
            self.host_blend_set = true;
        }
        if let Some(reference) = self.stencil {
            crate::draw::stencil_ref(list, reference);
            self.host_stencil_set = true;
        }
        if let Some([min, max]) = self.depth_bounds {
            crate::draw::depth_bounds(list, min, max);
            self.host_depth_bounds_set = true;
        }
    }

    /// The user-data value of a root argument, as translated shaders read
    /// it: a table's byte offset in its heap, a constant's value.
    fn user_value(&self, compute: bool, slot: u8, root: RootType, dword: u32) -> u32 {
        match (self.roots_ref(compute).get(usize::from(slot)), root) {
            (Some(Root::Table(handle)), RootType::Table) => match self.heap_of(*handle) {
                Some(heap) => (handle - heap.start) as u32,
                None => {
                    once!(
                        handle = format_args!("{handle:#x}"),
                        "descriptor table outside the bound heaps"
                    );
                    0
                }
            },
            (Some(Root::Constants(c)), RootType::Constants) => {
                c.get(dword as usize).copied().unwrap_or(0)
            }
            // The host's own ([`Self::host_word`]): no root argument.
            (_, RootType::Other(_)) => 0,
            _ => {
                once!(
                    slot,
                    ?root,
                    "a shader reads a root argument the title did not set"
                );
                0
            }
        }
    }

    /// A user-data dword the host computes for a translated shader
    /// (`darner_shader::emit::USER_MEMORY_BASE`, `USER_VIEW_ADDRESS`).
    fn host_word(
        &self,
        compute: bool,
        kind: u32,
        slot: u8,
        dword: u32,
        memory: Option<&crate::memory::Ready>,
    ) -> u32 {
        use darner_shader::emit::{USER_MEMORY_BASE, USER_ROOT_ADDRESS, USER_VIEW_BIAS};
        if kind == USER_MEMORY_BASE {
            return memory.map_or(0, |m| m.base);
        }
        if kind == darner_shader::emit::USER_PIXEL_MASK {
            return self.pixel_mask().unwrap_or(0xf);
        }
        // All of every group, unless the dispatch says otherwise.
        if kind == darner_shader::emit::USER_DISPATCH_THREADS_X {
            return 0;
        }
        // `DARNER_HW_RT_POSITIONS=1`: the pool of hit-triangle positions'
        // bytes, 0 without it (the program then reads neither the pool nor
        // the instance arrays, left unbound below).
        #[cfg(windows)]
        if kind == darner_shader::emit::USER_HIT_POSITIONS {
            return crate::hwrt::hit_positions_bytes();
        }
        // `DARNER_TABLE_BUFFERS=shader`: the table's title index as its bind
        // passed it (`table_binds`); not known, every table view is read as
        // before.
        if kind == darner_shader::emit::USER_TABLE_INDEX {
            return match self.roots_ref(compute).get(usize::from(slot)) {
                Some(&Root::Table(table)) => self
                    .table_index
                    .iter()
                    .find(|&&(c, s, t, _)| c == compute && s == slot && t == table)
                    .map_or(u32::MAX, |&(.., index)| index),
                _ => u32::MAX,
            };
        }
        if kind == USER_ROOT_ADDRESS || kind == USER_ROOT_ADDRESS + 1 {
            return match self.roots_ref(compute).get(usize::from(slot)) {
                Some(&Root::View(address)) if kind == USER_ROOT_ADDRESS => address as u32,
                Some(&Root::View(address)) => (address >> 32) as u32,
                _ => 0,
            };
        }
        if kind == USER_VIEW_BIAS {
            // The view begins on 16 bytes of the copy the address finds
            // (`root_uav`, `root_srv_table`).
            // shortcut: found again here, not taken from the list's slot.
            return match self.roots_ref(compute).get(usize::from(slot)) {
                Some(&Root::View(address)) => crate::shadow::find(address, 1).map_or(0, |s| {
                    // SAFETY: a live buffer.
                    let base = unsafe { s.buffer.GetGPUVirtualAddress() };
                    ((s.gpu(address) - base) & 15) as u32
                }),
                _ => 0,
            };
        }
        if kind.wrapping_sub(darner_shader::emit::sites::USER_RTAS) < u32::from(darner_shader::emit::sites::RTAS_VIEWS) {
            // The structure view a site's ray query traces, which `bind` binds at
            // `t<SLOT_RTAS + k>`; the shader does not read the dword.
            return 0;
        }
        if kind != USER_VIEW_ADDRESS && kind != USER_VIEW_ADDRESS + 1 {
            once!(kind, "a shader reads a host value this build does not know");
            return 0;
        }
        let address = self.view_address_for_shader(compute, slot, dword);
        (address >> (32 * (kind - USER_VIEW_ADDRESS))) as u32
    }

    fn view_address_for_shader(&self, compute: bool, slot: u8, dword: u32) -> u64 {
        let address = self.view_address(compute, slot, dword);
        if address == 0 {
            // The first few say what lies there instead.
            static SAID: AtomicU64 = AtomicU64::new(0);
            if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
                let view = match self.roots_ref(compute).get(usize::from(slot)) {
                    Some(&Root::Table(table)) => crate::descriptor::view(table + u64::from(dword) * 4),
                    _ => None,
                };
                tracing::warn!(slot, dword, ?view, "a shader takes the address of a buffer view that is not there: it reads 0");
            }
        }
        address
    }

    /// The title address the view at dword `dword` of the table in root
    /// slot `slot` starts at, 0 without one.
    fn view_address(&self, compute: bool, slot: u8, dword: u32) -> u64 {
        match self.roots_ref(compute).get(usize::from(slot)) {
            Some(&Root::Table(table)) => crate::descriptor::view(table + u64::from(dword) * 4)
                .and_then(|view| crate::descriptor::host::view_address(&view))
                .unwrap_or(0),
            _ => 0,
        }
    }

    /// For a shader that reads title memory by address
    /// ([`crate::memory`]): its directory, fault notes and view slots,
    /// with the pages made ready of the root views the list has set and of
    /// the views whose addresses it takes (`t`: the ray-tracing structures
    /// it walks).
    fn memory_ready(
        &mut self,
        list: &HostList,
        t: &crate::pipeline::Translated,
        compute: bool,
        use_: crate::memory::Use,
        view_addresses: &ViewAddresses,
    ) -> Option<crate::memory::Ready> {
        let heap = match self.heaps[0] {
            0 => None,
            h => crate::descriptor::heap(h as This).host(),
        }?;
        self.scratch_addresses.clear();
        self.scratch_written.clear();
        self.scratch_constants.clear();
        {
            let roots = if compute { &self.compute } else { &self.graphics };
            // (What it may write: its root views of unordered access.)
            for u in t
                .used
                .iter()
                .filter(|u| u.kind == ResourceType::Uav && u.root == RootType::Descriptor)
            {
                if let Some(&Root::View(address)) = roots.get(usize::from(u.slot)) {
                    self.scratch_written.push(address);
                }
            }
            for root in roots {
                match root {
                    // (Of a program that only walks structures, the structures'
                    // views below: its root views are constants and tables.)
                    Root::View(address) if use_ != crate::memory::Use::Reads => self.scratch_addresses.push(*address),
                    Root::Constants(values) => self.scratch_constants.extend_from_slice(values),
                    _ => {}
                }
            }
        }
        self.scratch_addresses.extend(view_addresses.iter().map(|&(_, address)| address));
        crate::memory::ready(
            list,
            heap,
            &self.scratch_addresses,
            &self.scratch_written,
            &self.scratch_constants,
            use_,
            t.threads,
        )
    }

    /// The bound heap holding `handle`.
    fn heap_of(&self, handle: u64) -> Option<&'static crate::descriptor::Heap> {
        self.heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| h.index(handle).is_some())
    }

    /// The draw that makes a mirror view's material mask reads the view's
    /// colour: the 2D texture of 8 bits a channel among its tables' views.
    fn mirror_colour(&self, p: &HostPipeline) {
        for stage in &p.stages {
            let t = stage.translated();
            for u in t.used.iter().filter(|u| u.kind == ResourceType::Srv && u.root == RootType::Table) {
                let Some(Root::Table(table)) = self.roots_ref(false).get(usize::from(u.slot)) else {
                    continue;
                };
                let Some(view) = crate::descriptor::view(table + u64::from(u.table_offset_dwords) * 4) else {
                    continue;
                };
                let view = crate::descriptor::host::placed_texture(&view).unwrap_or(view);
                let View::Shader(resource, _) = view else {
                    continue;
                };
                let Some(texture) = crate::resource::host_resource(resource as This) else {
                    continue;
                };
                // SAFETY: a live resource.
                let d = unsafe { texture.GetDesc() };
                if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D && matches!(d.Format.0, 27..=29) {
                    crate::mirror::note_colour(resource);
                    return;
                }
            }
        }
    }

    /// Before the sky is drawn into a mirror view's lit image (this draw's
    /// first target): the light around, added there within the draw's
    /// scissor. True if the pass was recorded (it leaves its own state on
    /// the host list).
    fn mirror_light(&self, list: &HostList) -> bool {
        const RENDER_TARGET: u32 = 0x4;
        let (Some(&lit), Some(colour)) = (self.targets.first(), crate::mirror::colour()) else {
            return false;
        };
        if crate::mirror::level() == 0.0 || colour == lit {
            return false;
        }
        let rect = match (self.scissors.first(), self.viewports.first()) {
            (Some(rect), _) => *rect,
            (None, Some(v)) => RECT {
                left: v.TopLeftX as i32,
                top: v.TopLeftY as i32,
                right: (v.TopLeftX + v.Width) as i32,
                bottom: (v.TopLeftY + v.Height) as i32,
            },
            (None, None) => return false,
        };
        // The view's colour is read here, after the title's lighting, where
        // the title does not read it: mode 2 reads it only if this list
        // shows it still holds its tiles (the mask's draw or the lighting
        // used it in this list, nothing on its pages since), else the
        // light is held back for the frame (counted).
        if !list.layer_may_read(colour as This, crate::alias_rt::Site::MirrorLight) {
            return false;
        }
        // (The layer's own pass, `crate::alias_rt::Via::Layer`.)
        crate::alias_rt::layer(crate::alias_rt::Site::MirrorLight, || {
            crate::list::ensure_state(list, lit as This, RENDER_TARGET);
            // Both shader read states (0xC0), not pixel-only (0x80): graphics
            // root descriptor tables are DATA_STATIC_WHILE_SET_AT_EXECUTE across
            // all stages, so leaving `colour` in 0x80 tripped D3D12 debug layer
            // message 538 on later draws that bound it.
            crate::list::ensure_state(list, colour as This, SHADER_RESOURCE);
        });
        crate::mirror::light(list, lit as This, colour as This, rect)
    }

    /// Brings the host list up to date for a draw; false if the draw cannot
    /// run on the host.
    fn prepare(&mut self, list: &HostList, indexed: bool) -> bool {
        self.prepare_for(list, indexed, false)
    }

    /// As [`State::prepare`], for draws (`mesh` false) or mesh dispatches.
    fn prepare_for(&mut self, list: &HostList, indexed: bool, mesh: bool) -> bool {
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            return false;
        }
        // Under a sample mask: the pipeline whose pixel shader discards the
        // pixels it leaves out, once made (the plain one meanwhile).
        // (`DARNER_SAMPLE_MASK=0`: the plain one always, as before #1407.)
        let masked = self
            .pixel_mask()
            .filter(|_| sample_mask_on())
            .and_then(|_| crate::pipeline::host_pipeline_masked(self.pipeline as This));
        let Some(p) = masked.or_else(|| crate::pipeline::host_pipeline(self.pipeline as This)) else {
            return false;
        };
        // The tracking of what the host list already has (`host_roots` and the
        // rest) is valid for one recording of one host list: another list, or
        // the same list after a reset began a new recording, has none of it
        // bound, so the tracking is cleared when either changed. Without
        // this, a pipeline whose root signature the previous recording bound
        // skipped `Set*RootSignature` on the new recording, whose draws the
        // driver refused at `Close` (0x80070057).
        self.follow_host_list(list);
        if p.compute || p.mesh != mesh {
            once!(mesh, "a draw or mesh dispatch with another kind of pipeline");
            return false;
        }
        if p.rects && self.topology != RECTANGLES {
            // Its geometry stage would turn each triangle into a rectangle.
            once!("a rectangle pipeline drawn with another topology");
        }
        // A mirror's view (`crate::mirror`): the draw that makes its material
        // mask names the image of its surfaces' colour; right before the sky
        // is drawn into its lit image the light around is added there (the
        // view's own lighting has the sun's alone without the title's rays).
        if let Some(part) = p.stages.iter().find_map(|s| s.shader.mirror) {
            match part {
                crate::mirror::Part::Mask => self.mirror_colour(p),
                crate::mirror::Part::Sky => {
                    if self.mirror_light(list) {
                        self.replay(list);
                    }
                }
            }
        }
        if !self.bind(list, p, false) {
            return false;
        }
        crate::hwrt::census::used(p);
        let l = &list.list;
        // (`DARNER_PORTED_CORE_RECORD`, the port source's way: recorded where
        // they changed, and nothing below.)
        let ported = crate::ported_core_record::inputs();
        if ported {
            let (vertex, index) = (&self.vertex, self.index);
            let vertex = |slot: usize| (vertex[slot].address, vertex[slot].size, vertex[slot].stride);
            if !self.recorded.input_buffers(list, vertex, (index.address, index.size, index.format), p.slots, indexed) {
                return false;
            }
        }
        let slots = if ported { 0 } else { p.slots };
        // Vertex buffers the input layout reads.
        let mut views = [D3D12_VERTEX_BUFFER_VIEW::default(); 32];
        let mut count = 0;
        for (slot, (view, &v)) in views.iter_mut().zip(&self.vertex).enumerate() {
            if slots & 1 << slot == 0 {
                continue;
            }
            count = slot + 1;
            if v.address == 0 || v.size == 0 {
                continue;
            }
            if ref_stats() {
                note_ref(REF_VERTEX, v.address, u64::from(v.size), false);
            }
            let Some(shadow) = crate::shadow::found_any(v.address, u64::from(v.size)) else {
                continue;
            };
            let _naming = crate::winused::naming(crate::winused::Namer::Vertex);
            shadow.refresh(list, v.address, u64::from(v.size));
            *view = D3D12_VERTEX_BUFFER_VIEW {
                BufferLocation: shadow.gpu(v.address),
                SizeInBytes: v.size.min(u32::try_from(shadow.left(v.address)).unwrap_or(u32::MAX)),
                StrideInBytes: v.stride,
            };
        }
        // SAFETY: an open list; the views name live host buffers.
        unsafe {
            if count > 0 {
                l.IASetVertexBuffers(0, Some(&views[..count]));
            }
        }
        if indexed && !ported {
            let v = self.index;
            if ref_stats() {
                note_ref(REF_INDEX, v.address, u64::from(v.size), false);
            }
            let Some(shadow) = crate::shadow::found_any(v.address, u64::from(v.size)) else {
                return false;
            };
            let _naming = crate::winused::naming(crate::winused::Namer::Vertex);
            shadow.refresh(list, v.address, u64::from(v.size));
            let view = D3D12_INDEX_BUFFER_VIEW {
                BufferLocation: shadow.gpu(v.address),
                SizeInBytes: v.size.min(u32::try_from(shadow.left(v.address)).unwrap_or(u32::MAX)),
                Format: DXGI_FORMAT(v.format as i32),
            };
            // SAFETY: an open list; the view names a live host buffer.
            unsafe { l.IASetIndexBuffer(Some(&view)) };
        }
        const RENDER_TARGET: u32 = 0x4;
        if !self.targets_synced {
            for &t in &self.targets {
                list.target_written(t as This);
                crate::alias_rt::via(crate::alias_rt::Via::Bind, || {
                    crate::list::ensure_state(list, t as This, RENDER_TARGET);
                });
                crate::readwatch::written(t as This, crate::readwatch::TARGET);
            }
            self.targets_synced = true;
        }
        // (`DARNER_PORTED_CORE_RECORD`, the port source's way: not noted again
        // while the list has the depth target as the last note left it.)
        let tested = TESTED_DEPTH.get();
        if self.depth != 0 && !self.recorded.depth_stands(list, self.depth, self.depth_state, tested) {
            // A depth texture shaders also write: what they wrote, first.
            let trigger = if self.depth_state == DEPTH_READ {
                crate::twintrace::Trigger::DepthBindTestOnly
            } else {
                crate::twintrace::Trigger::DepthBind
            };
            // (`DARNER_TWIN_TEST_ONLY`: a bind that cannot write depth or
            // stencil, by its view or the pipeline's state, is a read.)
            let write = !twin_test_only()
                || bind_writes_depth(self.depth_state == DEPTH_READ, crate::pipeline::may_write_depth(self.pipeline as This));
            if list.twin_use(self.depth as This, false, write, trigger) && !write {
                crate::resource::TWINS[4].fetch_add(1, Ordering::Relaxed);
            }
            // A view that writes neither plane keeps the texture readable:
            // the depth read state, together with the shader read states
            // if this draw's shaders read the same texture (the write state
            // put it out of the state those views need, and a move to it
            // and back for every such draw).
            let state = if self.depth_state == DEPTH_READ {
                let (tested, read) = TESTED_DEPTH.get();
                if read && tested == self.depth {
                    DEPTH_READ | SHADER_RESOURCE
                } else {
                    DEPTH_READ
                }
            } else {
                DEPTH_WRITE
            };
            // Always ask `ensure_state` rather than gating on `last_depth_state`:
            // a compute dispatch, copy, or other pass on the same list can move
            // `self.depth` to `SHADER_RESOURCE` (0xC0) without clearing
            // `last_depth_state`, which left draws missing `DEPTH_READ` (D3D12
            // debug layer message 538). `HostList::transition` is a no-op when
            // the list's tracked state already matches.
            if state == DEPTH_WRITE && state != self.last_depth_state {
                crate::readwatch::written(self.depth as This, crate::readwatch::DEPTH);
            }
            // (The draw's depth: a write, or with a read-only view a read,
            // `crate::alias_rt::Via`.)
            crate::alias_rt::via(crate::alias_rt::Via::Bind, || {
                crate::list::ensure_state(list, self.depth as This, state);
            });
            self.last_depth_state = state;
            self.recorded.note_depth(list, self.depth, self.depth_state, tested);
        }
        true
    }

    /// Clears the tracking of what the host list has bound (`host_roots`,
    /// `host_pipeline`, `host_heaps`) when `list` is another host list, or the
    /// same one in a new recording (its epoch changed): that recording has
    /// none of it bound. Draws and mesh dispatches come through
    /// [`State::prepare_for`], dispatches straight to [`State::bind`]; both
    /// call this.
    fn follow_host_list(&mut self, list: &HostList) {
        let list_now = (std::ptr::from_ref(list) as usize, list.epoch());
        if self.host_list != list_now {
            self.host_list = list_now;
            self.host_pipeline = 0;
            self.host_roots = [0; 2];
            self.host_heaps = [0; 2];
            self.host_heaps_set = false;
            self.host_topology = None;
            self.host_viewports_set = false;
            self.host_scissors_set = false;
            self.host_blend_set = false;
            self.host_stencil_set = false;
            self.host_depth_bounds_set = false;
            self.scratch_addresses.clear();
            self.scratch_written.clear();
            self.scratch_constants.clear();
        }
    }

    /// A descriptor a shader reads through a table: its host slot made if
    /// it changed, constant data copied, textures made readable.
    /// What draws and dispatches share: heaps, our root signature, the
    /// pipeline, and per stage the user data, root views and the
    /// descriptors its tables hold.
    /// False if a required heap or root SRV is unavailable.
    pub(crate) fn bind(&mut self, list: &HostList, p: &HostPipeline, compute: bool) -> bool {
        // Dispatches come here without `prepare_for`: the same check, so a
        // dispatch first in a new recording sets its root signature, heaps
        // and pipeline instead of trusting the last recording's.
        self.follow_host_list(list);
        let _cause = crate::barstat::because(crate::barstat::Cause::Bind);
        // Whether the twins' unordered views this pipeline names count as
        // written, for every `readable` of this bind (`DARNER_TWIN_READ_UAV`).
        let _twin_uav = TwinUavWrites::set(twin_uav_writes(
            twin_read_uav(),
            p.stages.iter().map(|s| s.translated().writes),
        ));
        #[cfg(feature = "diagnostics")]
        let _face = crate::facewatch::binding(p);
        #[cfg(feature = "diagnostics")]
        let mut mark = crate::copystat::stage_mark();
        let l = &list.list;
        // The depth target a draw only tests, for the views of it that the
        // draw's shaders read (`readable`). Set before `early_textures` so an
        // early texture pass sees it too; a compute dispatch may move bound
        // targets or depth to shader/UAV states, so mark them for re-sync on
        // the next draw.
        let tested = if !compute && self.depth_state == DEPTH_READ {
            self.depth
        } else {
            if compute {
                self.targets_synced = false;
                self.last_depth_state = 0;
            }
            0
        };
        TESTED_DEPTH.set((tested, false));
        // `DARNER_ROOT_ARG_RANGE` (read once a bind: `DARNER_AB` may flip it).
        let constant_range = crate::root_args::range();
        if !compute && (crate::root_args::on() || constant_range) {
            crate::root_args::report();
        }
        // Textures picked by index, before anything asks for them.
        self.early_textures(list, p, compute);
        if crate::host::walls_trace() {
            self.walls_census(p, compute);
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("bind.early_textures", &mut mark);
        // A list without a view heap: one of the title's for the views the
        // host itself puts into heap slots.
        if self.heaps[0] == 0
            && p.stages.iter().any(|s| !s.root_uavs.is_empty() || !s.root_srvs.is_empty())
            && let Some(heap) = crate::descriptor::lent_heap()
        {
            once!("a dispatch without a view heap that needs one gets the title's");
            self.heaps[0] = heap;
        }
        // Heaps first: a root signature with directly indexed heaps must be
        // set after them, with both a view heap and a sampler heap bound.
        if !self.host_heaps_set || self.host_heaps != self.heaps {
            let mut view_heap: Option<ID3D12DescriptorHeap> = None;
            let mut sampler_heap: Option<ID3D12DescriptorHeap> = None;
            for &h in &self.heaps {
                if h == 0 {
                    continue;
                }
                let title_heap = crate::descriptor::heap(h as This);
                if let Some(host_heap) = title_heap.host() {
                    if title_heap.samplers() {
                        sampler_heap = Some(host_heap.heap.clone());
                    } else {
                        view_heap = Some(host_heap.heap.clone());
                    }
                }
            }
            if view_heap.is_none() {
                view_heap = crate::host::host().and_then(|h| h.fallback_view_heap().cloned());
            }
            if sampler_heap.is_none() {
                sampler_heap = crate::host::host().and_then(|h| h.fallback_sampler_heap().cloned());
            }
            let (Some(view), Some(sampler)) = (view_heap, sampler_heap) else {
                self.host_heaps_set = false;
                once!("descriptor heap unavailable; skipping draw or dispatch until both heaps can be bound");
                return false;
            };
            list.keep(&view);
            list.keep(&sampler);
            // SAFETY: an open list, with both shader-visible heaps ready.
            unsafe { l.SetDescriptorHeaps(&[Some(view), Some(sampler)]) };
            self.host_heaps = self.heaps;
            self.host_heaps_set = true;
            self.host_roots = [0; 2];
        }
        // A mesh pipeline is not left bound under a pipeline of another
        // kind (`crate::mesh_rest`); one the rest pipeline took the place of
        // is bound again, with its root signature (and the topology, which a
        // rest draw sets).
        if !p.mesh {
            list.leave_mesh();
        }
        self.rested(list);
        let root = p.root.as_raw() as usize;
        if self.host_roots[usize::from(compute)] != root {
            #[cfg(test)]
            {
                self.root_binds[usize::from(compute)] += 1;
            }
            // SAFETY: an open list and a live root signature.
            unsafe {
                // Every root argument of the bind point is undefined now.
                if compute {
                    l.SetComputeRootSignature(&p.root);
                    self.root_args.clear_compute();
                } else {
                    l.SetGraphicsRootSignature(&p.root);
                    self.root_args.clear_graphics();
                }
            }
            self.host_roots[usize::from(compute)] = root;
        }
        // By host object: a title pipeline released and another made at its
        // address is another host pipeline (the list keeps the old one).
        if self.host_pipeline != p.pso.as_raw() as usize {
            // SAFETY: an open list and a live pipeline.
            unsafe { l.SetPipelineState(&p.pso) };
            self.host_pipeline = p.pso.as_raw() as usize;
            if p.mesh {
                list.mesh_bound();
            }
            // The title may release the pipeline before it submits the list.
            list.bind_pipeline(&p.name, &p.pso, &p.root);
        }
        // The card meter's count of the pipeline's draws and dispatches
        // (`DARNER_CARD_METER_PIPELINES=1`).
        list.metered_command();
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("bind.heaps_root_pso", &mut mark);
        for stage in &p.stages {
            let t = stage.translated();
            STORES.set(t.stores);
            CARD_TABLE.set(crate::host::card_copy::shader(&stage.shader.hash));
            if t.stores && crate::picked::on() && crate::picked::picks(&stage.shader, &t.picks) {
                crate::picked::runs_in(list);
            }
            let made = self.tables(list, &t.tables, compute, &p.stages);
            STORES.set(true);
            CARD_TABLE.set(false);
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("bind.tables", &mut mark);
            if made.iter().any(|m| m.1 == u32::MAX) {
                TABLE_SLOT_DROPS.fetch_add(1, Ordering::Relaxed);
                once!("a draw whose descriptor table found no free slots is dropped");
                return false;
            }
            if stage.shader.ambient.is_some() {
                self.ambient_tables.clear();
                self.ambient_tables.extend(made.iter().copied());
            }
            // What the shader stores through root views and raw addresses is
            // copied back into title memory afterwards.
            let writes = (t.stores || !write_skip())
                && !crate::pipeline::builder_quarantined(self.pipeline as This);
            // Title memory by address: what the shader finds it by.
            let mut view_addresses = t.host.root_srvs.contains(&darner_shader::emit::SLOT_MEMORY).then(|| {
                snapshot_view_addresses(&t.host.user_data, |slot, dword| self.view_address_for_shader(compute, slot, dword))
            });
            let memory = if let Some(view_addresses) = &view_addresses {
                // Only through a store by address: what it stores through
                // views is declared with them.
                let use_ = if crate::pipeline::is_builder(self.pipeline as This) || writes && t.stores_by_address {
                    if let Some(b) = &mut self.batch {
                        b.anywhere = true;
                    }
                    crate::memory::Use::Builds { back: writes }
                } else {
                    crate::memory::Use::Reads
                };
                let Some(ready) = self.memory_ready(list, t, compute, use_, view_addresses) else {
                    once!("a shader that reads title memory by address without a view heap to hold its views: the draw is dropped");
                    return false;
                };
                Some(ready)
            } else {
                None
            };
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("bind.memory_ready", &mut mark);
            if let Some((param, dwords)) = stage.user_data {
                // (A root signature holds 64 dwords.)
                let mut room = [0u32; 64];
                let mut more = Vec::new();
                let values: &mut [u32] = match room.get_mut(..dwords as usize) {
                    Some(values) => values,
                    None => {
                        more.resize(dwords as usize, 0);
                        &mut more
                    }
                };
                for u in &t.host.user_data {
                    if let RootType::Other(kind) = u.root {
                        if (USER_VIEW_ADDRESS..=USER_VIEW_ADDRESS + 1).contains(&kind) {
                            // A shader can take a view's address without reading the page directory.
                            let addresses = view_addresses.get_or_insert_with(|| {
                                snapshot_view_addresses(&t.host.user_data, |slot, dword| {
                                    self.view_address_for_shader(compute, slot, dword)
                                })
                            });
                            if let Some(&(_, address)) = addresses.iter().find(|&&(key, _)| key == (u.slot, u.dword)) {
                                values[u.index as usize] = (address >> (32 * (kind - USER_VIEW_ADDRESS))) as u32;
                                continue;
                            }
                        }
                        values[u.index as usize] =
                            self.host_word(compute, kind, u.slot, u.dword, memory.as_ref());
                        continue;
                    }
                    let fresh = made
                        .iter()
                        .find(|m| m.0 == u.slot && u.root == RootType::Table);
                    values[u.index as usize] = match fresh {
                        Some(&(_, offset)) => offset,
                        None => self.user_value(compute, u.slot, u.root, u.dword),
                    };
                }
                #[cfg(feature = "diagnostics")]
                {
                    self.user.clear();
                    self.user.extend_from_slice(values);
                }
                // (`DARNER_ROOT_ARG_RANGE=1`: only the words from the first to
                // the last that differ from what the list holds there;
                // `DARNER_ROOT_ARG_SKIP=1`, graphics: not when the list holds
                // these very dwords there already. Neither: the whole block,
                // and what was held is forgotten.)
                let range = if constant_range {
                    self.root_args.constant_range(compute, param, values)
                } else if !compute && crate::root_args::on() {
                    if self.root_args.constants(param, values) { 0..values.len() } else { 0..0 }
                } else {
                    self.root_args.constants_unknown(compute);
                    0..values.len()
                };
                if !range.is_empty() {
                    let (changed, offset) = (&values[range.clone()], range.start as u32);
                    // SAFETY: an open list; `changed` lies in the parameter at
                    // `offset`, and the words outside it are set on this list
                    // for this root signature already.
                    unsafe {
                        if compute {
                            l.SetComputeRoot32BitConstants(param, changed.len() as u32, changed.as_ptr().cast(), offset);
                        } else {
                            l.SetGraphicsRoot32BitConstants(param, changed.len() as u32, changed.as_ptr().cast(), offset);
                        }
                    }
                }
            }
            // The instance arrays of the sites form's top levels bound below, by view
            // (`crate::rt`; with the port source's builder hooks only).
            #[cfg_attr(not(windows), allow(unused_mut))]
            let mut rtas_arrays = [None::<u64>; darner_shader::emit::sites::RTAS_VIEWS as usize];
            // `DARNER_HW_RT_POSITIONS=1`: the instance arrays of the top
            // levels bound at the structures' slots, for the root UAVs
            // beside them (`darner_shader::emit::SLOT_HIT_ARRAYS`).
            #[cfg(windows)]
            let mut hit_arrays = [None; (darner_shader::emit::SLOT_TLAS_MAX - darner_shader::emit::SLOT_TLAS_BASE + 1) as usize];
            for (views, srv) in [(&stage.root_cbvs, false), (&stage.root_srvs, true)] {
                for &RootViewBinding { slot, param, biased, one_view } in views {
                    if srv && crate::pipeline::host::table_cbv_register(slot) {
                        // Ours (`DARNER_TABLE_CBV_ROOT`): a table's constant
                        // buffer, as its record is now.
                        let c = t.host.table_cbvs.iter().find(|c| c.register == slot).copied();
                        if !self.table_cbv(list, compute, c, param, one_view) {
                            return false;
                        }
                        continue;
                    }
                    if srv && slot == darner_shader::emit::SLOT_MEMORY {
                        // Ours: the directory of title memory by address.
                        // (The directory lives as long as the process and
                        // the list holds it.)
                        if let Some(m) = &memory {
                            self.root_arg(l, compute, param, crate::root_args::Kind::Srv, m.directory);
                        }
                        continue;
                    }
                    if srv && slot == darner_shader::emit::SLOT_STRIDES {
                        // Ours, not the title's: the shader picks buffers
                        // from the view heap by an index it computes.
                        match self.heap_buffers(list) {
                            // (The table lives as long as the heap the list
                            // holds.)
                            Some(gpu) => self.root_arg(l, compute, param, crate::root_args::Kind::Srv, gpu),
                            None => once!("a shader picks buffers from a view heap that is not set"),
                        }
                        continue;
                    }
                    if srv && matches!(slot, darner_shader::emit::SLOT_TABLE_STRIDES | darner_shader::emit::SLOT_VIEW_ADDRESSES) {
                        // Reading descriptor metadata does not need the underlying buffers uploaded.
                        let offset = if slot == darner_shader::emit::SLOT_VIEW_ADDRESSES {
                            crate::descriptor::host::VIEW_ADDRESSES_OFFSET
                        } else {
                            0
                        };
                        match self.heap_strides(list).map(|gpu| gpu + offset) {
                            // (The table lives as long as the heap the list
                            // holds.)
                            Some(gpu) => self.root_arg(l, compute, param, crate::root_args::Kind::Srv, gpu),
                            None => {
                                once!("a shader reads descriptor metadata without a view heap set");
                                if slot == darner_shader::emit::SLOT_VIEW_ADDRESSES {
                                    return false;
                                }
                            }
                        }
                        continue;
                    }
                    #[cfg(windows)]
                    if srv
                        && (darner_shader::emit::SLOT_TLAS_BASE..=darner_shader::emit::SLOT_TLAS_MAX)
                            .contains(&slot)
                    {
                        // Ours (`DARNER_HW_RT=1`): the host structure of the
                        // console structure whose address is in the buffer
                        // descriptor the title's table holds there (an empty
                        // structure until it is built: every ray misses).
                        // (Ported from a contributor's fork.)
                        let console_va = t
                            .host
                            .ray_queries
                            .tlas_srvs
                            .iter()
                            .find(|&&(s, _, _)| s == slot)
                            .map_or(0, |&(_, table, dword)| self.view_address(compute, table, dword));
                        // (With the instance array beside it where the
                        // program reads hit triangles, `DARNER_HW_RT_POSITIONS=1`; else from
                        // whichever builder builds the title's structures: `hwrt`'s, or the
                        // port source's hooks' with `DARNER_PORTED_HOOKS=1`, `crate::rt::top_level`.)
                        let k = usize::from(slot - darner_shader::emit::SLOT_TLAS_BASE);
                        let array_slot = darner_shader::emit::SLOT_HIT_ARRAYS + k as u8;
                        let gpu = if stage.root_uavs.iter().any(|u| u.slot == array_slot) {
                            let (gpu, array) = crate::hwrt::tlas_with_array(list, console_va);
                            hit_arrays[k] = array;
                            (gpu != 0).then_some(gpu)
                        } else {
                            crate::rt::top_level(list, console_va, &stage.shader.hash, k as u32).map(|(gpu, _)| gpu)
                        };
                        let Some(gpu) = gpu else {
                            once!(slot, "a ray query without hardware ray tracing on: the dispatch is dropped");
                            return false;
                        };
                        // (`top_level` keeps the host structure on the list.)
                        self.root_arg(l, compute, param, crate::root_args::Kind::Srv, gpu);
                        continue;
                    }
                    #[cfg(windows)]
                    if srv && darner_shader::emit::sites::is_rtas_slot(slot) {
                        // Ours (the port source's sites form: `DARNER_PORTED_SITES=1`, `DARNER_PORTED_SHADERS=1`,
                        // or a replacement's declared views): the host top level of the
                        // structure view whose table and dword the user-data entry of kind
                        // `USER_RTAS + k` names (the shader does not read that dword).
                        let k = slot - darner_shader::emit::sites::SLOT_RTAS;
                        let kind = darner_shader::emit::sites::USER_RTAS + u32::from(k);
                        let console_va = t
                            .host
                            .user_data
                            .iter()
                            .find(|u| u.root == RootType::Other(kind))
                            .map_or(0, |u| self.view_address(compute, u.slot, u.dword));
                        let Some((gpu, array)) = crate::rt::top_level(list, console_va, &stage.shader.hash, u32::from(k)) else {
                            once!(slot, "a ray query of a site without host structures: the dispatch is dropped");
                            return false;
                        };
                        // (its instance array, for a replacement's positions `u<SLOT_INSTANCES + k>`)
                        rtas_arrays[usize::from(k)] = array;
                        self.root_arg(l, compute, param, crate::root_args::Kind::Srv, gpu);
                        continue;
                    }
                    let tabled = srv && crate::pipeline::host::bounded_root_srvs();
                    let Some(&Root::View(address)) = self.roots_ref(compute).get(usize::from(slot))
                    else {
                        once!(slot, "a shader reads a root view the title did not set");
                        // A table left unset is undefined: a null view.
                        if tabled && !self.root_srv_table(list, None, param, compute, false) {
                            return false;
                        }
                        continue;
                    };
                    if tabled {
                        if !self.root_srv_table(list, Some(address), param, compute, biased) {
                            return false;
                        }
                        continue;
                    }
                    let Some(mut gpu) = self.root_view(list, address, srv) else {
                        continue;
                    };
                    if biased {
                        gpu -= u64::from(self.host_word(
                            compute,
                            darner_shader::emit::USER_VIEW_BIAS,
                            slot,
                            0,
                            None,
                        ));
                    }
                    // (The address is in live memory.)
                    let kind = if srv { crate::root_args::Kind::Srv } else { crate::root_args::Kind::Cbv };
                    self.root_arg(l, compute, param, kind, gpu);
                }
            }
            for &RootViewBinding { slot, param, .. } in &stage.root_uavs {
                if slot == darner_shader::emit::sites::SLOT_RT_COUNTS {
                    // Ours: the counters of the port source's ray-query sites (diagnostics builds).
                    // (The buffer lives as long as the process.)
                    let Some(gpu) = crate::rt::counters_any() else {
                        once!("a ray-query site's counters could not be made: the dispatch is dropped");
                        return false;
                    };
                    self.root_arg(l, compute, param, crate::root_args::Kind::Uav, gpu);
                    continue;
                }
                #[cfg(windows)]
                if (slot == darner_shader::emit::SLOT_HIT_POOL && crate::hwrt::hit_positions_pool().is_some())
                    || (darner_shader::emit::SLOT_HIT_ARRAYS..=darner_shader::emit::SLOT_TLAS_MAX).contains(&slot)
                {
                    // (u254 is also the port source's positions pool, `crate::rt::SLOT_POOL`,
                    // below: this one's when the hardware module keeps a pool.)
                    // Ours (`DARNER_HW_RT_POSITIONS=1`): the pool of
                    // hit-triangle positions, or the instance array of the
                    // top level bound beside it. Without the pool neither is
                    // bound: the program reads them only where
                    // `USER_HIT_POSITIONS` is not 0, which it then is.
                    // (The pool lives as long as the process, the array while
                    // the list holds it: `bind_with_array`.)
                    let gpu = if slot == darner_shader::emit::SLOT_HIT_POOL {
                        crate::hwrt::hit_positions_pool()
                    } else {
                        hit_arrays[usize::from(slot - darner_shader::emit::SLOT_HIT_ARRAYS)]
                    };
                    if let Some(gpu) = gpu {
                        self.root_arg(l, compute, param, crate::root_args::Kind::Uav, gpu);
                    }
                    continue;
                }
                if crate::rt::is_positions_slot(slot) {
                    // Ours: the positions' pool, or the instance array of the top level bound
                    // at structure view k (a replacement that declares positions; only the port source's
                    // builder hooks keep them, `crate::rt`).
                    let gpu = match crate::rt::instances_view(slot) {
                        Some(k) => rtas_arrays[k],
                        None => crate::rt::pool(),
                    };
                    let Some(gpu) = gpu else {
                        once!(slot, "a shader reads triangle positions the host side does not keep: the dispatch is dropped");
                        return false;
                    };
                    // (The pool lives as long as the process, an array while the list holds it.)
                    self.root_arg(l, compute, param, crate::root_args::Kind::Uav, gpu);
                    continue;
                }
                if slot == darner_shader::emit::SLOT_PAIR_MISSES {
                    // Ours: where a console wave's halves note a meeting that ran out.
                    // (The buffer lives as long as the process.)
                    if let Some(gpu) = crate::pairmiss::address() {
                        self.root_arg(l, compute, param, crate::root_args::Kind::Uav, gpu);
                    }
                    continue;
                }
                if slot == darner_shader::emit::SLOT_MEET {
                    if let Some(gpu) = crate::host::bind_defrag_counter(&list.list)
                        && compute
                    {
                        self.root_arg(l, true, param, crate::root_args::Kind::Uav, gpu);
                    }
                    continue;
                }
                if slot == darner_shader::emit::SLOT_FAULTS {
                    // Ours: where shaders note the pages they found empty.
                    // (The buffer lives as long as the process and the list
                    // holds it.)
                    if let Some(m) = &memory {
                        self.root_arg(l, compute, param, crate::root_args::Kind::Uav, m.faults);
                    }
                    continue;
                }
                if slot == darner_shader::emit::SLOT_SAMPLED {
                    // Ours: where shaders mark the texture slots they read.
                    // (The buffer lives as long as the process.)
                    if let Some(gpu) = crate::sampled::gpu() {
                        self.root_arg(l, compute, param, crate::root_args::Kind::Uav, gpu);
                    }
                    continue;
                }
                let address = match self.roots_ref(compute).get(usize::from(slot)) {
                    Some(&Root::View(address)) => Some(address),
                    _ => {
                        once!(slot, "a shader writes through a root view the title did not set");
                        None
                    }
                };
                if !self.root_uav(list, address, param, compute, writes) {
                    return false;
                }
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("bind.roots", &mut mark);
        }
        true
    }

    /// Sets a root view (or one-view table, `value` its descriptor handle)
    /// at `param` unless the host list holds that very one there already
    /// (`DARNER_ROOT_ARG_SKIP=1`, [`crate::root_args`]).
    fn root_arg(&mut self, l: &ID3D12GraphicsCommandList, compute: bool, param: u32, kind: crate::root_args::Kind, value: u64) {
        use crate::root_args::Kind;
        if crate::root_args::on() {
            let changed = if compute {
                self.root_args.compute_view(param, kind, value)
            } else {
                self.root_args.view(param, kind, value)
            };
            if !changed {
                return;
            }
        }
        let table = D3D12_GPU_DESCRIPTOR_HANDLE { ptr: value };
        // SAFETY: an open list; the callers pass live views and handles in
        // the bound heap, as they did to the calls themselves.
        unsafe {
            match (compute, kind) {
                (false, Kind::Cbv) => l.SetGraphicsRootConstantBufferView(param, value),
                (false, Kind::Srv) => l.SetGraphicsRootShaderResourceView(param, value),
                (false, Kind::Uav) => l.SetGraphicsRootUnorderedAccessView(param, value),
                (false, Kind::Table) => l.SetGraphicsRootDescriptorTable(param, table),
                (true, Kind::Cbv) => l.SetComputeRootConstantBufferView(param, value),
                (true, Kind::Srv) => l.SetComputeRootShaderResourceView(param, value),
                (true, Kind::Uav) => l.SetComputeRootUnorderedAccessView(param, value),
                (true, Kind::Table) => l.SetComputeRootDescriptorTable(param, table),
            }
        }
    }

    /// Binds a root UAV: a raw unordered access view of the title buffer's
    /// host copy from `address` on, as a one-view table (a null view
    /// without an address, without a host copy shaders can write, or at an
    /// address not on 16 bytes), or as a root descriptor with
    /// `DARNER_ROOT_SRV_DIRECT=1` (the dispatch is dropped then if there
    /// is nothing to bind). With `writes`, what the shader stored is copied
    /// back into title memory when the list has run. False if the draw
    /// must be dropped.
    /// shortcut: a root view has no size: the view, the refresh and the
    /// copy back cover all that is left of the title's buffer
    /// (`DARNER_ROOT_UAV_MB` sets a limit for all three).
    fn root_uav(
        &mut self,
        list: &HostList,
        address: Option<u64>,
        param: u32,
        compute: bool,
        writes: bool,
    ) -> bool {
        const UNORDERED: i32 = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0;
        static LIMIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let limit = *LIMIT.get_or_init(|| {
            std::env::var("DARNER_ROOT_UAV_MB")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .map_or(u64::MAX, |mb| mb << 20)
        });
        let find = |a: u64| {
            let s = crate::shadow::find(a, 1)?;
            // SAFETY: a live buffer.
            let flags = unsafe { s.buffer.GetDesc() }.Flags;
            if flags.0 & UNORDERED == 0 {
                once!("a root UAV of a buffer whose host copy shaders cannot write");
                return None;
            }
            Some(s)
        };
        let pipeline = self.pipeline;
        let ready = |a: u64, s: &std::sync::Arc<crate::shadow::Shadow>| {
            let len = s.left(a).min(limit);
            s.refresh_wide(list, a, len);
            if writes {
                s.shader_writes(list, a, len, pipeline);
            }
        };
        if !crate::pipeline::host::bounded_root_srvs() {
            let Some((a, s)) = address.and_then(|a| Some((a, find(a)?))) else {
                once!("a root UAV with nothing to bind: the draw is dropped");
                return false;
            };
            ready(a, &s);
            // From the 16 bytes below: the shader adds the rest.
            // SAFETY: a live buffer.
            let base = unsafe { s.buffer.GetGPUVirtualAddress() };
            let gpu = base + ((s.gpu(a) - base) & !15);
            // (The address is in a live buffer.)
            self.root_arg(&list.list, compute, param, crate::root_args::Kind::Uav, gpu);
            return true;
        }
        let heap = match self.heaps[0] {
            0 => None,
            h => Some(crate::descriptor::heap(h as This)),
        };
        let Some((heap, host)) = heap.and_then(|h| Some((h, h.host()?))) else {
            once!("a root UAV without a bound view heap: the draw is dropped");
            return false;
        };
        let key = (std::ptr::from_ref(heap) as usize, address.unwrap_or(0));
        let index = if let Some(&(index, ref shadow)) = self.root_uav_slots.get(&key) {
            if let Some((a, s)) = address.zip(shadow.as_ref()) {
                ready(a, s);
            }
            index
        } else {
            let shadow = address.and_then(|a| find(a).map(|s| (a, s)));
            let Some(index) = host.dynamic(1).or_else(|| unparked_room(key.0, host, 1)).or_else(|| {
                crate::host::settle_for_fence(crate::host::Settler::OutOfSlots);
                host.dynamic(1)
            }) else {
                return false;
            };
            self.dynamic.push((key.0, host.id(), index, 1));
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::RootTables, 1);
            if let Some((a, s)) = &shadow {
                // SAFETY: a live buffer.
                let base = unsafe { s.buffer.GetGPUVirtualAddress() };
                let offset = s.gpu(*a) - base;
                // Raw views start on 16 bytes: from the 16 bytes
                // below, and the shader adds the rest to its offsets
                // (`darner_shader::emit::USER_VIEW_BIAS`). (An address
                // not on 16 bytes got a null view at first: the
                // builder's counters are at such addresses.)
                let bias = offset & 15;
                host.raw_uav_at(index, &s.buffer, offset - bias, s.left(*a).min(limit) + bias);
                ready(*a, s);
            } else {
                host.null_raw_uav_at(index);
            }
            self.root_uav_slots
                .insert(key, (index, shadow.map(|(_, s)| s)));
            index
        };
        let handle = host.gpu_handle(index);
        // (The slot is in the bound view heap.)
        self.root_arg(&list.list, compute, param, crate::root_args::Kind::Table, handle.ptr);
        true
    }

    /// Binds a root SRV as a one-view table
    /// ([`crate::pipeline::host::bounded_root_srvs`]): a raw view of the
    /// title buffer's host copy from `address` to the copy's end, or a null
    /// view (no address, no host copy, or an address not on 16 bytes). One
    /// dynamic slot per address per list, given back with the list's
    /// others. False if no slot could be had or no view heap is bound.
    /// `DARNER_TABLE_CBV_ROOT`: binds at `param` the constant buffer `c` the
    /// shader reads as a root SRV, as the title's table holds it now (the
    /// address taken here, when the draw is recorded): its bytes where the
    /// card reads them ([`constants_for_root`]), or zeros without one. With
    /// `one_view` (the root signature had no room for a descriptor) a raw view
    /// of them in a slot of the list's own. False: the draw is dropped.
    fn table_cbv(
        &mut self,
        list: &HostList,
        compute: bool,
        c: Option<darner_shader::emit::TableCbv>,
        param: u32,
        one_view: bool,
    ) -> bool {
        let view = c.and_then(|c| match self.roots_ref(compute).get(usize::from(c.slot)) {
            Some(&Root::Table(table)) => crate::descriptor::view(table + u64::from(c.dword) * 4).map(|v| (c, v)),
            _ => None,
        });
        let found = match view {
            Some((c, View::Constant(address, size))) => constants_for_root(list, address, size, c.reach, one_view),
            _ => None,
        };
        let (buffer, gpu, len) = match found {
            Some((buffer, gpu, len, how)) => {
                crate::tally::add(&TABLE_CBV_ROOTS[how], 1);
                (buffer, gpu, len)
            }
            None => {
                crate::tally::add(&TABLE_CBV_ROOTS[TABLE_CBV_ZEROS], 1);
                let Some((buffer, gpu)) = table_cbv_zeros() else {
                    once!("no buffer of zeros for a table's constant buffer read as a root view: the draw is dropped");
                    return false;
                };
                (Some(buffer), gpu, TABLE_CBV_ZEROS_LEN)
            }
        };
        if !one_view {
            self.root_arg(&list.list, compute, param, crate::root_args::Kind::Srv, gpu);
            return true;
        }
        let heap = match self.heaps[0] {
            0 => None,
            h => Some(crate::descriptor::heap(h as This)),
        };
        let (Some((heap, host)), Some(buffer)) = (heap.and_then(|h| Some((h, h.host()?))), buffer) else {
            once!("a table's constant buffer as a one-view table without a view heap: the draw is dropped");
            return false;
        };
        let key = std::ptr::from_ref(heap) as usize;
        let Some(index) = host.dynamic(1).or_else(|| unparked_room(key, host, 1)).or_else(|| {
            crate::host::settle_for_fence(crate::host::Settler::OutOfSlots);
            host.dynamic(1)
        }) else {
            return false;
        };
        self.dynamic.push((key, host.id(), index, 1));
        // SAFETY: a live buffer.
        let offset = gpu - unsafe { buffer.GetGPUVirtualAddress() };
        if offset.is_multiple_of(16) {
            host.raw_at(index, &buffer, offset, len);
        } else {
            once!("a table's constant buffer not on 16 bytes as a one-view table reads zeros");
            host.null_raw_at(index);
        }
        let handle = host.gpu_handle(index);
        // (The slot is in the bound view heap.)
        self.root_arg(&list.list, compute, param, crate::root_args::Kind::Table, handle.ptr);
        true
    }

    fn root_srv_table(
        &mut self,
        list: &HostList,
        address: Option<u64>,
        param: u32,
        compute: bool,
        biased: bool,
    ) -> bool {
        let heap = match self.heaps[0] {
            0 => None,
            h => Some(crate::descriptor::heap(h as This)),
        };
        let Some((heap, host)) = heap.and_then(|h| Some((h, h.host()?))) else {
            once!("a root SRV without a bound view heap: the draw is dropped");
            return false;
        };
        // A view that begins early is another view than one that does not
        // (title addresses stay below bit 63).
        let key = (
            std::ptr::from_ref(heap) as usize,
            address.unwrap_or(0) | u64::from(biased) << 63,
        );
        let index = if let Some((index, shadow)) = self.root_srv_slots.get(&key).map(|(i, s)| (*i, s.clone())) {
            // As for root descriptors (`root_view`): all that is left of the
            // buffer is brought up to date. The first 1 MiB only left what lay
            // past it stale (most mesh vertex streams reach further).
            if let Some((a, s)) = address.zip(shadow.as_ref()) {
                self.refresh_tail(list, s, a);
            }
            index
        } else {
            let shadow = address.and_then(|a| crate::shadow::find(a, 1).map(|s| (a, s)));
            let Some(index) = host.dynamic(1).or_else(|| unparked_room(key.0, host, 1)).or_else(|| {
                crate::host::settle_for_fence(crate::host::Settler::OutOfSlots);
                host.dynamic(1)
            }) else {
                return false;
            };
            self.dynamic.push((key.0, host.id(), index, 1));
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::RootTables, 1);
            match &shadow {
                Some((a, s)) => {
                    // SAFETY: a live buffer.
                    let base = unsafe { s.buffer.GetGPUVirtualAddress() };
                    let offset = s.gpu(*a) - base;
                    if biased {
                        // From the 16 bytes below; the shader adds the
                        // rest (`darner_shader::emit::USER_VIEW_BIAS`).
                        let bias = offset & 15;
                        host.raw_at(index, &s.buffer, offset - bias, s.left(*a) + bias);
                    } else if offset.is_multiple_of(16) {
                        host.raw_at(index, &s.buffer, offset, s.left(*a));
                    } else {
                        // Raw views start on 16 bytes; one from the
                        // aligned start would shift every read.
                        once!(
                            address = format_args!("{a:#x}"),
                            "a root SRV not on 16 bytes reads zeros"
                        );
                        host.null_raw_at(index);
                    }
                    self.refresh_tail(list, s, *a);
                }
                None => host.null_raw_at(index),
            }
            self.root_srv_slots
                .insert(key, (index, shadow.map(|(_, s)| s)));
            index
        };
        let handle = host.gpu_handle(index);
        // (The slot is in the bound view heap.)
        self.root_arg(&list.list, compute, param, crate::root_args::Kind::Table, handle.ptr);
        true
    }

    /// [`root_view`], or what it gave for the same view earlier in the list
    /// when nothing it looks at has moved since (`root_views`). Draws mostly
    /// bind the root views the draw before bound.
    fn root_view(&mut self, list: &HostList, address: u64, srv: bool) -> Option<u64> {
        if ref_stats() {
            note_ref(if srv { REF_ROOT_VIEW } else { REF_ROOT_CBV }, address, 16, false);
        }
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| crate::switch::on("DARNER_ROOT_SAME")) {
            return root_view(list, address, srv);
        }
        let key = (address, u64::from(srv));
        let at = (list.epoch(), crate::shadow::changes());
        if let Some(&(epoch, changes, gpu, _len)) = self.root_views.get(&key)
            && (epoch, changes) == at
        {
            #[cfg(feature = "diagnostics")]
            {
                crate::copystat::add(crate::copystat::C::RootSameHit, 1);
                crate::book::root(gpu, _len);
            }
            return Some(gpu);
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::RootSameMiss, 1);
        let (gpu, len) = root_view_len(list, address, srv)?;
        if let Some(len) = len {
            self.root_views.insert(key, (at.0, at.1, gpu, len));
        }
        Some(gpu)
    }

    /// Brings a host copy up to date from `address` to its end for a root
    /// SRV table, less what an earlier tail of the list since its last
    /// title write already asked for (`root_tails`). With
    /// `DARNER_ROOT_TAILS` unset every one is asked in full, as before.
    fn refresh_tail(&mut self, list: &HostList, s: &std::sync::Arc<crate::shadow::Shadow>, address: u64) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let left = s.left(address);
        if !*ON.get_or_init(|| crate::switch::on("DARNER_ROOT_TAILS")) {
            s.refresh_wide(list, address, left);
            return;
        }
        let epoch = list.epoch();
        let low = match self.root_tails.get(&(std::sync::Arc::as_ptr(s) as usize)) {
            Some(&(e, low)) if e == epoch => low,
            _ => u64::MAX,
        };
        let len = left.min(low.saturating_sub(address));
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::RootTailAsked, left);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::RootTailCovered, left - len);
        if len > 0 {
            s.refresh_wide(list, address, len);
            self.root_tails.insert(std::sync::Arc::as_ptr(s) as usize, (epoch, address));
        }
    }

    /// For a shader that picks buffers from the view heap by an index it
    /// computes (SM 6.6 dynamic resources): the GPU address of the heap's
    /// table of element strides, with every buffer view of the heap given
    /// its host slot and its memory brought up to date when `list` is
    /// submitted. Tables tell us which views a draw reads; nothing tells
    /// us which of the heap's a computed index names, so all of them are
    /// made ready, once per list.
    /// shortcut: the buffers are read, not written: what such a shader
    /// writes through a picked unordered access view stays in the host
    /// copy. A list refreshes them where it first runs such a shader;
    /// title writes recorded later in the same list are not seen.
    fn heap_buffers(&mut self, list: &HostList) -> Option<u64> {
        // (`DARNER_HEAP_MEMO=1`: asked again in the same recording of the list
        // with the same heaps, the answer is the same and the list has asked
        // already. Not while `HostHeap::hurry_pass` may find work at any ask.)
        if !heap_memo() || crate::descriptor::host::hurry_possible() {
            return self.heap_buffers_looked(list);
        }
        let recording = list.recording();
        if let Some(gpu) = memo_hit(&self.heap_memo[0], recording, self.heaps) {
            crate::tally::add(&HEAP_MEMO[0], 1);
            return Some(gpu);
        }
        crate::tally::add(&HEAP_MEMO[1], 1);
        let gpu = self.heap_buffers_looked(list);
        self.heap_memo[0] = (recording, self.heaps, gpu.unwrap_or(0));
        gpu
    }

    /// [`State::heap_buffers`], looked up.
    fn heap_buffers_looked(&self, list: &HostList) -> Option<u64> {
        let heap = self
            .heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| !h.samplers())?;
        let host = heap.host()?;
        let gpu = host.strides_gpu()?;
        // `DARNER_KEEP_SHOWN=3`: texture slots written since the frame's
        // pass get theirs now, before this draw reads them
        // (`HostHeap::hurry_pass`).
        if let Some(_pass) = host.hurry_pass(crate::frame::current()) {
            let _ = self.heap_textures(list, heap, host, None);
        }
        // Stride buffers have aligned GPU addresses. Tag the list key so it
        // is distinct from aligned guest resource pointers.
        if !list.first_use(gpu as usize | 1) {
            return Some(gpu);
        }
        // The list may outlive the title's heap object, which owns the table.
        if let Some(buffer) = host.strides_buffer() {
            list.keep(buffer);
        }
        // The pass itself once per frame: per list it ran up to 51 times a
        // frame over 81,000 views and 4,100 host copies, 18 s of every
        // frame (2026-11-24, run 11).
        // shortcut: what the title writes into such buffers between lists
        // of one frame is seen a frame late.
        let frame = crate::frame::current();
        // (`DARNER_THIN_HEAP_ORDER`: opened before the frame's pass is
        // marked done, held until what it finds is queued for the next
        // submission, `crate::host::heap_order`.)
        let ordered = crate::host::heap_order::on().then(crate::host::heap_order::open);
        // (Numbered before the mark: a list that finds the mark reads a number
        // not below this pass's, `heap_order::stamp`. AcqRel: a list that
        // skips sees the pass opened above by the list that marked the frame,
        // `heap_order::mark`.)
        let counted = crate::host::heap_order::reserve();
        if host.buffer_frame.swap(frame, Ordering::AcqRel) == frame {
            crate::host::heap_order::stamp(list, None);
            // (Its submission waits for the pass, `heap_order::take_into`.)
            if ordered.is_some() {
                list.skipped_heap_pass();
            }
            return Some(gpu);
        }
        crate::host::heap_order::stamp(list, counted.number());
        let started = std::time::Instant::now();
        let mut stage = crate::timeline::span("the heap pass: begun, or done here");
        if crate::host::aside::on() {
            let at = std::ptr::from_ref(heap) as usize;
            let begun = crate::host::submit_detail::on().then(std::time::Instant::now);
            list.refreshes_coming(move || {
                crate::host::submit_detail::heap_pass_begins(begun);
                let _counted = counted;
                let found = crate::descriptor::with_heap(at, |heap| {
                    // The list retains the original stride buffer. A newly
                    // allocated heap at the same CPU address has another one.
                    heap.host().filter(|h| h.strides_gpu() == Some(gpu)).map(|h| heap_buffer_pass(heap, h, frame))
                })
                    .flatten()
                    .unwrap_or_default();
                if let Some(open) = ordered {
                    crate::host::heap_order::push(open, &found);
                }
                found
            });
        } else {
            let _counted = counted;
            let found = heap_buffer_pass(heap, host, frame);
            if let Some(open) = ordered {
                crate::host::heap_order::push(open, &found);
            }
            for (shadow, from, to) in found {
                // (`crate::winreads` counted the pass's views, one by one.)
                shadow.refresh_counted(list, from, to - from);
            }
        }
        #[cfg(feature = "diagnostics")]
        let refreshed = std::time::Instant::now();
        stage.next("the heap pass: textures");
        let pass = host.texture_pass_guard();
        let _ = self.heap_textures(list, heap, host, None);
        drop(pass);
        stage.end();
        #[cfg(feature = "diagnostics")]
        HEAP_SPLIT[2].fetch_add(refreshed.elapsed().as_nanos() as u64, Ordering::Relaxed);
        HEAP_BUFFER_PASSES.fetch_add(1, Ordering::Relaxed);
        HEAP_BUFFER_MICROS.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        crate::cores::log::note(crate::cores::log::HEAP, started.elapsed().as_micros() as u64);
        Some(gpu)
    }

    /// The GPU address of the bound view heap's stride/kind table without
    /// running the bindless heap buffer/texture sweep (for shaders that only
    /// inspect descriptors already mirrored via their descriptor tables).
    fn heap_strides(&mut self, list: &HostList) -> Option<u64> {
        // (`DARNER_HEAP_MEMO=1`, as `heap_buffers`.)
        if !heap_memo() {
            return self.heap_strides_looked(list);
        }
        let recording = list.recording();
        if let Some(gpu) = memo_hit(&self.heap_memo[1], recording, self.heaps) {
            crate::tally::add(&HEAP_MEMO[0], 1);
            return Some(gpu);
        }
        crate::tally::add(&HEAP_MEMO[1], 1);
        let gpu = self.heap_strides_looked(list);
        self.heap_memo[1] = (recording, self.heaps, gpu.unwrap_or(0));
        gpu
    }

    /// [`State::heap_strides`], looked up.
    fn heap_strides_looked(&self, list: &HostList) -> Option<u64> {
        let heap = self
            .heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| !h.samplers())?;
        let host = heap.host()?;
        let gpu = host.strides_gpu()?;
        // Tag bit 1 (distinct from `heap_buffers`'s `| 1` and aligned guest pointers).
        if list.first_use(gpu as usize | 2)
            && let Some(buffer) = host.strides_buffer()
        {
            list.keep(buffer);
        }
        Some(gpu)
    }

    /// Ensures textures claimed by background copy-queue uploads
    /// (`DARNER_UPLOAD_AHEAD=1`) or deferred behind the `neutral()` gray
    /// stand-in (`DARNER_SHOW_AFTER=1` / `shows_other`) have finished
    /// uploading and flipped to their real descriptors before a one-shot
    /// decoration bake draw samples them.
    fn flush_for_bake(
        &self,
        list: &HostList,
        host: &crate::descriptor::host::HostHeap,
        mut sync: Option<&mut BakeSync>,
    ) {
        static RESCUED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
        let drained = crate::texture::ahead::drain();
        let mut settled = false;
        let mut flipped = 0usize;
        let mut passes = 0;
        // `DARNER_BAKE_FLUSH_NARROW` (on; `=0` off): no settle for flips in lists not yet
        // submitted (promoted below), and for flips in flight only until
        // their highest submission has run (`BakeNeed::wait`).
        use crate::host::settlers::BakeWait;
        let narrow = crate::host::settlers::bake_flush_narrow();
        for _ in 0..4 {
            passes += 1;
            let need = host.bake_need();
            let wait = need.wait(narrow);
            match wait {
                BakeWait::Nothing if need.any() => crate::host::settlers::bake_left_out(),
                BakeWait::Nothing => {}
                BakeWait::All => crate::host::settle_for_fence(crate::host::Settler::BakeFlush),
                BakeWait::Until(number) => {
                    if crate::host::settle_until(number, crate::host::Settler::BakeFlush) {
                        crate::host::settlers::bake_narrowed();
                    }
                }
            }
            let need_settle = wait != BakeWait::Nothing;
            settled |= need_settle;
            flipped += host.texture_views_remade();
            flipped += host.texture_slots_flip();
            if !need_settle {
                break;
            }
            let after = host.bake_need();
            if after.wait(narrow) == BakeWait::Nothing {
                // (After the fourth pass none was made before either.)
                if after.any() && passes < 4 {
                    crate::host::settlers::bake_left_out();
                }
                break;
            }
            crate::host::settlers::still_needed(&after);
        }
        crate::host::settlers::bake_flushed(passes);
        let pending = host.take_pending_list_flips();
        let mut promoted = 0usize;
        if !pending.is_empty() {
            let this_list = (std::ptr::from_ref(list) as usize, list.epoch());
            let sampled = UsedResource {
                kind: ResourceType::Srv,
                root: RootType::Table,
                table_offset_dwords: 0,
                lower_bound: 0,
                stride: 0,
                dwords: 8,
                user_data: 0,
                slot: 0,
            };
            for item in pending {
                let (origin, index, handle, key) = (item.origin, item.index(), item.handle(), item.key());
                if !host.slot_still_at(handle, key) {
                    continue;
                }
                let Some(view) = crate::descriptor::view(handle) else {
                    continue;
                };
                if let View::Placed(_, resource, desc) = &view {
                    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                    let len = crate::resource::placed_bytes(resource).unwrap_or(1);
                    if crate::texture::mapped_bytes(address as *const u8, len as usize) == 0 {
                        host.restore_pending_list_flip(item);
                        continue;
                    }
                }
                if sync.is_some() || origin != this_list {
                    let placed = crate::descriptor::host::placed_texture(&view);
                    if let Some(&View::Shader(resource, _)) = placed.as_ref().or(Some(&view)) {
                        let resource = resource as This;
                        let Ok(texture) = crate::resource::with_bake_fallback(|| {
                            crate::resource::host_resource_for_upload(resource)
                        }) else {
                            host.restore_pending_list_flip(item);
                            continue;
                        };
                        let title_fills = texture.is_some_and(crate::texture::title_written);
                        let first = match (&placed, &view) {
                            (Some(_), View::Placed(_, _, desc)) => crate::resource::first_mip(desc),
                            _ => 0,
                        };
                        if let (Some(sync), Some(copy)) = (sync.as_deref_mut(), crate::resource::host_copy(resource)) {
                            sync.keep.push(copy);
                        }
                        if title_fills
                            && !crate::texture::ahead::there(resource)
                            && (sync.is_some() || !crate::texture::unchanged(resource, first))
                        {
                            let was_staged = crate::texture::is_staged(resource);
                            let _ = crate::residency::take_staging_deferred();
                            readable(list, sampled.kind, &view);
                            let failed = crate::residency::take_staging_deferred() || crate::residency::upload_refused();
                            if !was_staged {
                                crate::texture::unstage(resource);
                            }
                            if failed {
                                host.restore_pending_list_flip(item);
                                continue;
                            }
                        }
                    }
                }
                if let Some(sync) = sync.as_deref_mut() {
                    sync.publish.push((index, handle, key));
                } else {
                    let _ = host.mirror(index, handle, true);
                }
                promoted += 1;
            }
        }
        if drained > 0 || settled || flipped > 0 || promoted > 0 {
            let n = RESCUED[0].fetch_add(1, Ordering::Relaxed) + 1;
            let all_drained = RESCUED[1].fetch_add(drained as u64, Ordering::Relaxed) + drained as u64;
            let all_flipped = RESCUED[2].fetch_add(flipped as u64, Ordering::Relaxed) + flipped as u64;
            let all_promoted = RESCUED[3].fetch_add(promoted as u64, Ordering::Relaxed) + promoted as u64;
            if n.is_power_of_two() {
                tracing::info!(
                    frame = crate::frame::current(),
                    flushes = n,
                    drained_ahead = all_drained,
                    flipped = all_flipped,
                    promoted_from_lists = all_promoted,
                    settled,
                    "flushed deferred texture stand-ins before decoration bake"
                );
            }
        }
    }

    /// Whether a graphics draw is a one-shot texture compositor / decoration
    /// bake whose bindless texture inputs must be flushed and up to date
    /// before recording the draw. Matches known bake pixel/geometry shaders
    /// and structurally detects depth-less 4+ MRT square atlas bakes
    /// (`>= 512x512`) so unseen NPC/head/clothing shader permutations never
    /// bake `neutral()` or `null` stand-ins into permanent ped textures.
    fn is_bake_draw(&self, p: &HostPipeline) -> bool {
        if p.stages.iter().any(|s| bake_shader(&s.shader)) {
            return true;
        }
        self.depth == 0
            && self.targets.len() >= 4
            && self
                .targets
                .first()
                .and_then(|&t| crate::resource::texture_kind(t as This))
                .is_some_and(|(w, h, _)| w >= 512 && w == u64::from(h))
    }

    /// The title slots a draw of the title's bake can pick textures from.
    ///
    /// The bake programs (the decoration bake and its blend pass,
    /// from their native code) name no texture in a table: the skin's own
    /// texture is the heap slot at byte 0x20 of the constants at table 1,
    /// and each decoration's textures are slots named in its record of the
    /// structured buffer at table 1 (304 bytes a record), the records from
    /// the one the constants hold at 0x78 to the one at 0x7c. So: every
    /// word of the draw's constants (root and table) and of the records of
    /// its buffers that is the number of a slot holding a texture view. The
    /// records of a buffer are those the constants' words at 0x78 and 0x7c
    /// name when they make a range of a few records inside it; else its
    /// first 64 KiB. A word that is a slot number by chance costs one look
    /// at that texture's memory (and its upload if the card's copy is not
    /// what that memory holds).
    fn bake_sources(&self, p: &HostPipeline, heap: &crate::descriptor::Heap) -> Vec<u32> {
        const MOST_BYTES: u64 = 64 << 10;
        let read = |address: u64, len: u64, words: &mut Vec<u32>| {
            let mut bytes = vec![0u8; (len.min(MOST_BYTES) as usize) & !3];
            if !bytes.is_empty() && crate::host::read_into(address as *const u8, &mut bytes) {
                words.extend(bytes.chunks_exact(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])));
            }
        };
        let roots = self.roots_ref(false);
        let entry = |slot: u8, dwords: u32| -> Option<View> {
            let Some(Root::Table(table)) = roots.get(usize::from(slot)) else {
                return None;
            };
            crate::descriptor::view(table + u64::from(dwords) * 4)
        };
        let mut words = Vec::new();
        // (Vertex or mesh stage, then the pixel stage: the one that samples.)
        let last = p.stages.len().saturating_sub(1);
        for (i, stage) in p.stages.iter().enumerate() {
            let t = stage.translated();
            // Constants first: they say which records the buffers' are.
            let mut range = None;
            for u in t.used.iter().filter(|u| u.root == RootType::Table && u.kind == ResourceType::Cbv) {
                let Some(View::Constant(address, size)) = entry(u.slot, u.table_offset_dwords) else {
                    continue;
                };
                let from = words.len();
                read(address, u64::from(size), &mut words);
                range = bake_record_range(&words[from..]).or(range);
            }
            for u in t.used.iter().filter(|u| u.root == RootType::Constants) {
                if let Some(Root::Constants(constants)) = roots.get(usize::from(u.slot)) {
                    words.extend_from_slice(constants);
                }
            }
            // The pixel stage's buffers alone: a mesh stage's are vertices and
            // meshlets, whose small integers would name slots by the hundred.
            if i != last {
                continue;
            }
            for u in t.used.iter().filter(|u| u.root == RootType::Table && u.kind == ResourceType::Srv) {
                let Some((address, len)) = entry(u.slot, u.table_offset_dwords)
                    .as_ref()
                    .and_then(crate::descriptor::host::buffer_range)
                else {
                    continue;
                };
                let stride = u64::from(u.stride);
                match range {
                    Some((first, end)) if stride > 0 && u64::from(end) * stride <= len => {
                        let at = u64::from(first) * stride;
                        read(address + at, u64::from(end - first) * stride, &mut words);
                    }
                    _ => read(address, len, &mut words),
                }
            }
        }
        // (Not a null view: slot 1 and others hold views of no resource,
        // which small numbers among the words name all the time; they were
        // the "failed" sources of the first runs, 588 of 3,720.)
        bake_candidates(words, |w| {
            heap.handle(w).and_then(crate::descriptor::view).as_ref().is_some_and(|view| {
                crate::descriptor::host::is_texture_view(view) && !matches!(view, View::Shader(0, _))
            })
        })
    }

    /// The title memory [`State::bake_sources`] reads to find the slots: the
    /// constants of every stage and the pixel stage's buffers, whole (which
    /// records it reads the constants say).
    fn bake_reads(&self, p: &HostPipeline) -> Vec<(usize, usize)> {
        let roots = self.roots_ref(false);
        let entry = |slot: u8, dwords: u32| -> Option<View> {
            let Some(Root::Table(table)) = roots.get(usize::from(slot)) else {
                return None;
            };
            crate::descriptor::view(table + u64::from(dwords) * 4)
        };
        let mut reads = Vec::new();
        let last = p.stages.len().saturating_sub(1);
        for (i, stage) in p.stages.iter().enumerate() {
            let t = stage.translated();
            for u in t.used.iter().filter(|u| u.root == RootType::Table && u.kind == ResourceType::Cbv) {
                if let Some(View::Constant(address, size)) = entry(u.slot, u.table_offset_dwords) {
                    reads.push((address as usize, (address + u64::from(size)) as usize));
                }
            }
            if i != last {
                continue;
            }
            for u in t.used.iter().filter(|u| u.root == RootType::Table && u.kind == ResourceType::Srv) {
                if let Some((address, len)) = entry(u.slot, u.table_offset_dwords)
                    .as_ref()
                    .and_then(crate::descriptor::host::buffer_range)
                {
                    reads.push((address as usize, (address + len) as usize));
                }
            }
        }
        reads
    }

    /// The settle before a draw of the title's bake reads title memory on the
    /// CPU (`DARNER_BAKE_SETTLE`): everything in the air, or with
    /// `DARNER_BAKE_SETTLE_NARROW=1` (off) only the flights whose declared
    /// writes touch what it reads (`crate::host::settle_for_reads`), in two
    /// steps: the constants and buffers that name its sources
    /// ([`State::bake_reads`]), then, the sources found in them, those
    /// textures' memory, which their checks and uploads read. Everything
    /// where that is not known: with the pass over the heap's slots (`pass`,
    /// any texture), without the sources, or for a source whose memory is
    /// not known. Returns the sources waited for, for
    /// [`State::bring_bake_sources`].
    fn settle_for_bake(&self, p: &HostPipeline, heap: &crate::descriptor::Heap, pass: bool) -> Option<Vec<u32>> {
        use crate::host::settlers::{KeptFull, ReadWait, bake_settle_narrow, bake_settle_was};
        let by = crate::host::Settler::BakeSettle;
        let full = || {
            crate::host::settle_for_fence(by);
            None
        };
        if !bake_settle_narrow() {
            return full();
        }
        if pass || !bake_sources_on() {
            bake_settle_was(ReadWait::All(KeptFull::Unknown));
            return full();
        }
        let named = crate::host::settle_for_reads(&self.bake_reads(p), by);
        bake_settle_was(named);
        if matches!(named, ReadWait::All(_)) {
            // Everything landed: the sources are found as before.
            return None;
        }
        let sources = self.bake_sources(p, heap);
        let mut textures = Vec::with_capacity(sources.len());
        for &index in &sources {
            match heap.handle(index).and_then(crate::descriptor::view).as_ref().and_then(bake_source_memory) {
                Some(range) => textures.push(range),
                None => {
                    bake_settle_was(ReadWait::All(KeptFull::Unknown));
                    return full();
                }
            }
        }
        let read = crate::host::settle_for_reads(&textures, by);
        bake_settle_was(read);
        Some(sources)
    }

    /// Before a draw of the title's bake: every slot it can pick a texture
    /// from ([`State::bake_sources`]) shows that texture as title memory
    /// holds it now, whatever the pass over the queue got to. That pass
    /// serves due slots newest write first within a budget, refuses new
    /// host copies while the card has no room (and holds such slots back
    /// for about four seconds), and does not look at a slot it served
    /// before unless something told of a change: a bake that ran with one
    /// of its sources missed baked that slot's stand-in (another texture of
    /// the same kind, `DARNER_KEEP_SHOWN`) or the texture's old bytes, for
    /// good. Here, a source whose host slot is not made from its present
    /// view, or whose host copy was not filled from the bytes its memory
    /// holds now (`crate::texture::unchanged`), is uploaded on `list` (the
    /// bake's own, run before the bake) whatever the card's room and the
    /// pass's budget, and published with the others in `sync`. Returns
    /// the counts for the line ([`BAKE_SOURCES`]). `DARNER_BAKE_SOURCES=0`:
    /// not done (only the pass, as before). `sources`: those the bake's
    /// narrowed settle found and waited for ([`State::settle_for_bake`]),
    /// else found here.
    fn bring_bake_sources(
        &self,
        list: &HostList,
        p: &HostPipeline,
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
        sync: &mut BakeSync,
        sources: Option<Vec<u32>>,
    ) -> Option<[u64; BAKE_SOURCE_COUNTS]> {
        if !bake_sources_on() {
            return None;
        }
        let mut n = [0u64; BAKE_SOURCE_COUNTS];
        n[0] = 1;
        for index in sources.unwrap_or_else(|| self.bake_sources(p, heap)) {
            let Some(handle) = heap.handle(index) else { continue };
            let Some((view, key)) = host.prepare_texture_slot(index, handle) else { continue };
            n[1] += 1;
            let placed = crate::descriptor::host::placed_texture(&view);
            let resource = match placed.as_ref().or(Some(&view)) {
                Some(&View::Shader(resource, _)) => resource as This,
                _ => continue,
            };
            let mut first = 0;
            if let View::Placed(false, desc_words, desc) = &view {
                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                first = crate::resource::first_mip(desc);
                let len = crate::resource::placed_bytes_from(desc_words, first).unwrap_or(1);
                if crate::texture::mapped_bytes(address as *const u8, len as usize) == 0 {
                    // Not there (yet): what the console reads there is no
                    // texture either.
                    n[6] += 1;
                    continue;
                }
            }
            let shown = host.texture_slot_made_from(index, handle);
            let had_copy = crate::resource::made_copy(resource).is_some();
            let Some(texture) = crate::resource::with_bake_fallback(|| crate::resource::host_resource(resource)) else {
                // The host refused it (its creation failed).
                n[8] += 1;
                bake_source_failed(index, &view, "the host has no copy of it (refused)");
                continue;
            };
            // A view placed in the memory of a texture the host writes, in
            // another format (`crate::resource::alias_of`): `readable`
            // copies that texture's texels into it on the host, no upload.
            // (Lighting tables read as R9G9B9E5: 6 to 13 sources a run were
            // counted as failed for want of an upload.)
            if crate::resource::is_aliased(resource) {
                readable(list, ResourceType::Srv, &view);
                n[if shown { 2 } else { 5 }] += 1;
                if !shown {
                    sync.publish.push((index, handle, key));
                }
                continue;
            }
            if !crate::texture::title_written(texture) || crate::texture::host_wrote(resource as usize) {
                // A texture the host renders to, writes or copied into: its
                // contents are the host's own; the slot only has to show it.
                if shown {
                    n[2] += 1;
                } else {
                    n[5] += 1;
                    sync.publish.push((index, handle, key));
                }
                continue;
            }
            if shown && crate::texture::unchanged(resource, first) {
                n[2] += 1;
                continue;
            }
            // Why it is not what the bake must read: the slot shows
            // another view; the texture has no host copy yet; its host copy
            // holds other bytes than its memory now.
            n[if !shown { 3 } else if !had_copy { 4 } else { 7 }] += 1;
            // The pass recorded its upload on this list already (with
            // `BAKING`: read exactly at submission): nothing more to do.
            if crate::texture::upload_listed(list, resource, first) {
                sync.publish.push((index, handle, key));
                continue;
            }
            let was_staged = crate::texture::is_staged(resource);
            let _ = crate::residency::take_staging_deferred();
            crate::texture::UPLOAD_STAGED.set(false);
            readable(list, ResourceType::Srv, &view);
            let why = if crate::residency::take_staging_deferred() {
                Some("its staging buffer was deferred")
            } else if crate::residency::upload_refused() {
                Some("uploads are refused for a moment after the host ran out of memory")
            } else if !crate::texture::UPLOAD_STAGED.get() {
                Some("no upload was recorded (no console layout, an XOR mode, or no staging buffer)")
            } else {
                None
            };
            if !was_staged {
                crate::texture::unstage(resource);
            }
            if let Some(why) = why {
                n[8] += 1;
                bake_source_failed(index, &view, why);
                continue;
            }
            if let Some(copy) = crate::resource::host_copy(resource) {
                sync.keep.push(copy);
            }
            sync.publish.push((index, handle, key));
        }
        Some(n)
    }

    /// Runs the pass that uploads textures picked by index
    /// ([`State::heap_textures`]) where nothing has asked for it yet
    /// ([`early_budgets`]): once a frame for a few milliseconds, at the
    /// frame's first draw with a view heap set, and with a larger budget
    /// of its own before every draw whose pixel shader is one of the
    /// title's bake programs. For decoration bakes, uploads run synchronously
    /// on a dedicated internal command list and descriptors are published only
    /// after the GPU copy finishes so concurrent `DARNER_THIN=1` lists can
    /// never submit a bake draw ahead of its texture uploads.
    fn early_textures(&self, list: &HostList, p: &HostPipeline, compute: bool) {
        let (early_ms, bake_ms) = early_budgets();
        let bake_active = bake_ms > 0 || bake_sources_on();
        if compute || (early_ms == 0 && !bake_active) {
            return;
        }
        let is_bake = bake_active && self.is_bake_draw(p);
        static FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
        // The milliseconds this frame's bake draws have taken so far: a
        // frame has several, and together they get `bake_ms`.
        static BAKED_MS: AtomicU64 = AtomicU64::new(0);
        let frame = crate::frame::current();
        let first = FRAME.swap(frame, Ordering::Relaxed) != frame;
        if first {
            BAKED_MS.store(0, Ordering::Relaxed);
        }
        if !is_bake && !(first && early_ms > 0) {
            return;
        }
        let Some(heap) = self
            .heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| !h.samplers())
        else {
            return;
        };
        let Some(host) = heap.host() else {
            return;
        };
        if is_bake {
            let began = std::time::Instant::now();
            let mut bake_slot = BAKE_UPLOAD.lock().unwrap_or_else(|e| e.into_inner());
            let gpu = crate::host::host();
            if bake_slot.is_none()
                && let Some(gpu) = gpu
            {
                match gpu.new_list() {
                    Ok(upload_list) => *bake_slot = Some(BakeList(upload_list)),
                    Err(e) => tracing::warn!(error = %e, "no host list for synchronous bake uploads"),
                }
            }
            let exact = bake_exact();
            if let (Some(gpu), Some(BakeList(bake_list))) = (gpu, bake_slot.as_ref()) {
                let mut sync = BakeSync { publish: Vec::new(), keep: Vec::new() };
                // The flights in the air settled first: with `PLACED_READS` /
                // `PLACED_ORDER` a submission no longer waits for them, and
                // `bake_sources` reads the title's constants and records on
                // the CPU, which flights still in the air may be writing
                // (colour noise on skin).
                // `DARNER_BAKE_SETTLE=0`: not. `DARNER_BAKE_SETTLE_NARROW=1`:
                // only for the flights that write what the bake reads.
                let sources = if bake_settle() { self.settle_for_bake(p, heap, bake_ms > 0) } else { None };
                crate::texture::BAKING.set(exact);
                self.flush_for_bake(bake_list, host, Some(&mut sync));
                let left = bake_ms.saturating_sub(BAKED_MS.load(Ordering::Relaxed));
                let run_pass = left > 0
                    && (first
                        || !exact
                        || {
                            let (writes, noted) = host.texture_news();
                            noted || BAKE_SERVED.load(Ordering::Relaxed) != writes + 1
                        });
                let mut served = false;
                if run_pass {
                    let n = EARLY_TEXTURE_PASSES[1].fetch_add(1, Ordering::Relaxed) + 1;
                    if n.is_power_of_two() {
                        let [slots, due, ..] = HEAP_TEXTURES_QUEUE.each_ref().map(|c| c.load(Ordering::Relaxed));
                        tracing::info!(
                            frame,
                            bakes = n,
                            queued_at_the_last_pass = slots,
                            due_at_the_last_pass = due,
                            uploaded_so_far = HEAP_TEXTURES.load(Ordering::Relaxed),
                            "a draw of the title's decoration bake: textures picked by index are uploaded synchronously first (DARNER_BAKE_TEXTURES_MS=0: not)"
                        );
                    }
                    BAKE_SERVED.store(0, Ordering::Relaxed);
                    PASS_BUDGET.set(Some((left, 2 << 30, true)));
                    served = self.heap_textures(bake_list, heap, host, Some(&mut sync));
                    PASS_BUDGET.set(None);
                }
                // Whatever the pass got to: the slots this very draw picks
                // from are what title memory holds (still uploading with
                // `BAKING`, on the bake's own list).
                if let Some(n) = self.bring_bake_sources(bake_list, p, heap, host, &mut sync, sources) {
                    note_bake_sources(frame, n);
                }
                crate::texture::BAKING.set(false);
                if bake_list.has_recorded_work() {
                    bake_list.close();
                    gpu.execute_sync_internal(bake_list);
                    bake_list.reset();
                } else if !sync.publish.is_empty() {
                    crate::host::settle_for_fence(crate::host::Settler::BakeOther);
                }
                for (index, handle, key) in sync.publish {
                    let _ = host.publish_uploaded_slot(index, handle, key);
                }
                host.texture_views_remade();
                host.texture_slots_flip();
                drop(sync.keep);
                if run_pass && served && exact {
                    BAKE_SERVED.store(host.texture_news().0 + 1, Ordering::Relaxed);
                }
                BAKED_MS.fetch_add(began.elapsed().as_millis() as u64, Ordering::Relaxed);
                return;
            }
            // Fallback when no host GPU list can be created (e.g. headless tests).
            crate::texture::BAKING.set(exact);
            self.flush_for_bake(list, host, None);
            crate::texture::BAKING.set(false);
            let left = bake_ms.saturating_sub(BAKED_MS.load(Ordering::Relaxed));
            if left == 0 {
                return;
            }
            if !first && exact {
                let (writes, noted) = host.texture_news();
                if !noted && BAKE_SERVED.load(Ordering::Relaxed) == writes + 1 {
                    return;
                }
            }
            EARLY_TEXTURE_PASSES[1].fetch_add(1, Ordering::Relaxed);
            PASS_BUDGET.set(Some((left, 2 << 30, true)));
            crate::texture::BAKING.set(exact);
            let _ = self.heap_textures(list, heap, host, None);
            crate::texture::BAKING.set(false);
            PASS_BUDGET.set(None);
            BAKED_MS.fetch_add(began.elapsed().as_millis() as u64, Ordering::Relaxed);
            return;
        }
        let budget = if first && early_ms > 0 {
            (early_ms, 64 << 20)
        } else {
            return;
        };
        EARLY_TEXTURE_PASSES[0].fetch_add(1, Ordering::Relaxed);
        PASS_BUDGET.set(Some((budget.0, budget.1, false)));
        let _ = self.heap_textures(list, heap, host, None);
        PASS_BUDGET.set(None);
    }

    /// The queue's side of the card accounting line
    /// (`crate::resource::card_accounting`, which says what the line
    /// holds): the slots that are due, by what their texture has on the
    /// card. Off unless `DARNER_CARD_ACCOUNTING=1`; then at the first pass
    /// that finds the card without room, and every five seconds after it.
    /// Nothing is made, uploaded or counted as used here. For 18,000 due
    /// slots: 18,000 looks at a title slot and at the texture it views, a
    /// lock each, some milliseconds of the thread that records the frame.
    fn card_accounting(
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
        frame: u64,
        room: bool,
    ) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("DARNER_CARD_ACCOUNTING").is_some_and(|v| v == "1")) {
            return;
        }
        // When the next line is due (0: none yet, the card has had room).
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let now = crate::host::now_ms().max(1);
        let next = NEXT.load(Ordering::Relaxed);
        // (With levels on demand the card may never be without room: the
        // lines then start with the first texture made that way.)
        let by_level = crate::tiles::STATS[4].load(Ordering::Relaxed) > 0;
        let due_now = if next == 0 { !room || by_level } else { now >= next };
        if !due_now || NEXT.compare_exchange(next, now + 5000, Ordering::Relaxed, Ordering::Relaxed).is_err() {
            return;
        }
        // Due slots; of them uploaded before; of them viewing nothing the
        // title fills; and the textures (each once) whose host copy is
        // alive, with their bytes on the card.
        let mut due = [0u64; 5];
        // Textures (each once) that never had a host copy, and ones whose
        // host copy was let go: where their memory is, and its bytes.
        let (mut never, mut gone) = (Vec::new(), Vec::new());
        let mut seen = std::collections::BTreeSet::new();
        for (index, uploaded) in host.texture_slots_all_due(frame) {
            due[0] += 1;
            due[1] += u64::from(uploaded);
            let state = match heap.handle(index).and_then(crate::descriptor::view) {
                Some(View::Placed(false, resource, desc)) if resource[0] != 1 => {
                    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                    match crate::resource::placed_known(address, &resource) {
                        Some(texture) => crate::resource::copy_state(texture),
                        // No title texture was made for it: the pass never
                        // got as far as making one.
                        None => Some((0, crate::resource::placed_bytes(&resource).unwrap_or(0), address)),
                    }
                }
                Some(View::Shader(object, _)) if crate::resource::title_fills(object as This) => {
                    crate::resource::copy_state(object as This)
                }
                _ => None,
            };
            let Some((state, bytes, memory)) = state else {
                due[2] += 1;
                continue;
            };
            if !seen.insert(memory) {
                continue;
            }
            match state {
                2 => {
                    due[3] += 1;
                    due[4] += bytes;
                }
                1 => gone.push((memory, bytes)),
                _ => never.push((memory, bytes)),
            }
        }
        crate::resource::card_accounting(room, due, never, gone);
    }

    /// The texture side of [`State::heap_buffers`]: textures the title fills
    /// itself (streamed pages, layout-library copies) whose views sit in the
    /// view heap are created (placed textures have no host texture until
    /// something reads them) and uploaded, as a table read would do, for
    /// shaders that pick them by a computed index. Within a budget of bytes
    /// per frame and in all; the rest waits for later lists and frames.
    /// The most recently written slots first (`TextureQueue::due`); slots
    /// draws read through tables are not in the queue.
    /// shortcut: uploaded once, and again only when the title rewrites the
    /// slot. A placed texture not all mapped yet is uploaded with what is
    /// there and looked at again (1, 2, 4, ... frames later, at most about
    /// a second): uploaded again when more of it is mapped. Pages mapped
    /// in place of others, and contents changed with no descriptor write,
    /// are missed (hook the page-mapping events for those).
    /// `DARNER_HEAP_TEXTURES=0` turns it off.
    fn heap_textures(
        &self,
        list: &HostList,
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
        mut sync: Option<&mut BakeSync>,
    ) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("DARNER_HEAP_TEXTURES").is_none_or(|v| v != "0")) {
            return true;
        }
        /// Marks this thread as the pass's while it runs
        /// (`crate::descriptor::IN_TEXTURE_PASS`).
        struct InPass(bool);
        impl Drop for InPass {
            fn drop(&mut self) {
                crate::descriptor::IN_TEXTURE_PASS.set(self.0);
            }
        }
        let _in_pass = InPass(crate::descriptor::IN_TEXTURE_PASS.replace(true));
        let entered = std::time::Instant::now();
        let mut memory = crate::host::host().and_then(|h| h.video_memory());
        // `DARNER_TEXTURE_STAGE_MB` sets it: a backlog of tens of thousands of
        // textures (a scene's first minutes) then drains in fewer frames.
        static PER_FRAME_MB: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
        let asked = *PER_FRAME_MB.get_or_init(|| {
            std::env::var("DARNER_TEXTURE_STAGE_MB").ok().and_then(|v| v.trim().parse::<u64>().ok())
        });
        let per_frame = match asked {
            Some(mb) => mb << 20,
            None => {
                let base = staging_budget_per_frame(memory.map(|[budget, ..]| budget));
                if crate::residency::limited_host_ram() {
                    base.min(128 << 20)
                } else {
                    base
                }
            }
        };
        static FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
        static SPENT: AtomicU64 = AtomicU64::new(0);
        let frame = crate::frame::current();
        if FRAME.swap(frame, Ordering::Relaxed) != frame {
            SPENT.store(0, Ordering::Relaxed);
        }
        // No more of them are made while the card has no room
        // (`resource::room`): by what is alive now, not by what was ever
        // staged (4 GB in all, after which later textures stayed empty for
        // the run). The ones nothing names any more are let go, which
        // makes room again: so the slots are still looked at (the pass
        // returned here, and a slot whose texture had been streamed out
        // kept its host copy for as long as the card was full).
        let mut room = crate::resource::room(memory);
        if !room {
            request_idle_reclaim();
        }
        // `DARNER_TEX_PARK=1`: card blocks are made only with room
        // (`crate::pool::park_card_room`); the bytes of whole copies let be
        // made this pass with no room (`PARK_PER_PASS`).
        let mut park_bytes = 0u64;
        if crate::pool::park_on() {
            crate::pool::park_card_room(room, memory);
            crate::pool::park_report(frame, memory);
        }
        crate::resource::quality::set_room(room);
        crate::resource::quality::report(frame);
        // Bytes uploaded by this pass since the card was last asked
        // whether it has room: asked again every 32 MiB (a pass may upload
        // 192 MB and more, and one asking a pass let the queue run some
        // 400 MB past its line while the world loaded: run 193).
        let mut since_asked = 0u64;
        if !room {
            HEAP_TEXTURES_FULL.fetch_add(1, Ordering::Relaxed);
            once!("textures picked by index: the card has no room for more; they wait");
        }
        let mut refused = 0;
        // Textures made from their small levels this pass for want of room
        // (`resource::make_small`), at most `SMALL_PER_PASS`.
        let mut small_made = 0u32;
        let baking = crate::texture::BAKING.get();
        let required = PASS_BUDGET.get().is_some_and(|(_, _, bake)| bake);
        let frame_pass = !required && !baking && sync.is_none();
        static CATCHUP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let catchup = *CATCHUP.get_or_init(|| std::env::var_os("DARNER_TEXTURE_CATCHUP").is_none_or(|v| v != "0"));
        // `DARNER_TEXTURE_CATCHUP_FULL=1` (off, under test): the catch-up also
        // while the card is past its line. Driving fast on a 12 GB card (#300),
        // the card stayed past it for minutes, so every pass kept the plain
        // 8 ms a frame and stopped at its time (170 of 172 passes in 5 s) with
        // 11,000 slots due, the oldest 8,700 frames late: roads not drawn,
        // trees white. Most of those slots bring textures already on the card
        // up to date, which needs no room.
        static CATCHUP_FULL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let catchup_full =
            *CATCHUP_FULL.get_or_init(|| std::env::var_os("DARNER_TEXTURE_CATCHUP_FULL").is_some_and(|v| v == "1"));
        // `DARNER_TEXTURE_CATCHUP_PRESSURED=1` (off): host memory pressure
        // does not hold the pass at its plain budget (a backlog then still
        // gets the larger cap and the catch-up bytes). Pressure was on in
        // 60-83 % of a route's periods at 1440p on 32 GB, and the waits "out
        // of time or bytes" reached seconds there.
        let pressured = crate::residency::pressured() && !crate::asked_for!("DARNER_TEXTURE_CATCHUP_PRESSURED");
        let vram_budget = memory.map(|[budget, ..]| budget);
        // With `DARNER_DUE_INDEX=1` (or `DARNER_TEXSPK_SHARED_CLOCK=1`) and
        // `DARNER_TEXSPK_PASS_MS` set, skip the queue prep and due snapshot
        // when this frame's pass time ceiling is already spent (even under
        // catch-up scaling), while still flipping views whose uploads
        // finished.
        if (crate::descriptor::host::due_index() || pass_clock::shared())
            && frame_pass
            && let Some(setting) = texspk_pass_setting()
            && PASS_FRAME.load(Ordering::Relaxed) == frame
        {
            let catching = catchup && (room || catchup_full) && !pressured;
            let max_cap = texspk_frame_cap_ms(setting, vram_budget, room || catching, pressured, catching);
            if PASS_FRAME_NANOS.load(Ordering::Relaxed) >= max_cap.saturating_mul(1_000_000) {
                pass_clock::AT_CAP.fetch_add(1, Ordering::Relaxed);
                before(1, || {
                    host.texture_views_remade();
                    host.texture_slots_flip();
                });
                return false;
            }
        }
        before(0, || {
            // Room again: the slots held back while the card was full are
            // due now (`full_card_pass`).
            if crate::resource::tex_residency_three() {
                // Texture residency mode 3: the textures made small for
                // want of room grow by the room eviction made (below the
                // target, which `room` does not see until the line), a
                // byte budget a frame, the most recently sampled first.
                crate::resource::tex_residency_grow(memory, frame);
                if room {
                    host.texture_slots_room(frame);
                }
            } else if room && crate::resource::tex_residency_on() {
                // Texture residency made the room: the textures made small
                // for want of room grow first, and more of them a pass,
                // then the slots held back are due.
                crate::resource::grow_small(GROW_PER_PASS_RESIDENCY);
                host.texture_slots_room(frame);
            } else if room {
                host.texture_slots_room(frame);
                // And the textures made small for want of room get their
                // levels, a part each pass (their copies are made at the
                // next pass; the queue asks for room every 32 MiB).
                crate::resource::grow_small(GROW_PER_PASS);
            } else if let Some(free) = crate::pool::texture_room().checked_sub(GROW_KEEP_FREE).filter(|&f| f > 0) {
                // No room on the card, but blocks of the texture pool that
                // are already the card's stand partly free (run lt6: 1.5 GB
                // of 4.5 GB, for minutes): copies grown there take no more
                // of it, and the small ones they replace go back there.
                crate::resource::grow_small(free.min(GROW_PER_PASS));
            }
            // Slots whose texture's memory the runtime mapped, unmapped or
            // wrote since the last pass are due again.
            host.texture_slots_remapped(frame);
            if baking {
                host.texture_slots_bake_written(frame);
            }
            host.texture_slots_short(frame);
        });
        before(1, || {
            // The slots of textures whose first level with memory (levels
            // on demand), or whose host copy for one with more levels,
            // changed since the last pass are made again from it; those
            // whose new view's upload has run are made from that.
            host.texture_views_remade();
            host.texture_slots_flip();
        });
        // And with room, the textures whose upload left a held level
        // without the card's memory are uploaded again.
        if room {
            before(0, || host.texture_slots_waiting(frame));
        }
        // With thin lists and `DARNER_THIN_UPLOAD_ORDER`: open from before
        // slots are taken out of the queue until the pass ends, so that a
        // submission claims the uploads it records ahead of a list that
        // reads a slot it took out (`crate::texture::hoist`).
        let mut hoisting = (!baking && crate::texture::hoist::on()).then(crate::texture::hoist::open);
        // (And what the queue knew of each, `known`: see `Tells`.)
        let (mut due, mut known, census) =
            before(2, || host.texture_slots_due_known(frame, if baking { 1 << 16 } else { 4096 }));
        if due.is_empty() {
            drop(hoisting.take());
        }
        // (Those that are due later after all that are due.)
        let on_time = due.len();
        if baking {
            before(2, || {
                let taken: std::collections::HashSet<u32> = due.iter().map(|&(index, _)| index).collect();
                static AHEAD: AtomicU64 = AtomicU64::new(u64::MAX);
                let again = AHEAD.swap(frame, Ordering::Relaxed) == frame;
                let (ahead, ahead_known, _) = host.texture_slots_due_known(frame + BAKE_AHEAD[usize::from(again)], 1 << 16);
                for (slot, knew) in ahead.into_iter().zip(ahead_known) {
                    if !taken.contains(&slot.0) {
                        due.push(slot);
                        known.push(knew);
                    }
                }
            });
        }
        // Texture residency mode 2: the slots of textures back from their
        // tiny copies go first, whatever the pass's time and bytes and the
        // card's room (`urgent`); those not due yet are asked again.
        let mut urgent: std::collections::HashSet<u32> = std::collections::HashSet::new();
        if crate::resource::tex_residency_two() && sync.is_none() {
            let wanted = crate::resource::tex_residency_urgent(host.id());
            if !wanted.is_empty() {
                let wanted_set: std::collections::HashSet<u32> = wanted.iter().copied().collect();
                let (mut first, mut first_known) = (Vec::new(), Vec::new());
                let (mut rest, mut rest_known) = (Vec::with_capacity(due.len()), Vec::with_capacity(due.len()));
                for (slot, knew) in due.drain(..).zip(known.drain(..)) {
                    if wanted_set.contains(&slot.0) && urgent.insert(slot.0) {
                        first.push(slot);
                        first_known.push(knew);
                    } else {
                        rest.push(slot);
                        rest_known.push(knew);
                    }
                }
                first.extend(rest);
                first_known.extend(rest_known);
                (due, known) = (first, first_known);
                let missed: Vec<u32> = wanted.into_iter().filter(|index| !urgent.contains(index)).collect();
                if !missed.is_empty() && crate::resource::tex_residency_three() {
                    // Mode 3: not found due (the remapping makes them due
                    // from the next frame, and a full queue may not hand
                    // them out at all): due now, and first.
                    let now = host.texture_slots_due_now(&missed, frame);
                    if !now.is_empty() {
                        let n = now.len();
                        for &(index, _) in &now {
                            urgent.insert(index);
                        }
                        let mut first: Vec<(u32, u64)> = now;
                        first.append(&mut due);
                        let mut first_known: Vec<_> = (0..n).map(|_| None).collect();
                        first_known.append(&mut known);
                        (due, known) = (first, first_known);
                    }
                    let still: Vec<u32> = missed.into_iter().filter(|index| !urgent.contains(index)).collect();
                    if !still.is_empty() {
                        crate::resource::tex_residency_urgent_again(host.id(), still);
                    }
                } else if !missed.is_empty() {
                    crate::resource::tex_residency_urgent_again(host.id(), missed);
                }
            }
        }
        HEAP_TEXTURES_WAITING.store(census[0], Ordering::Relaxed);
        for (count, now) in HEAP_TEXTURES_QUEUE.iter().zip(census) {
            count.store(now, Ordering::Relaxed);
        }
        if crate::bench::on() {
            HEAP_TEXTURES_CENSUS_PACE.store(frame.wrapping_add(1), Ordering::Release);
        }
        // Where the card's memory is, and what the due slots would need
        // (`DARNER_CARD_ACCOUNTING=1`; a line when the card first has no
        // room, and every five seconds after it).
        Self::card_accounting(heap, host, frame, room);
        // The frames in about four seconds, between 16 and 256: how long a
        // slot with nothing to upload waits at most for its next look. In
        // frames alone it was 120: four minutes at the opening cutscene's
        // half a frame per second, while the title streams by the clock.
        // (About a second before the runtime told of the memory it maps:
        // the looks are now only for what that does not tell.)
        static PASSED: AtomicU64 = AtomicU64::new(0);
        let now = crate::host::now_ms();
        let took = now.saturating_sub(PASSED.swap(now, Ordering::Relaxed)).max(1);
        let most = (4000 / took).clamp(16, 256);
        // What a table entry of a texture a shader samples says.
        let sampled = UsedResource {
            kind: ResourceType::Srv,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 8,
            user_data: 0,
            slot: 0,
        };
        // Also within a time per pass: the pass runs on a thread that
        // records the frame, and making and staging 192 MB of textures took
        // 1.6-2.2 s of each of the world's first twenty frames (run 20).
        // The rest waits for the next frames, as it does past the bytes.
        static SPAN_MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let span = std::time::Duration::from_millis(*SPAN_MS.get_or_init(|| {
            std::env::var("DARNER_TEXTURE_STAGE_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(250)
        }));
        // A backlog (a scene's first minutes: 22,000 slots due, 2-3 minutes of black
        // surfaces at 192 MB a frame) gets three times the bytes and the time until it
        // drains; `DARNER_TEXTURE_CATCHUP=0` keeps the plain budget.
        let catchup_active = catchup && on_time >= 1024 && (room || catchup_full) && !pressured;
        let (per_frame, span) = if catchup_active { (per_frame * 3, span * 3) } else { (per_frame, span) };
        // A run made early (`State::early_textures`) has a budget of its
        // own: its bytes on top of what the frame has spent so far.
        // (Not `most`: that is the longest wait between looks, used below.)
        let (span, bytes_at_most) = match PASS_BUDGET.get() {
            Some((ms, bytes, _)) => {
                (std::time::Duration::from_millis(ms), SPENT.load(Ordering::Relaxed).saturating_add(bytes))
            }
            None => (span, per_frame),
        };
        // Apply the shared frame ceiling after early-pass and catch-up budgets.
        // A bake samples its inputs immediately and cannot retry that draw.
        let bytes_at_most = if required || asked.is_some() {
            bytes_at_most
        } else {
            crate::residency::prefetch_limit(
                bytes_at_most,
                crate::residency::texture_pressured(),
                crate::residency::critical_commit(),
                crate::residency::limited_host_ram(),
                crate::texture::live_staging_bytes(),
            )
        };

        // A frame's runs of the pass (its own and the early ones, not those
        // before a bake) within `DARNER_TEXSPK_PASS_MS` together
        // ([`texspk_pass_ms`]); with `DARNER_TEXSPK_SHARED_CLOCK=1` against
        // the frame's total as the runs go ([`pass_clock`]).
        let mut clock = None;
        let span = match texspk_pass_setting() {
            Some(setting) if frame_pass => {
                if PASS_FRAME.swap(frame, Ordering::Relaxed) != frame {
                    // (The last frame's total into the 5-second line, and
                    // this frame's from 0.)
                    pass_clock::frame_ended();
                    // `auto`: the frame's baseline, once a frame
                    // ([`pass_auto`]); a run of this frame on another thread
                    // at this moment may still take the last frame's.
                    if setting == PassMs::Auto {
                        pass_auto::frame();
                    }
                }
                // (Past the line only with `DARNER_TEXTURE_CATCHUP_FULL=1`: the
                // catch-up's cap then, not the plain one.)
                let cap = texspk_frame_cap_ms(setting, vram_budget, room || catchup_active, pressured, catchup_active);
                let cap_ns = cap.saturating_mul(1_000_000);
                pass_clock::FRAME_CAP_NANOS.fetch_max(cap_ns, Ordering::Relaxed);
                let spent = PASS_FRAME_NANOS.load(Ordering::Relaxed);
                if spent >= cap_ns {
                    pass_clock::AT_CAP.fetch_add(1, Ordering::Relaxed);
                }
                // (From the run's start: the prep above counts too.)
                if pass_clock::shared() {
                    clock = Some(pass_clock::Run::new(frame, cap_ns, entered));
                }
                pass_span_left(span, cap, spent)
            }
            _ => span,
        };
        let began = std::time::Instant::now();
        let before_loop = began.duration_since(entered).as_nanos() as u64;
        HEAP_TEXTURE_REST[7].fetch_add(before_loop, Ordering::Relaxed);
        // The frame's pass, the early one, or the one before a bake.
        let kind = match PASS_BUDGET.get() {
            None => 0,
            Some((_, _, false)) => 1,
            Some((_, _, true)) => 2,
        };
        HEAP_TEXTURE_PASSES[kind].fetch_add(1, Ordering::Relaxed);
        if sync.is_none() {
            BAKE_SERVED.store(0, Ordering::Relaxed);
        }
        let mut served = true;
        let mut tells = Tells { host, told: Vec::with_capacity(Tells::BATCH), rechecks: Vec::new() };
        let mut claim_cache: std::collections::VecDeque<(usize, Option<crate::descriptor::host::TextureRecheck<'_>>)> =
            std::collections::VecDeque::new();
        use crate::descriptor::host::Told;
        // Slots another run of the frame works on are passed over
        // (`DARNER_TEX_PASS_CLAIM=1`, `crate::texture::claim`); let go
        // after `tells`, so what came of them is told first.
        let mut slot_claims = (frame_pass && crate::texture::claim::on())
            .then(|| crate::texture::claim::RunClaims::new(&crate::texture::claim::CLAIMS, std::ptr::from_ref(host) as usize));
        // `DARNER_REF_STATS`: the pages of the title's view heap the pass takes slots of (`crate::viewpages`).
        let page_census = ref_stats() && heap.handle(crate::viewpages::title_slots() - 1).is_some();
        for pos in 0..due.len() {
            let cached_claim = if claim_cache.front().is_some_and(|&(p, _)| p == pos) {
                claim_cache.pop_front().map(|(_, c)| c)
            } else {
                None
            };
            let (index, write) = due[pos];
            let knew = known[pos];
            let at_time = match clock.as_mut() {
                // The run's own time, and the frame's total against its cap.
                Some(clock) => {
                    let now = std::time::Instant::now();
                    now.duration_since(began) > span || clock.reached(now)
                }
                None => began.elapsed() > span,
            };
            let is_urgent = !urgent.is_empty() && urgent.contains(&index);
            if (at_time || SPENT.load(Ordering::Relaxed) >= bytes_at_most) && !is_urgent {
                HEAP_TEXTURE_PASSES[if at_time { 6 } else { 7 }].fetch_add(1, Ordering::Relaxed);
                if crate::stagetimes::on() {
                    for &(index, _) in &due[pos..] {
                        stage_saw(host, index, crate::stagetimes::standwait::BUDGET);
                    }
                }
                served = false;
                break;
            }
            let mark = if queue_batch() { host.texture_slot_write(index) } else { None };
            if !baking && sync.is_none() && mark == Some(0) {
                // Already left the queue (finished by a concurrent pass, read
                // through a table, made stale, or overwritten with a non-texture):
                // nothing to tell back (`TextureQueue::same` would drop it).
                continue;
            }
            if let Some(slot_claims) = slot_claims.as_mut()
                && !slot_claims.take(index)
            {
                continue;
            }
            outcome(slot_outcome::TAKEN);
            crate::stagetimes::standwait::took(std::ptr::from_ref(host) as usize, index);
            if page_census {
                crate::viewpages::note(crate::viewpages::PASS, crate::queue::presented(), index, 1);
            }
            // A placed texture whose memory is not mapped (not streamed in
            // yet, or streamed out again: the heap keeps tens of thousands
            // of such views) gets no host texture; looked at again soon (a
            // title writes a texture's view before its pages are mapped,
            // and the pass runs early in a frame). One of which some is
            // mapped (a texture streaming in: its smaller mips lie at the
            // start of its memory and arrive first) is uploaded with what
            // is there, and again when more is. (It was uploaded again
            // every 120 frames, changed or not; and asked by its first
            // page alone, one whose first page is the one missing counted
            // as not there.)
            // A slot uploaded whole is looked at again a few times
            // (`RECHECK_FRAMES`): the title writes a texture's view, and
            // may fill the texture's memory itself only afterwards, with
            // no descriptor write and nothing from the runtime to tell of
            // it. The host copy then kept what the memory held at the
            // first look for the rest of the run. The look reads 48 KiB
            // (all of the texture with `DARNER_FULL_FINGERPRINT=1`); only
            // a changed texture is uploaded again.
            // `DARNER_HEAP_RECHECK=0`: uploaded once, as before.
            // One found changed by such a look is looked at in the next frame
            // again: the textures left that change unnoticed are ones the
            // title paints all the time through another view of their pages
            // (all their blocks are shown at other addresses too), and each
            // was shown four frames late, over and over.
            let mut again_in = RECHECK_FRAMES[0];
            // The look count the upload's next look starts from ([`PAINTED`]).
            let mut looks_next = 0;
            // What the queue knew of it when the slots due were taken, while
            // its marks say it holds the write handed out still; else (or with
            // `DARNER_QUEUE_BATCH=0`) asked now.
            let checked = match mark {
                Some(cur) if cur == write => knew,
                Some(0) => None,
                _ => rest(0, || host.texture_slot_checked(index)),
            };
            if let Some(expected @ (at, len, print, looks, uploaded)) = checked {
                // An ordinary pass can leave a recheck to another pass.
                // Bakes must record their own inputs before sampling them.
                if frame_pass && queue_batch() {
                    let claim = match cached_claim {
                        Some(claim) if mark == Some(write) && knew == Some(expected) => claim,
                        other => {
                            drop(other);
                            if claim_cache.is_empty() && mark == Some(write) && knew == Some(expected) {
                                let mut cands = Vec::with_capacity(Tells::BATCH);
                                let mut cand_pos = Vec::with_capacity(Tells::BATCH);
                                cands.push((index, write, expected));
                                cand_pos.push(pos);
                                let look_end = (pos + 1 + Tells::BATCH * 2).min(due.len());
                                for j in (pos + 1)..look_end {
                                    if cands.len() >= Tells::BATCH {
                                        break;
                                    }
                                    if let Some(exp) = known[j] {
                                        let (idx, w) = due[j];
                                        if host.texture_slot_write(idx) == Some(w) {
                                            cands.push((idx, w, exp));
                                            cand_pos.push(j);
                                        }
                                    }
                                }
                                let mut claims = host.claim_texture_rechecks(&cands, frame).into_iter();
                                let first = claims.next().flatten();
                                for (j, claim) in cand_pos.into_iter().skip(1).zip(claims) {
                                    claim_cache.push_back((j, claim));
                                }
                                first
                            } else {
                                host.claim_texture_recheck(index, write, frame, expected)
                            }
                        }
                    };
                    let Some(claim) = claim else {
                        continue;
                    };
                    tells.rechecks.push(claim);
                }
                let looked = timed(0, || crate::texture::fingerprint(at, len));
                if looked == print {
                    HEAP_TEXTURES_RECHECKED[0].fetch_add(1, Ordering::Relaxed);
                    outcome(slot_outcome::UNCHANGED);
                    let next = if looks == PAINTED && painted_every() > 0 {
                        Some((painted_every(), PAINTED))
                    } else {
                        RECHECK_FRAMES.get(usize::from(looks) + 1).map(|&wait| (wait, looks + 1))
                    };
                    tells.tell(index, write, match next {
                        Some((wait, looks)) => Told::Recheck(frame + wait, (at, len), print, looks, uploaded),
                        None => Told::Done(None),
                    });
                    continue;
                }
                if recheck_soon() {
                    again_in = 1;
                }
                if painted_every() > 0 {
                    (again_in, looks_next) = (painted_every(), PAINTED);
                    painted_at(at);
                }
                let n = HEAP_TEXTURES_RECHECKED[1].fetch_add(1, Ordering::Relaxed);
                if n < 200 || n.is_multiple_of(1000) {
                    // Whether its pages are the title's at other addresses
                    // too: what is written there is told of there alone.
                    let elsewhere = crate::inplace::shown_elsewhere(at as usize & !0xffff, (at + len) as usize);
                    let first = heap.handle(index).and_then(crate::descriptor::view).map_or(0, |view| match view {
                        View::Placed(false, _, desc) => crate::resource::first_mip(&desc),
                        _ => 0,
                    });
                    tracing::warn!(
                        first_level = first,
                        blocks_shown_elsewhere = elsewhere.len(),
                        slot = index,
                        address = format_args!("{at:#x}"),
                        bytes = len,
                        frames_after_upload = frame.saturating_sub(uploaded),
                        looks,
                        changed = n + 1,
                        "a texture picked by index changed after its upload with nothing to tell of it: uploaded again"
                    );
                }
            }
            let mut partly = None;
            let mut there = None;
            let mut placed_len = 1u64;
            let mut is_texture = false;
            let mut first_upload = false;
            // A placed texture's memory, for `DARNER_STREAM_STAGES` ([`stage_served`]).
            let mut stage_memory = None;
            // The view the slot holds now, read once for the looks below.
            let (held, held_key) = rest(1, || {
                heap.handle(index).and_then(|handle| host.prepare_texture_slot(index, handle))
                    .map_or((None, None), |(view, key)| (Some(view), Some(key)))
            });
            if let Some(View::Placed(false, resource, desc)) = &held && resource[0] != 1 {
                is_texture = true;
                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                let first = crate::resource::first_mip(desc);
                let len = crate::resource::placed_bytes_from(resource, first).unwrap_or(1);
                placed_len = len;
                stage_memory = Some((address, len));
                let mapped = timed(1, || crate::texture::mapped_bytes(address as *const u8, len as usize));
                if mapped == 0 {
                    HEAP_TEXTURES_AWAY.fetch_add(1, Ordering::Relaxed);
                    outcome(slot_outcome::AWAY);
                    stage_saw(host, index, crate::stagetimes::standwait::UNMAPPED);
                    // Streamed out: what the slot showed is let go.
                    rest(0, || host.texture_slot_gone(index));
                    tells.tell(index, write, Told::Later(frame, most));
                    continue;
                }
                rest(0, || host.texture_slot_here(index));
                there = Some(mapped);
                if mapped < len {
                    if mapped <= rest(0, || host.texture_slot_mapped(index)) {
                        HEAP_TEXTURES_PARTLY[0].fetch_add(1, Ordering::Relaxed);
                        outcome(slot_outcome::NO_MORE);
                        stage_saw(host, index, crate::stagetimes::standwait::PARTLY);
                        tells.tell(index, write, Told::Later(frame, most));
                        continue;
                    }
                    if !crate::texture::committed(address as *const u8, 1) {
                        HEAP_TEXTURES_PARTLY[2].fetch_add(1, Ordering::Relaxed);
                    }
                    partly = Some(mapped);
                }
            } else if let Some(View::Shader(object, _)) = &held
                && let Some(len) = crate::resource::object_texture_bytes(*object as This)
            {
                placed_len = len.max(1);
            }
            // A texture object the host renders to or writes holds the
            // host's own contents: nothing to bring up to date, and this
            // pass is no use of it (its host copy is made when something
            // uses it, and its slots then: `descriptor::make_waiting`).
            if let Some(View::Shader(object, _)) = held
                && crate::resource::buffer_bytes(object as This).is_none()
            {
                if !crate::resource::title_fills(object as This) {
                    outcome(slot_outcome::NOTHING);
                    HEAP_TEXTURE_NOTHING[0].fetch_add(1, Ordering::Relaxed);
                    tells.tell(index, write, Told::Done(None));
                    continue;
                }
                is_texture = true;
                placed_len = crate::resource::texture_bytes(object as This).unwrap_or(1);
            }
            // From here on a host texture is made: not without room. The
            // slot stays due.
            // Not so a slot already made from this very view: its host
            // texture exists, and uploading it again takes none of the
            // card's memory. It was refused all the same, so a texture the
            // title filled after its first upload kept its empty host copy
            // from the moment the card reached the line, which is the first
            // world frame in eight launches of nine: the same slots were
            // found changed again at every pass and never uploaded (run
            // 179: 33,000 such findings), and the main character's face
            // had its colour only in the launches that entered the world
            // under the line. `DARNER_REUPLOAD_WHEN_FULL=0`: refused, as
            // before.
            if !room && is_texture {
                let made = rest(1, || heap.handle(index).is_some_and(|handle| host.texture_slot_made_from(index, handle)));
                let has_its_texture = reupload_when_full() && made;
                if !has_its_texture {
                    // A slot with no host texture at all is the black face:
                    // `reupload_when_full` cannot help it. Admit a bounded
                    // number of first uploads just over the line, up to the
                    // hard 80% ceiling that keeps the target/buffer reserves.
                    let reserve = placed_len;
                    // With `DARNER_TEX_PARK=1`, a slot admitted when `!room`
                    // lands in PC shared GPU memory if no card hole fits. Hold
                    // it back once both card and parked pools are at their
                    // memory ceilings so we never push shared GPU memory / RAM
                    // into driver or title OOM.
                    let park_room = !crate::pool::park_on() || rest(6, || crate::pool::park_has_room(reserve));
                    let visible = crate::sampled::sampled_lately(index, 120).unwrap_or(true);
                    if visible && park_room && rest(6, || crate::resource::room_for_first_upload(memory, reserve)) {
                        let has_commit = rest(6, || crate::residency::admit_texture_pass(required));
                        match first_upload_reserve(reserve, memory, has_commit) {
                            WindowAdmission::Admitted => first_upload = true,
                            WindowAdmission::Full => {}
                            WindowAdmission::CommitDeferred => {
                                stage_saw(host, index, crate::stagetimes::standwait::STAGING);
                                served = false;
                                break;
                            }
                        }
                    }
                    // Not admitted whole: the texture is made from its small
                    // levels instead of waiting (`resource::make_small`), so
                    // its slot shows it, blurred, not the neutral texture or
                    // the texture it showed before; it grows when there is
                    // room (`resource::grow_small`).
                    // A texture evicted to its tiny copy by texture
                    // residency: that copy is made whatever the room (it
                    // is tiny), so that its slots let the whole one go.
                    // (Mode 2: one back from its tiny copy likewise, whole.)
                    let tiny = !first_upload
                        && (is_urgent || crate::resource::tex_residency_watching()
                        && match &held {
                            Some(View::Shader(object, _)) => crate::resource::tex_residency_evicted(*object as This),
                            Some(View::Placed(false, resource, desc)) if resource[0] != 1 => rest(1, || {
                                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                                crate::resource::texture_at(address, resource)
                                    .is_some_and(crate::resource::tex_residency_evicted)
                            }),
                            _ => false,
                        });
                    // `DARNER_TEX_PARK=1`: never made small. Its whole copy
                    // is made now, in a card hole or else in the PC's memory
                    // (`crate::pool::park_on`), within a pass's bytes.
                    // (The texture admitted: its bytes are weighed as the
                    // copy will have them, less what `DARNER_TEXTURE_QUALITY`
                    // cuts.)
                    let admitted = if first_upload || tiny || !crate::pool::park_on() || !park_room {
                        None
                    } else if park_bytes >= PARK_PER_PASS {
                        PARK_PASS_FULL.fetch_add(1, Ordering::Relaxed);
                        None
                    } else {
                        match &held {
                            Some(View::Shader(object, _)) => {
                                let object = *object as This;
                                rest(1, || crate::resource::park_admit(object).then_some(object))
                            }
                            Some(View::Placed(false, resource, desc)) if resource[0] != 1 => rest(1, || {
                                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                                crate::resource::texture_at(address, resource).filter(|&t| crate::resource::park_admit(t))
                            }),
                            _ => None,
                        }
                    };
                    let pass_full = !first_upload && !tiny && crate::pool::park_on() && park_room && park_bytes >= PARK_PER_PASS;
                    // Nothing it could weigh, or not parkable: made all the
                    // same, never held (`PARK_THROUGH`).
                    let through = !first_upload && !tiny && crate::pool::park_on() && park_room && !pass_full && admitted.is_none();
                    if through {
                        PARK_THROUGH.fetch_add(1, Ordering::Relaxed);
                        park_bytes += placed_len;
                    }
                    let parked = admitted.is_some() || through;
                    if let Some(texture) = admitted {
                        park_bytes += crate::resource::quality::scaled_len(texture, placed_len);
                    }
                    let small = !first_upload
                        && !tiny
                        && !parked
                        && !crate::pool::park_on()
                        && if small_made >= SMALL_PER_PASS {
                            crate::resource::SMALL_WHY[7].fetch_add(1, Ordering::Relaxed);
                            false
                        } else if !crate::resource::small_room(memory) {
                            crate::resource::SMALL_WHY[8].fetch_add(1, Ordering::Relaxed);
                            false
                        } else {
                            match held {
                                Some(View::Shader(object, _)) => rest(1, || crate::resource::make_small(object as This)),
                                // A texture placed in the title's heap (what
                                // the title streams in, a face's skin among
                                // them): its resource, as `placed_texture`
                                // finds it.
                                Some(View::Placed(false, resource, desc)) if resource[0] != 1 => rest(1, || {
                                    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                                    crate::resource::texture_at(address, &resource).is_some_and(crate::resource::make_small)
                                }),
                                ref other => {
                                    crate::resource::SMALL_WHY[9].fetch_add(1, Ordering::Relaxed);
                                    let kind = match other {
                                        None => 0,
                                        Some(View::Placed(false, ..)) => 1,
                                        Some(View::Unordered(..) | View::Placed(true, ..)) => 2,
                                        Some(_) => 3,
                                    };
                                    crate::resource::SMALL_NO_VIEW[kind].fetch_add(1, Ordering::Relaxed);
                                    false
                                }
                            }
                        };
                    if small {
                        small_made += 1;
                    } else if pass_full {
                        // Not held back for seconds: due again at the next
                        // pass, which lets the next bytes be made.
                        stage_saw(host, index, crate::stagetimes::standwait::BUDGET);
                        break;
                    } else if !first_upload && !tiny && !parked {
                        refused += 1;
                        SLOTS_HELD.fetch_add(1, Ordering::Relaxed);
                        outcome(slot_outcome::HELD);
                        stage_saw(host, index, crate::stagetimes::standwait::NO_ROOM);
                        if full_card_pass() {
                            // Held back for the frames of about four seconds
                            // (`most`), or until the card has room; the pass
                            // goes on, within a count that bounds one pass.
                            tells.tell(index, write, Told::Held(frame + most));
                            if refused > 1024 {
                                break;
                            }
                        } else if refused > 256 {
                            break;
                        }
                        continue;
                    }
                    let n = if first_upload { HEAP_TEXTURES_FIRST_FULL.fetch_add(1, Ordering::Relaxed) + 1 } else { 0 };
                    if n == 1 || n > 0 && n.is_multiple_of(250) {
                        tracing::info!(
                            so_far = n,
                            slot = index,
                            bytes = reserve,
                            "a first host texture was admitted just over the room line (black face fix)"
                        );
                    }
                } else {
                    let n = HEAP_TEXTURES_REUPLOADED_FULL.fetch_add(1, Ordering::Relaxed) + 1;
                    if n == 1 || n.is_multiple_of(500) {
                        tracing::info!(
                            so_far = n,
                            slot = index,
                            "a texture already on the card is brought up to date although the card has no room for new ones"
                        );
                    }
                }
            }
            // Gate new host texture creation / staging on commit reserve after
            // `mapped == 0` reclamation (`texture_slot_gone`) has run, and
            // before mirroring a slot to an unuploaded texture.
            if !first_upload && !rest(6, || crate::residency::admit_texture_pass(required)) {
                stage_saw(host, index, crate::stagetimes::standwait::STAGING);
                served = false;
                break;
            }
            // A slot that shows the texture by an earlier view of it (one
            // from another level) goes on doing so until the upload of what
            // the new one shows has run.
            let sync_bake = sync.is_some();
            // `DARNER_TEX_PARK=2`: a texture whose host copy was moved whole
            // likewise: the slot holds the old copy and shows it until the
            // new one's upload has run (made from this very record, so made
            // again by force then: `texture_slot_flip_moved`). Made at once,
            // it showed the new copy's piece before its bytes were in: what
            // the piece held before, another texture's (run p2-park2).
            let moved = !baking
                && !sync_bake
                && crate::pool::park_on()
                && match &held {
                    Some(View::Shader(object, _)) => crate::resource::park_moved(*object as This),
                    Some(View::Placed(false, resource, desc)) if resource[0] != 1 => rest(1, || {
                        let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                        crate::resource::texture_at(address, resource).is_some_and(crate::resource::park_moved)
                    }),
                    _ => false,
                };
            let shows_other = moved
                || !baking
                    && !sync_bake
                    && crate::resource::held_only()
                    && rest(1, || heap.handle(index).is_some_and(|handle| host.texture_slot_shows_other(index, handle)));
            // A slot that shows nothing of it yet, or something else, shows it
            // when the upload has run too.
            let late = !shows_other
                && !baking
                && !sync_bake
                && crate::descriptor::host::show_after()
                && rest(1, || heap.handle(index).is_some_and(|handle| !host.texture_slot_made_from(index, handle)));
            let (view, upload_key) = timed(6, || {
                if sync_bake {
                    match heap.handle(index).and_then(|handle| host.prepare_texture_slot(index, handle)) {
                        Some((view, key)) => (Some(view), Some(key)),
                        None => (None, None),
                    }
                } else if shows_other || late {
                    // The view read at the start of this slot's turn (read
                    // again, the views' table was asked twice a slot).
                    (held, held_key)
                } else {
                    (heap.handle(index).and_then(|handle| host.mirror(index, handle, true)), None)
                }
            });
            let bake_key = if sync_bake { upload_key } else { None };
            // (`nothing`: the slot has nothing to bring up to date.)
            let at_once = |nothing: bool| {
                if (late || bake_key.is_some()) && let Some(handle) = heap.handle(index) {
                    HEAP_TEXTURE_NOTHING[3].fetch_add(u64::from(nothing), Ordering::Relaxed);
                    shown(0, || {
                        let _ = host.mirror(index, handle, true);
                    });
                }
            };
            let placed = timed(6, || view.as_ref().and_then(crate::descriptor::host::placed_texture));
            if crate::residency::upload_refused() {
                stage_saw(host, index, crate::stagetimes::standwait::STAGING);
                served = false;
                break;
            }
            let resource = match placed.as_ref().or(view.as_ref()) {
                Some(&View::Shader(resource, _)) => resource as This,
                _ => {
                    at_once(true);
                    outcome(slot_outcome::NOTHING);
                    HEAP_TEXTURE_NOTHING[1].fetch_add(1, Ordering::Relaxed);
                    tells.tell(index, write, Told::Done(None));
                    continue;
                }
            };
            // `DARNER_TEX_PARK_CHECK=1`: a slot made at once from a copy no
            // upload has filled yet is counted (the park's line).
            if !shows_other && !late && park_check() {
                crate::resource::park_check_at_once(resource);
            }
            // A view over a texture the host copied into takes its levels
            // from it first (`crate::texture::seed_later`).
            crate::texture::seed_pending(list, resource);
            let Ok(texture) = timed(5, || crate::resource::host_resource_for_upload(resource)) else {
                stage_saw(host, index, crate::stagetimes::standwait::STAGING);
                served = false;
                break;
            };
            if crate::residency::upload_refused() {
                stage_saw(host, index, crate::stagetimes::standwait::STAGING);
                served = false;
                break;
            }
            let title_fills = rest(6, || texture.is_some_and(crate::texture::title_written));
            if !title_fills {
                at_once(true);
                // a render target, a depth or unordered access texture: the host's own
                outcome(slot_outcome::NOTHING);
                HEAP_TEXTURE_NOTHING[2].fetch_add(1, Ordering::Relaxed);
                tells.tell(index, write, Told::Done(None));
                continue;
            }
            // A texture that has a staging buffer now is one draws read
            // through a table: they upload it, and check it at every
            // submission that samples it.
            let tabled = rest(6, || crate::texture::is_staged(resource));
            // The host copy holds these very bytes: nothing to upload.
            let first = match (&placed, &view) {
                (Some(_), Some(View::Placed(_, _, desc))) => crate::resource::first_mip(desc),
                _ => 0,
            };
            let same = !tabled && timed(2, || crate::texture::unchanged(resource, first));
            if same {
                HEAP_TEXTURES_SAME.fetch_add(1, Ordering::Relaxed);
                outcome(slot_outcome::SAME);
                stage_saw(host, index, crate::stagetimes::standwait::SAME);
                stage_served(host, index, checked.is_some(), || stage_memory.or_else(|| crate::texture::title_span(resource, first)));
                if let (Some(sync), Some(key), Some(handle)) = (sync.as_deref_mut(), bake_key, heap.handle(index)) {
                    if let Some(copy) = crate::resource::host_copy(resource) {
                        sync.keep.push(copy);
                    }
                    sync.publish.push((index, handle, key));
                } else {
                    if shows_other && let Some(handle) = heap.handle(index) {
                        shown(2, || {
                            let _ = host.mirror(index, handle, true);
                        });
                    }
                    // Its bytes are in, or on the way there in a list before.
                    if late && texture.is_some_and(crate::pool::fresh) && !crate::texture::ahead::there(resource) {
                        if let (Some(handle), Some(key)) = (heap.handle(index), upload_key) {
                            shown(1, || host.texture_slot_show_after(list, index, handle, key));
                        }
                    } else {
                        at_once(false);
                    }
                }
                let again = partly.map(|mapped| (frame + 1, mapped));
                let memory = rest(2, || {
                    let memory = if again.is_none() && heap_recheck() { crate::texture::title_span(resource, first) } else { None };
                    memory.map(|(at, len)| (at, len, crate::texture::fingerprint(at, len)))
                });
                tells.tell(index, write, match memory {
                    Some((at, len, print)) => {
                        let (wait, looks) = first_look(at, again_in, looks_next);
                        Told::Recheck(frame + wait, (at, len), print, looks, frame)
                    }
                    None => Told::Done(again),
                });
                continue;
            }
            // The first upload of a texture no list has used: on a queue of
            // its own, and the slot shows it as soon as that has run.
            let ahead = if late && !tabled && texture.is_some_and(crate::pool::fresh) {
                rest(3, || {
                    crate::texture::ahead::take(resource, first, there.filter(|_| partly.is_none()).unwrap_or(u64::MAX))
                })
            } else {
                None
            };
            if let Some(ahead) = &ahead {
                use crate::texture::ahead::Taken;
                let (Taken::New(job) | Taken::Known(job)) = ahead;
                rest(3, || {
                    if let (Some(handle), Some(key)) = (heap.handle(index), upload_key) {
                        host.texture_slot_show_ahead(job, index, handle, key);
                    }
                    if let Taken::New(job) = ahead {
                        crate::texture::ahead::send(job);
                    }
                });
            }
            if ahead.is_none() && crate::residency::upload_refused() {
                stage_saw(host, index, crate::stagetimes::standwait::STAGING);
                served = false;
                break;
            }
            let late = late && ahead.is_none();
            let _ = crate::residency::take_staging_deferred();
            if let Some(view) = &view
                && ahead.is_none()
            {
                // (What was found mapped of it a moment ago is not asked
                // again, unless the host copy may need more.)
                crate::texture::PICKING.set(Some(there.filter(|_| partly.is_none()).unwrap_or(u64::MAX)));
                timed(3, || readable(list, sampled.kind, view));
                crate::texture::PICKING.set(None);
            }
            // A failed or deferred staging allocation leaves this slot due.
            // Publishing it or marking it served would lose the only retry for
            // some materials.
            if ahead.is_none()
                && (crate::residency::take_staging_deferred() || crate::residency::upload_refused())
            {
                stage_saw(host, index, crate::stagetimes::standwait::STAGING);
                served = false;
                break;
            }
            if let (Some(sync), Some(key), Some(handle)) = (sync.as_deref_mut(), bake_key, heap.handle(index)) {
                if let Some(copy) = crate::resource::host_copy(resource) {
                    sync.keep.push(copy);
                }
                sync.publish.push((index, handle, key));
            }
            if moved && let (Some(handle), Some(key)) = (heap.handle(index), upload_key) {
                crate::resource::PARK_CHECK[crate::resource::CHECK_DEFERRED].fetch_add(1, Ordering::Relaxed);
                shown(2, || host.texture_slot_flip_moved(list, index, handle, key));
            } else if shows_other && let (Some(handle), Some(key)) = (heap.handle(index), upload_key) {
                shown(2, || host.texture_slot_flip(list, index, handle, key));
            }
            if late && let (Some(handle), Some(key)) = (heap.handle(index), upload_key) {
                shown(1, || host.texture_slot_show_after(list, index, handle, key));
            }
            #[cfg(feature = "diagnostics")]
            if crate::book::on()
                && let Some(texture) = texture.filter(|t| crate::pool::fresh(t))
            {
                use windows::core::Interface;
                let raw = texture.as_raw() as usize;
                let asked = crate::host::submissions();
                list.defer_host(move || {
                    let (started, finished) = crate::host::submissions();
                    crate::book::note(raw, || {
                        format!(
                            "; upload for slot {index} recorded at submissions {asked:?}, sent as submission {started} (finished {finished}) at {:.3} s",
                            crate::host::now_ms() as f64 / 1e3
                        )
                    });
                });
            }
            // A texture view the host refuses removes the device: name it.
            static GONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !GONE.load(Ordering::Relaxed)
                && let Some(why) = rest(6, crate::descriptor::host::device_removed)
            {
                GONE.store(true, Ordering::Relaxed);
                let text: String = format!("{view:?}").chars().take(300).collect();
                tracing::error!(why, slot = index, "the host device went while textures picked by index were made ready; last: {text}");
                crate::host::log_removal_context();
                return false;
            }
            let (bytes, whole) = rest(5, || crate::texture::staged(resource, there.is_none())).unwrap_or((0, true));
            // Not all of it there: looked at again next frame, and from
            // then on as a slot with nothing new (a placed texture: until
            // more of it is mapped; a texture object at an address the
            // title mapped: again in 120 frames, as before).
            let again = match partly {
                Some(mapped) => Some((frame + 1, mapped)),
                None => (!whole).then_some((frame + 120, 0)),
            };
            if again.is_some() {
                HEAP_TEXTURES_PARTLY[1].fetch_add(1, Ordering::Relaxed);
            }
            if tabled {
                // Nothing was staged here, so nothing is counted or spent,
                // and the staging buffer stays: taking it away made the
                // next draw that reads the texture through a table stage,
                // detile and upload all of it once more.
                HEAP_TEXTURES_TABLED.fetch_add(1, Ordering::Relaxed);
                outcome(slot_outcome::TABLED);
                tells.tell(index, write, Told::Done(again));
                continue;
            }
            // Uploaded: the list holds the staging buffer until it has run;
            // a table read, or the next look at a texture not all mapped
            // yet, makes it anew. (Kept for those until now: every partly
            // streamed texture of the heap held a staging buffer of its full
            // size for good.)
            outcome(if ahead.is_some() { slot_outcome::AHEAD } else { slot_outcome::LISTED });
            stage_saw(host, index, crate::stagetimes::standwait::HANDED);
            stage_served(host, index, checked.is_some(), || stage_memory.or_else(|| crate::texture::title_span(resource, first)));
            // Run when the submission carrying the list has (an upload ahead: `texture::ahead`).
            if ahead.is_none()
                && let Some(handed) = crate::stagetimes::handed(bytes)
            {
                list.defer_host(move || handed.carry(crate::host::submissions().0));
            }
            let staged_fingerprint = rest(2, || {
                let memory = if again.is_none() && heap_recheck() { crate::texture::staged_memory(resource) } else { None };
                memory.map(|(at, len)| (at, len, crate::texture::fingerprint(at, len)))
            });
            rest(6, || crate::texture::unstage(resource));
            SPENT.fetch_add(bytes, Ordering::Relaxed);
            since_asked += bytes;
            if first_upload || (room && since_asked >= 32 << 20) {
                since_asked = 0;
                // The next first-upload check and its window use this same budget sample.
                (memory, room) = rest(6, || {
                    let current = crate::host::host().and_then(|h| h.video_memory());
                    (current, crate::resource::room(current))
                });
                if crate::pool::park_on() {
                    crate::pool::park_card_room(room, memory);
                }
            }
            HEAP_TEXTURE_BYTES.fetch_add(bytes, Ordering::Relaxed);
            HEAP_TEXTURES.fetch_add(1, Ordering::Relaxed);
            tells.tell(index, write, match staged_fingerprint {
                // Whole and uploaded: looked at again (see above).
                Some((at, len, print)) => {
                    let (wait, looks) = first_look(at, again_in, looks_next);
                    Told::Recheck(frame + wait, (at, len), print, looks, frame)
                }
                None => Told::Done(again),
            });
        }
        // Told before anything after the loop looks at the queue.
        tells.flush();
        if let Some(mut slot_claims) = slot_claims.take() {
            slot_claims.release();
            crate::texture::claim::PASSED.fetch_add(slot_claims.passed, Ordering::Relaxed);
        }
        if sync.is_none() && baking && served {
            BAKE_SERVED.store(host.texture_news().0 + 1, Ordering::Relaxed);
        }
        let took = began.elapsed().as_nanos() as u64;
        HEAP_TEXTURE_NANOS[4].fetch_add(took, Ordering::Relaxed);
        HEAP_TEXTURE_PASSES[3 + kind].fetch_add(took, Ordering::Relaxed);
        // (From the two readings above: no clock read of its own, and
        // nothing with the record off.)
        if crate::bench::on() {
            TEX_PASS[0].fetch_add(before_loop.saturating_add(took), Ordering::Relaxed);
            TEX_PASS[1].fetch_add(1, Ordering::Relaxed);
        }
        if let Some(clock) = clock {
            // (What the loop has not added yet.)
            clock.end(before_loop.saturating_add(took));
        } else if frame_pass && texspk_pass_ms().is_some() {
            PASS_FRAME_NANOS.fetch_add(took, Ordering::Relaxed);
        }
        served
    }

    /// For the frame listing, after a dropped dispatch's line: its group
    /// counts and the compute root arguments it was recorded with (root
    /// constants as hex dwords, root views with the title buffer they
    /// point into). A program that does not translate has no bindings to
    /// list; these say which memory it would have read and written (the
    /// ray-tracing structure builder passes its buffers this way).
    #[cfg(feature = "diagnostics")]
    fn list_dropped_roots(&self, groups: [u32; 3]) {
        crate::capture::op(0, || {
            use std::fmt::Write;
            let [x, y, z] = groups;
            let mut text = format!("  its roots ({x}x{y}x{z}):");
            for (slot, root) in self.compute.iter().enumerate() {
                match root {
                    Root::None => {}
                    Root::Table(a) => {
                        let _ = write!(text, " {slot}=table {a:#x}");
                    }
                    Root::Constants(v) => {
                        let _ = write!(text, " {slot}=constants {:x?}", &v[..v.len().min(48)]);
                    }
                    Root::View(a) => {
                        let _ = write!(text, " {slot}=view {a:#x}");
                        match crate::shadow::extent(*a) {
                            Some((start, len)) => {
                                let _ = write!(text, " in buffer {start:#x}+{len:#x}");
                            }
                            None => text.push_str(" in no buffer"),
                        }
                    }
                }
            }
            text
        });
    }

    /// Runs a dispatch on the host.
    pub(crate) fn dispatch(&mut self, list: &HostList, x: u32, y: u32, z: u32, flags: u32) {
        // It may write the arguments a window holds clamped.
        self.window = None;
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            crate::pipeline::note_drop(self.pipeline as This);
            return;
        }
        // The ray-tracing structure builder's stages run all or none.
        if crate::pipeline::is_builder(self.pipeline as This) && !crate::pipeline::builder_runs() {
            SKIPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            {
                crate::pipeline::note_why("a stage of the ray-tracing structure builder, which is off".to_owned());
                self.list_dropped_roots([x, y, z]);
            }
            return;
        }
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            once!(
                pipeline = format_args!("{:#x}", self.pipeline),
                "a dispatch without a host pipeline dropped"
            );
            not_run(self.pipeline as This);
            if let Some(shaders) = crate::pipeline::refused(self.pipeline as This) {
                crate::indirect::direct::guard(&shaders);
            }
            #[cfg(feature = "diagnostics")]
            {
                crate::pipeline::note_drop(self.pipeline as This);
                self.list_dropped_roots([x, y, z]);
            }
            return;
        };
        if !p.compute {
            once!("a dispatch with a graphics pipeline");
            return;
        }
        if self.sky_miss_left_out(p) {
            self.clear_miss_image(list, p);
            return;
        }
        // Our barriers for the dispatch wait for it (`DARNER_BARRIER_BATCH`).
        let _queue = crate::barstat::queue_here();
        if !self.bind(list, p, true) {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            crate::indirect::ported_core::writer_dropped(|| format!("a dispatch of {} that could not be bound", p.name));
            // A stage of the structure builder that cannot be bound is a
            // dropped stage: the others stop too.
            if crate::pipeline::is_builder(self.pipeline as This) {
                crate::pipeline::builder_rests("one of its dispatches could not be bound");
            }
            return;
        }
        crate::hwrt::census::used(p);
        #[cfg(feature = "diagnostics")]
        list.note_op(|| self.op_text(format!("dispatch {x}x{y}x{z}"), true));
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_builder(self.pipeline as This) {
            crate::capture::op(list as *const _ as usize, || format!("builder {}", p.name));
            self.list_dropped_roots([x, y, z]);
        }
        // Counted in threads: whole groups of them, and the program is told
        // how many of the last one run, where it asks (its `bind` set that to
        // all of them).
        let size = (flags & THREAD_DIMENSIONS != 0 && thread_dimensions())
            .then(|| p.stages.first().and_then(|s| s.translated().threads))
            .flatten();
        let threads = [x, y, z];
        let [x, y, z] = size.map_or(threads, |size| dispatch_groups(threads, size));
        if size.is_some() {
            if !crate::pipeline::is_builder(self.pipeline as This) {
                once!(pipeline = p.name, "a dispatch counted in threads that is not the structure builder's");
            }
            if let Some((param, word)) = compute_word(p, darner_shader::emit::USER_DISPATCH_THREADS_X) {
                // SAFETY: an open list; the root signature has the word.
                unsafe { list.list.SetComputeRoot32BitConstant(param, threads[0], word) };
                // (`DARNER_ROOT_ARG_RANGE`: the list no longer holds what `bind` noted.)
                self.root_args.constants_unknown(true);
            }
        }
        note_defrag(p, Some(u64::from(x) * u64::from(y) * u64::from(z)));
        #[cfg(windows)]
        if crate::hwrt::requested()
            && let Some(s) = p.stages.first()
        {
            crate::hwrt::note_dispatch(&s.translated().host.ray_queries);
        }
        crate::barstat::work(&list.list, crate::barstat::Work::Dispatch);
        if !crate::gpuskip::skip_pipeline(self.pipeline as This, true) {
            // SAFETY: an open list with everything set.
            unsafe { list.list.Dispatch(x, y, z) };
        }
        if crate::barstat::on() {
            let access = self.barstat_access(p, true);
            self.bar.dispatch(access, false);
        }
        self.buffers_written();
        crate::tally::add(&DISPATCHED, 1);
        if let Some(role) = p.stages.first().and_then(|s| s.shader.ambient)
            && crate::ambient::on(role)
            && ![x, y, z].contains(&0)
            && self.ambient(list, p, role)
        {
            self.host_compute_lost();
        }
        self.finish_depth_writes(list);
    }

    /// Which surfaces a dispatch of the reflections' miss program is of: its first
    /// root constant (`crate::ambient::MISS_OPAQUE`, `MISS_ALPHA`, then water's); `u32::MAX` if unknown.
    fn miss_layer(&self, p: &HostPipeline) -> u32 {
        p.stages
            .first()
            .map(|s| s.translated())
            .and_then(|t| t.used.iter().find(|u| u.root == RootType::Constants))
            .and_then(|u| match self.roots_ref(true).get(usize::from(u.slot)) {
                Some(Root::Constants(c)) => c.first().copied(),
                _ => None,
            })
            .unwrap_or(u32::MAX)
    }

    /// Whether this dispatch of `p` is the reflections' miss program for opaque surfaces, left
    /// out when the title's rays find nothing to hit: ray tracing off (no structure builder, no
    /// hardware ray tracing, [`crate::pipeline::rays_found`]). Then nearly every ray the
    /// screen-space march does not resolve reaches it, and it gives each the sky's light: on
    /// floors seen at a grazing angle, a white grain the title's denoiser cannot smooth (play
    /// session 2026-11-27, the house's parquet), and tunnels lit as if open to the sky (#113).
    /// Left out, those rays keep what the screen-space passes found. The transparent layer's
    /// runs: left out too, glass reflections formed in squares and slow shapes (RTX 5060 Ti,
    /// 2026-12-01). Water's are kept: without them its reflections hold earlier frames' bytes.
    ///
    /// With ray tracing on (software or hardware), a ray that reaches it missed for real: it
    /// runs, so windows and glass that face the sky show the sky, not black (RTX 2080 Ti,
    /// 2026-12-02). `DARNER_RAYMISS_KEEP=1` runs it always, `0` never.
    ///
    /// `DARNER_RAYMISS_ESTIMATED=1` (off by default) runs it with ray tracing off too, while the
    /// reflection stand-in follows it ([`miss_left_out`]). So does `DARNER_AMBIENT_SPECULAR_FILL=1`
    /// (off by default): the tiles it alone writes are then written in every frame
    /// (`crate::ambient::fill_asked`).
    fn sky_miss_left_out(&self, p: &HostPipeline) -> bool {
        static ASKED: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
        p.stages.first().and_then(|s| s.shader.ambient) == Some(crate::ambient::Role::Miss)
            && self.miss_layer(p) == crate::ambient::MISS_OPAQUE
            && miss_left_out(*ASKED.get_or_init(|| std::env::var_os("DARNER_RAYMISS_KEEP").map(|v| v != "0")), || {
                (crate::asked_for!("DARNER_RAYMISS_ESTIMATED") && crate::ambient::specular_on()
                    || crate::ambient::fill_asked())
                    && crate::ambient::on(crate::ambient::Role::Miss)
            })
    }

    /// `DARNER_RAYMISS_CLEAR=1` (off by default): in place of a left-out dispatch of the
    /// reflections' miss program ([`Self::sky_miss_left_out`]), its image (`crate::ambient::MISS_LIGHT`,
    /// else the first 2D R11G11B10 image among its tables' views) is cleared to zero.
    ///
    /// Why: without the ray-tracing structures the miss program is what writes the texels of the
    /// rays the screen-space passes resolve nothing for (the resolve after it writes only where it
    /// finds something). Left out, those texels keep what the memory held: earlier frames' bytes,
    /// or another target's where render targets share memory (`DARNER_ALIAS_TARGETS`), and the
    /// half-size image is resolved from the frame before, so they are fed back frame after frame.
    /// Seen as coloured blocks, glitter and white frost on glass while that layer's program was
    /// left out too (fork reports, 2026-11-29). Cleared, they hold no reflected light instead.
    /// Port of a contributor's fork commit (accfd9fe0); another fork's commit ab37f19a7 is the
    /// same fix with a pass of its own, on by default there.
    fn clear_miss_image(&mut self, list: &HostList, p: &HostPipeline) {
        if !crate::asked_for!("DARNER_RAYMISS_CLEAR") {
            return;
        }
        let (slot, offset) = crate::ambient::MISS_LIGHT;
        let Some(t) = p.stages.first().map(|s| s.translated()) else {
            return;
        };
        // The unordered view at a table place, as the title placed it.
        let unordered_at = |(slot, offset): (u8, u32)| {
            let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(slot)) else {
                return None;
            };
            let view = crate::descriptor::view(table + u64::from(offset) * 4)?;
            match crate::descriptor::host::placed_texture(&view).unwrap_or(view) {
                View::Unordered(resource, _, desc) => Some((resource, desc)),
                _ => None,
            }
        };
        let usual = t
            .used
            .iter()
            .any(|u| u.kind == ResourceType::Uav && u.root == RootType::Table && (u.slot, u.table_offset_dwords) == (slot, offset))
            .then(|| unordered_at((slot, offset)))
            .flatten();
        // Variants of the program bind the rays' image elsewhere in their
        // tables (as `ambient` finds): the first 2D R11G11B10 image there.
        let found = usual.or_else(|| {
            const R11G11B10_FLOAT: i32 = 26;
            t.used
                .iter()
                .filter(|u| u.kind == ResourceType::Uav && u.root == RootType::Table)
                .filter_map(|u| unordered_at((u.slot, u.table_offset_dwords)))
                .find(|&(resource, _)| {
                    crate::resource::host_resource(resource as This).is_some_and(|host| {
                        // SAFETY: a live resource.
                        let d = unsafe { host.GetDesc() };
                        d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D && d.Format.0 == R11G11B10_FLOAT
                    })
                })
        });
        let Some((resource, desc)) = found else {
            once!("reflections' miss program without a rays' image in its tables: not cleared (DARNER_RAYMISS_CLEAR)");
            return;
        };
        if crate::list::clear_uav_on_host(list, resource as This, desc, crate::list::ClearValues::Float([0.0; 4]), &[]) {
            once!("reflections' miss program left out: its image cleared to zero instead (DARNER_RAYMISS_CLEAR=1)");
        } else {
            once!("reflections' miss program left out: its image could not be cleared (not a texture in the unordered state); earlier frames' bytes stay there");
        }
        // The clear set its own descriptor heaps on the list: the next bind sets the title's again.
        self.host_heaps_set = false;
    }

    /// The stand-in for the indirect light after a dispatch of `p`
    /// (`crate::ambient`). Whether it recorded anything.
    fn ambient(&self, list: &HostList, p: &HostPipeline, role: crate::ambient::Role) -> bool {
        use crate::ambient::{AIR, ALPHA, DEPTH, LIGHT, MISS_DEPTH, MISS_LIGHT, MissNote, RADIANCE, Role, Views};
        let Some(t) = p.stages.first().map(|s| s.translated()) else {
            return false;
        };
        // Which surfaces the miss program's rays are of (its first root
        // constant): water's reflections are left as they are (the depth
        // here is of what lies under it).
        let layer = match role {
            Role::Miss => self.miss_layer(p),
            _ => 0,
        };
        // The alpha layer only with DARNER_AMBIENT_SPECULAR_ALPHA=1: its pixels
        // are of transparent surfaces (glass, foam, wakes on water) and the
        // depth read is the opaque one behind them; outdoors on water that is
        // the bottom, the reflected direction is wrong and the estimate dark
        // (play session 2026-11-27: dark patches on the water around a boat).
        // On again by default (2026-11-27): those dark patches were water tiles the tile
        // list had dropped (`DARNER_LOOPS_WAVE`), not this; without it glass in a dark room
        // mirrors the bright sky (run fix2, spectacles 75 s into the opening). `=0`: off.
        let alpha_too = !std::env::var("DARNER_AMBIENT_SPECULAR_ALPHA").is_ok_and(|v| v.trim() == "0");
        if role == Role::Miss
            && !(layer == crate::ambient::MISS_OPAQUE || (alpha_too && layer == crate::ambient::MISS_ALPHA))
        {
            crate::ambient::note_miss(MissNote::Water);
            return false;
        }
        let Some(heap) = (self.heaps[0] != 0).then(|| crate::descriptor::heap(self.heaps[0] as This).host()).flatten()
        else {
            return false;
        };
        // The title resources of the shader views found, by their handle: the
        // depth the pass reads is made readable before it runs (it may still
        // be in the depth-read state the title's draws left it in).
        let found_views: std::cell::RefCell<Vec<(u64, usize)>> = std::cell::RefCell::default();
        let entry = |kind: ResourceType, (slot, offset): (u8, u32)| {
            t.used.iter().find(|u| {
                u.kind == kind && u.root == RootType::Table && (u.slot, u.table_offset_dwords) == (slot, offset)
            })?;
            let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(slot)) else {
                return None;
            };
            // A view of a texture the title placed in its memory is a placed
            // record; its host texture is the one placed_texture names (run
            // final-3: the miss program's depth and most of its textures).
            let view = crate::descriptor::view(table + u64::from(offset) * 4)?;
            let view = crate::descriptor::host::placed_texture(&view).unwrap_or(view);
            let resource = match view {
                View::Shader(r, _) | View::Unordered(r, ..) => r,
                _ => return None,
            };
            let start = match self.ambient_tables.iter().find(|m| m.0 == slot) {
                Some(m) => m.1,
                None => self.user_value(true, slot, RootType::Table, 0),
            };
            let host = crate::resource::host_resource(resource as This)?;
            // SAFETY: a live resource.
            let desc = unsafe { host.GetDesc() };
            let handle = heap.gpu_handle((start + offset * 4) / 32);
            if kind == ResourceType::Srv {
                found_views.borrow_mut().push((handle.ptr, resource));
            }
            Some((desc, handle))
        };
        let at = match role {
            Role::Resolve => LIGHT,
            Role::Radiance => RADIANCE,
            Role::Air => AIR,
            Role::Alpha => ALPHA,
            Role::Miss => MISS_LIGHT,
        };
        // Variants of the miss program bind the rays' image and the depth at
        // other places of their tables than the one found first (run
        // final-1: 416 of 472 dispatches had "other tables"): where the
        // usual place has none, the first table entry of that kind that
        // fits (a 2D R11G11B10 image; a 2D 32-bit depth at least its size).
        // A depth-stencil texture's view of its stencil plane (formats
        // X32_TYPELESS_G8X24_UINT, X24_TYPELESS_G8_UINT, or a 2D view of plane
        // 1) is no depth: the estimate made of it puts every point far away
        // with its normal to the camera (flat floors). Seen in the capture
        // haze2: after the _ReflectiveCaustics variant 34fb51b8a0312e82 the
        // place (0,464) named #6481's stencil plane.
        // (The description's words are D3D12_SHADER_RESOURCE_VIEW_DESC's: its
        // union starts at word 4, so a 2D view's plane is word 6; word 5 is
        // its levels, which run final-3 mistook for the plane.)
        fn stencil_view(view: Option<View>) -> bool {
            let view = view.map(|v| crate::descriptor::host::placed_texture(&v).unwrap_or(v));
            match view {
                Some(View::Shader(_, Some(d))) => {
                    matches!(crate::resource::pc_format(d[0]), 22 | 47) || (d[1] == 4 && d[6] == 1)
                }
                _ => false,
            }
        }
        let stencil_at = |(slot, offset): (u8, u32)| {
            let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(slot)) else {
                return false;
            };
            stencil_view(crate::descriptor::view(table + u64::from(offset) * 4))
        };
        let depth_like = |d: &D3D12_RESOURCE_DESC| {
            use windows::Win32::Graphics::Dxgi::Common::{
                DXGI_FORMAT_D24_UNORM_S8_UINT, DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT,
                DXGI_FORMAT_R24G8_TYPELESS, DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32G8X24_TYPELESS,
            };
            d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
                && matches!(
                    d.Format,
                    DXGI_FORMAT_R32_TYPELESS
                        | DXGI_FORMAT_D32_FLOAT
                        | DXGI_FORMAT_R32G8X24_TYPELESS
                        | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
                        | DXGI_FORMAT_R24G8_TYPELESS
                        | DXGI_FORMAT_D24_UNORM_S8_UINT
                )
        };
        let scan = |kind: ResourceType, fits: &dyn Fn(&D3D12_RESOURCE_DESC) -> bool| {
            t.used
                .iter()
                .filter(|u| u.kind == kind && u.root == RootType::Table)
                .filter(|u| kind != ResourceType::Srv || !stencil_at((u.slot, u.table_offset_dwords)))
                .filter_map(|u| entry(kind, (u.slot, u.table_offset_dwords)))
                .find(|(desc, _)| fits(desc))
        };
        let image = match role {
            Role::Miss => entry(ResourceType::Uav, at).or_else(|| {
                scan(ResourceType::Uav, &|d| {
                    d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D && d.Format.0 == 26
                })
            }),
            _ => entry(ResourceType::Uav, at),
        };
        // The optional neutral probe pass has no depth dependency. It has
        // its own root signature and must also work when real depth exists.
        let neutral_view = || {
            let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(at.0)) else { return false };
            let Some(view) = crate::descriptor::view(table + u64::from(at.1) * 4) else { return false };
            match crate::descriptor::host::placed_texture(&view).unwrap_or(view) {
                View::Unordered(_, _, words) => crate::ambient::neutral_uav(words.as_ref()),
                _ => false,
            }
        };
        if role == Role::Resolve && crate::ambient::neutral_level().is_some() && neutral_view()
            && let Some((desc, handle)) = image.as_ref()
            && crate::ambient::neutral_after(list, role, desc, *handle)
        {
            return true;
        }
        let usual_depth = |at: (u8, u32)| {
            if stencil_at(at) {
                static STENCIL: AtomicU64 = AtomicU64::new(0);
                if STENCIL.fetch_add(1, Ordering::Relaxed) == 0 {
                    tracing::info!(?role, ?at, "stand-in: the depth place names a stencil plane; another depth view of the tables is taken (counted once)");
                }
                None
            } else {
                entry(ResourceType::Srv, at)
            }
        };
        let depth = match role {
            Role::Resolve => usual_depth(DEPTH).or_else(|| {
                let size = image.as_ref().map(|(d, _)| (d.Width, d.Height));
                scan(ResourceType::Srv, &|d| depth_like(d) && size == Some((d.Width, d.Height)))
            }),
            Role::Miss => usual_depth(MISS_DEPTH)
                .filter(|(d, _)| {
                    image.as_ref().is_some_and(|(i, _)| {
                        d.Width.abs_diff(i.Width * 2) <= 1 && u64::from(d.Height).abs_diff(u64::from(i.Height) * 2) <= 1
                    })
                })
                .or_else(|| {
                let half = image.as_ref().map(|(d, _)| (d.Width, d.Height));
                // The picture's depth: twice the rays' image each way (run
                // final-4: a looser match took another depth texture, which the
                // size check then refused, "another image").
                scan(ResourceType::Srv, &|d| {
                    use windows::Win32::Graphics::Dxgi::Common::{
                        DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_TYPELESS,
                        DXGI_FORMAT_R32G8X24_TYPELESS,
                    };
                    depth_like(d)
                        && matches!(
                            d.Format,
                            DXGI_FORMAT_R32_TYPELESS
                                | DXGI_FORMAT_D32_FLOAT
                                | DXGI_FORMAT_R32G8X24_TYPELESS
                                | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
                        )
                        && half.is_some_and(|(w, h)| {
                            d.Width.abs_diff(w * 2) <= 1 && u64::from(d.Height).abs_diff(u64::from(h) * 2) <= 1
                        })
                })
            })
            .or_else(|| {
                // In the opening's cutscenes the miss program's own places hold no depth of
                // the picture (its usual place a 1x1 texture; run loops1: no stand-in for 80 s,
                // reflections of the bright sky in dark rooms and on eyes). The picture's
                // depth is still in the frame's table, at a place this program does not read
                // (capture haze2: place 752 of table 0, the depth plane of the depth-stencil
                // target; place 448 its stencil plane). So: every place of that table, the
                // depth-stencil target's depth plane first, then any 32-bit depth of that size.
                use windows::Win32::Graphics::Dxgi::Common::{
                    DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_TYPELESS,
                    DXGI_FORMAT_R32G8X24_TYPELESS,
                };
                let (w, h) = image.as_ref().map(|(d, _)| (d.Width, d.Height))?;
                let Some(Root::Table(table)) = self.roots_ref(true).first() else { return None };
                let start = match self.ambient_tables.iter().find(|m| m.0 == 0) {
                    Some(m) => m.1,
                    None => self.user_value(true, 0, RootType::Table, 0),
                };
                let mut plain = None;
                for offset in (0..1600u32).step_by(8) {
                    let Some(view) = crate::descriptor::view(table + u64::from(offset) * 4) else { continue };
                    if stencil_view(Some(view.clone())) {
                        continue;
                    }
                    let view = crate::descriptor::host::placed_texture(&view).unwrap_or(view);
                    let View::Shader(resource, _) = view else { continue };
                    let Some(host) = crate::resource::host_resource(resource as This) else { continue };
                    // SAFETY: a live resource.
                    let d = unsafe { host.GetDesc() };
                    let fits = d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
                        && d.Width.abs_diff(w * 2) <= 1
                        && u64::from(d.Height).abs_diff(u64::from(h) * 2) <= 1;
                    if !fits {
                        continue;
                    }
                    let found = (d, heap.gpu_handle((start + offset * 4) / 32));
                    found_views.borrow_mut().push((found.1.ptr, resource));
                    match d.Format {
                        DXGI_FORMAT_R32G8X24_TYPELESS | DXGI_FORMAT_D32_FLOAT_S8X24_UINT => {
                            static WIDE: AtomicU64 = AtomicU64::new(0);
                            if WIDE.fetch_add(1, Ordering::Relaxed) == 0 {
                                tracing::info!(offset, "reflections stand-in: the picture's depth taken from the frame's table, a place the miss program does not read (counted once)");
                            }
                            return Some(found);
                        }
                        DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_D32_FLOAT if plain.is_none() => plain = Some(found),
                        _ => {}
                    }
                }
                plain
            }),
            Role::Radiance | Role::Air | Role::Alpha => image,
        };
        // The rays' image alone, for a miss program whose tables hold no depth
        // of the picture (`crate::ambient::without_depth`).
        let without_depth = |of: &D3D12_RESOURCE_DESC, image: D3D12_GPU_DESCRIPTOR_HANDLE| {
            role == Role::Miss
                && of.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
                && of.Format.0 == 26
                && crate::ambient::without_depth(list, &Views {
                    image,
                    depth: image,
                    size: [of.Width as u32, of.Height],
                    slices: 1,
                    depth_size: [of.Width as u32, of.Height],
                })
        };
        // The light around in every texel of the rays' image, whatever depth the tables hold
        // (`DARNER_AMBIENT_SPECULAR_FILL=1`, `crate::ambient::fill_asked`).
        if role == Role::Miss
            && crate::ambient::fill_asked()
            && image.as_ref().is_some_and(|(of, image)| without_depth(of, *image))
        {
            crate::ambient::note_miss(MissNote::Bound);
            return true;
        }
        let (Some((of, image)), Some((seen, depth))) = (image, depth) else {
            once!(?role, "no stand-in for the indirect light: other tables");
            // With the image and no depth: the light around, without a
            // direction, if that is asked for.
            let bound = image.is_some_and(|(of, image)| without_depth(&of, image));
            if role == Role::Miss {
                crate::ambient::note_miss(if bound { MissNote::Bound } else { MissNote::NotReady });
                // Once per program: what its tables hold, so one run names
                // the place of the rays' image and of the depth.
                static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
                let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                if seen.len() < 16 && !seen.contains(&p.name) {
                    seen.push(p.name.clone());
                    let held: Vec<String> = t
                        .used
                        .iter()
                        .filter(|u| u.root == RootType::Table && matches!(u.kind, ResourceType::Uav | ResourceType::Srv))
                        .map(|u| {
                            let at = (u.slot, u.table_offset_dwords);
                            match entry(u.kind, at) {
                                Some((d, _)) => format!(
                                    "{:?}{:?} {}x{} f{} dim{}{}",
                                    u.kind,
                                    at,
                                    d.Width,
                                    d.Height,
                                    d.Format.0,
                                    d.Dimension.0,
                                    if stencil_at(at) { " stencil" } else { "" }
                                ),
                                None => format!("{:?}{:?} -", u.kind, at),
                            }
                        })
                        .collect();
                    tracing::info!(program = %p.name, tables = %held.join("; "), "reflections stand-in: a miss program whose rays' image or depth was not found");
                }
            }
            return bound;
        };
        // (R32_UINT holding R9G9B9E5; R11G11B10_FLOAT.)
        let format = if role == Role::Resolve { 42 } else { 26 };
        let volume = of.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
        // The miss program's image is of half the picture's size, its depth
        // (32-bit) of the whole.
        let sizes = match role {
            Role::Miss => {
                use windows::Win32::Graphics::Dxgi::Common::{
                    DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_FLOAT,
                    DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32G8X24_TYPELESS,
                };
                matches!(
                    seen.Format,
                    DXGI_FORMAT_R32_TYPELESS
                        | DXGI_FORMAT_R32_FLOAT
                        | DXGI_FORMAT_D32_FLOAT
                        | DXGI_FORMAT_R32G8X24_TYPELESS
                        | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
                ) && seen.Width >= of.Width
                    && seen.Height >= of.Height
                    && seen.Width <= of.Width * 4
            }
            _ => (seen.Width, seen.Height) == (of.Width, of.Height),
        };
        if of.Format.0 != format || !sizes || volume != matches!(role, Role::Air | Role::Alpha) {
            once!(?role, format = of.Format.0, "no stand-in for the indirect light: another image");
            // The image is the rays', the depth found is not the picture's.
            if without_depth(&of, image) {
                crate::ambient::note_miss(MissNote::Bound);
                return true;
            }
            if role == Role::Miss {
                crate::ambient::note_miss(MissNote::NotReady);
            }
            return false;
        }
        // The depth the pass reads (Resolve and Miss; Radiance and Air read
        // none): a shader resource, and still depth-read for the title's
        // draws that test it (D3D12 debug layer message 538 otherwise). A
        // texture that is no depth target takes the shader states only.
        let depth_title = found_views.borrow().iter().find(|(h, _)| *h == depth.ptr).map(|&(_, r)| r);
        if let Some(resource) = depth_title {
            let state = if seen.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL) {
                DEPTH_READ | SHADER_RESOURCE
            } else {
                SHADER_RESOURCE
            };
            // The depth is read by the pass, not by the title's program
            // (a place of its tables it may not even declare): mode 2 reads
            // an aliased one only if this list shows it still holds its
            // tiles (the title's own use of it in this list, the program's
            // binding included, nothing on its pages since); else no
            // stand-in for this one (counted).
            if !list.layer_may_read(resource as This, crate::alias_rt::Site::Ambient) {
                return false;
            }
            // (The ambient pass's read: the layer's, `crate::alias_rt::Via::Layer`.)
            crate::alias_rt::layer(crate::alias_rt::Site::Ambient, || {
                crate::list::ensure_state(list, resource as This, state);
            });
        }
        let ran = crate::ambient::after(list, role, &Views {
            image,
            depth,
            size: [of.Width as u32, of.Height],
            slices: u32::from(of.DepthOrArraySize),
            depth_size: [seen.Width as u32, seen.Height],
        });
        if ran && role == Role::Miss {
            crate::ambient::note_miss(MissNote::Ran(layer));
        }
        ran
    }

    /// What a draw or dispatch runs, for the device-removed report
    /// (diagnostics): the pipeline, then per stage the user data it gets
    /// (with the view at that heap index, if one is), the host addresses
    /// of its root views and the views its tables name.
    #[cfg(feature = "diagnostics")]
    fn op_text(&self, kind: String, compute: bool) -> String {
        use std::fmt::Write;
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return kind;
        };
        let mut text = format!("{kind} {}", p.name);
        // What it draws into (a dispatch writes through its views below).
        if !compute {
            let described = |t: usize| {
                crate::resource::host_made(t as This).map(|r| {
                    // SAFETY: a live resource.
                    let d = unsafe { r.GetDesc() };
                    format!("{t:#x} {}x{} f{}", d.Width, d.Height, d.Format.0)
                })
            };
            let targets: Vec<String> = self.targets.iter().filter_map(|&t| described(t)).collect();
            let _ = write!(text, " targets {targets:?} depth {:?} state [{}]", described(self.depth), p.state_text());
            // The title's scissor and viewport at this draw (the first of
            // each): the title draws what it sees through a
            // portal (a window, from inside a room) under the portal's
            // rectangle, and the listing did not say which draws those are.
            if let Some(r) = self.scissors.first() {
                let _ = write!(text, " scissor [{} {} {} {}]", r.left, r.top, r.right, r.bottom);
            }
            if let Some(v) = self.viewports.first() {
                let _ = write!(
                    text,
                    " viewport [{} {} {} {} depth {}..{}]",
                    v.TopLeftX, v.TopLeftY, v.Width, v.Height, v.MinDepth, v.MaxDepth
                );
            }
        }
        let views = (self.heaps[0] != 0)
            .then(|| crate::descriptor::heap(self.heaps[0] as This).host())
            .flatten();
        for stage in &p.stages {
            let t = stage.translated();
            let _ = write!(text, " | {}:", stage.shader.hash);
            for u in &t.host.user_data {
                let v = match u.root {
                    RootType::Other(kind) => self.host_word(compute, kind, u.slot, u.dword, None),
                    _ => self.user_value(compute, u.slot, u.root, u.dword),
                };
                let _ = write!(text, " u{}={v:#x}", u.index);
                let index = if u.root == RootType::Table { v / 32 } else { v };
                if let Some(slot) = views.and_then(|h| h.describe_slot(index)) {
                    let _ = write!(text, " [heap {index}: {slot}]");
                }
            }
            for (&RootViewBinding { slot, .. }, is_cbv) in stage
                .root_cbvs
                .iter()
                .map(|b| (b, true))
                .chain(stage.root_srvs.iter().chain(&stage.root_uavs).map(|b| (b, false)))
            {
                if let Some(Root::View(address)) = self.roots_ref(compute).get(usize::from(slot)) {
                    let host = if is_cbv {
                        match crate::shadow::find_root_cbv(*address) {
                            Some(crate::shadow::RootCbv::Shadow(s)) => Some((s.gpu(*address), s.left(*address))),
                            _ => None,
                        }
                    } else {
                        crate::shadow::find(*address, 1).map(|s| (s.gpu(*address), s.left(*address)))
                    };
                    let _ = write!(text, " root{slot}={address:#x} host {host:#x?}");
                }
            }
        }
        let _ = write!(text, " tables {:?}", self.reads(compute));
        if !compute && !list_slots().is_empty() {
            text.push_str(&self.slots_text());
        }
        text
    }

    /// For the frame listing, after a draw whose shader `DARNER_LIST_SLOTS`
    /// names: the heap slots it will pick textures from by index, and what
    /// the title and the host hold there (one `~slot` line each), with the
    /// words they were read from (`~raw` lines, to decode offline what is
    /// not decoded here).
    ///
    /// Where the slots are, for the title's character shaders
    /// (their textured deferred pass, from its native code): in the small
    /// buffers and constants of the draw's own table (every word of those
    /// that names a texture view gets a line); in the material record, at
    /// the byte offset the draw's constants (table 1, dword 56) hold at
    /// 0x1c, of the buffer at table 0, dword 160; and in the record at the
    /// byte offset the second root constant holds of the buffer at table 0,
    /// dword 688. A word that is a small number by chance and names a
    /// texture gets a line too.
    #[cfg(feature = "diagnostics")]
    fn slots_text(&self) -> String {
        use std::fmt::Write;
        const MATERIALS: u32 = 160;
        const GLOBAL: u32 = 688;
        const DRAW_CONSTANTS: u32 = 56;
        let wanted = list_slots();
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return String::new();
        };
        let Some(stage) = p.stages.iter().find(|s| wanted.iter().any(|w| s.shader.hash.starts_with(w.as_str())))
        else {
            return String::new();
        };
        let Some(heap) = self
            .heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| !h.samplers())
        else {
            return String::new();
        };
        let t = stage.translated();
        let mut text = String::new();
        let entry = |slot: u8, dwords: u32| -> Option<View> {
            let Some(Root::Table(table)) = self.roots_ref(false).get(usize::from(slot)) else {
                return None;
            };
            crate::descriptor::view(table + u64::from(dwords) * 4)
        };
        let mut material = None;
        for u in t.used.iter().filter(|u| u.root == RootType::Table && u.kind != ResourceType::Sampler) {
            let label = format!("s{}+{}", u.slot, u.table_offset_dwords);
            let Some(view) = entry(u.slot, u.table_offset_dwords) else {
                let _ = write!(text, "\n    ~table {label} no view");
                continue;
            };
            let range = match &view {
                View::Constant(address, size) => Some((*address, u64::from(*size))),
                other => crate::descriptor::host::buffer_range(other),
            };
            match range {
                // A small buffer or constants: its words.
                Some((address, len)) if len <= 2048 => {
                    Self::slot_words(&mut text, heap, &label, address, len as usize);
                    if u.slot == 1 && u.table_offset_dwords == DRAW_CONSTANTS && len >= 0x20 {
                        let mut word = [0u8; 4];
                        if crate::host::read_into((address + 0x1c) as *const u8, &mut word) {
                            material = Some(u32::from_le_bytes(word));
                        }
                    }
                }
                Some(_) => {}
                // A texture read through the table: the title slot it sits in.
                None => {
                    let Some(Root::Table(table)) = self.roots_ref(false).get(usize::from(u.slot)) else {
                        continue;
                    };
                    match heap.index(table + u64::from(u.table_offset_dwords) * 4) {
                        Some(index) => text.push_str(&Self::slot_line(heap, &format!("table:{label}"), 0, index)),
                        None => {
                            let _ = write!(text, "\n    ~table {label} title=[{}]", view_state(Some(&view)));
                        }
                    }
                }
            }
        }
        let uses = |slot: u8, dwords: u32| {
            t.used.iter().any(|u| u.root == RootType::Table && u.slot == slot && u.table_offset_dwords == dwords)
        };
        if let Some(at) = material
            && uses(0, MATERIALS)
            && let Some((base, len)) = entry(0, MATERIALS).as_ref().and_then(crate::descriptor::host::buffer_range)
        {
            let at = u64::from(at);
            let _ = write!(text, "\n    ~material record at {at:#x} of the buffer at {base:#x} bytes {len}");
            if at + 64 <= len {
                Self::slot_words(&mut text, heap, "M", base + at, 64);
            }
            if at + 1936 + 512 <= len {
                Self::slot_words(&mut text, heap, "M+1936", base + at + 1936, 512);
            }
        }
        if uses(0, GLOBAL)
            && let Some(slot) = t.used.iter().find(|u| u.root == RootType::Constants).map(|u| u.slot)
            && let Some(Root::Constants(words)) = self.roots_ref(false).get(usize::from(slot))
            && let Some(&at) = words.get(1)
            && let Some((base, len)) = entry(0, GLOBAL).as_ref().and_then(crate::descriptor::host::buffer_range)
        {
            let at = u64::from(at);
            let _ = write!(text, "\n    ~root constants {words:08x?}: record at {at:#x} of the buffer at {base:#x} bytes {len}");
            if at + 64 <= len {
                Self::slot_words(&mut text, heap, "G", base + at, 64);
            }
        }
        text
    }

    /// Up to 512 bytes of title memory at `address` as hex words (a `~raw`
    /// line), and a `~slot` line for every word of them that names a
    /// texture view in `heap`.
    #[cfg(feature = "diagnostics")]
    fn slot_words(text: &mut String, heap: &crate::descriptor::Heap, label: &str, address: u64, len: usize) {
        use std::fmt::Write;
        let mut bytes = vec![0u8; len.min(512) & !3];
        if bytes.is_empty() || !crate::host::read_into(address as *const u8, &mut bytes) {
            let _ = write!(text, "\n    ~raw {label} at {address:#x} bytes {len}: unreadable");
            return;
        }
        let words: Vec<u32> =
            bytes.chunks_exact(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
        let _ = write!(text, "\n    ~raw {label} at {address:#x} bytes {len}:");
        for w in &words {
            let _ = write!(text, " {w:08x}");
        }
        for (i, &index) in words.iter().enumerate() {
            let names = index != 0
                && heap
                    .handle(index)
                    .and_then(crate::descriptor::view)
                    .as_ref()
                    .is_some_and(crate::descriptor::host::is_texture_view);
            if names {
                text.push_str(&Self::slot_line(heap, label, i * 4, index));
            }
        }
    }

    /// One `~slot` line: where the slot number was read (`from`, byte
    /// `at`), what the title's heap holds in slot `index` with the state
    /// of that texture ([`view_state`]), what the host slot was made from,
    /// and what the queue of textures picked by index knows of it.
    #[cfg(feature = "diagnostics")]
    fn slot_line(heap: &crate::descriptor::Heap, from: &str, at: usize, index: u32) -> String {
        let title = heap.handle(index).and_then(crate::descriptor::view);
        let host: String = heap
            .host()
            .and_then(|h| h.describe_slot(index))
            .unwrap_or_else(|| "none".into())
            .chars()
            .take(90)
            .collect();
        let queue = match heap.host() {
            Some(h) => h.texture_slot_state(index, crate::frame::current()),
            None => "no host heap".into(),
        };
        format!(
            "\n    ~slot from={from}+{at:#x} slot={index} title=[{}] host=[{host}] queue=[{queue}]",
            view_state(title.as_ref())
        )
    }

    /// A mesh draw under `DARNER_MESH_TEST=scissor` rasterises one pixel:
    /// the scissors before it (`on`), the title's after it.
    fn mesh_scissor(&mut self, list: &HostList, on: bool) {
        if mesh_test() != 2 {
            return;
        }
        if on {
            let one = clamp_scissor(RECT { left: 0, top: 0, right: 1, bottom: 1 }, self.target_bounds);
            self.host_scissors.clear();
            self.host_scissors.resize(self.scissors.len().max(1), one);
            crate::draw::scissors(list, &self.host_scissors);
            self.host_scissors.clear();
            self.host_scissors_set = false;
        } else {
            self.sync_scissors(list, true);
        }
    }

    /// Records the three group counts supplied by the command list.
    pub(crate) fn dispatch_mesh(&mut self, list: &HostList, groups: [u32; 3]) {
        self.window = None;
        let grid = direct_mesh_grid(groups);
        if grid.map(|(dims, _)| dims) != Some(groups) {
            once!(?groups, "mesh dispatch exceeds D3D12 grid limits");
        }
        #[cfg(feature = "diagnostics")]
        self.trace("mesh", groups[0], 0);
        // Our barriers for the dispatch wait for it (`DARNER_BARRIER_BATCH`).
        let _queue = crate::barstat::queue_here();
        let ran = if let Some(([x, y, z], _total)) = grid
            && mesh_test() != 1
            && mesh_kept(self.pipeline)
            && self.prepare_for(list, false, true)
        {
            match list.list.cast::<ID3D12GraphicsCommandList6>() {
                Ok(l6) => {
                    #[cfg(feature = "diagnostics")]
                    list.note_op(|| self.op_text(format!("mesh {x}x{y}x{z}"), false));
                    self.mesh_scissor(list, true);
                    #[cfg(feature = "diagnostics")]
                    if let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) {
                        list.ran_indirect(p.pso.as_raw() as usize, &p.name, crate::host::indirects::DIRECT, _total, &self.user);
                    }
                    crate::barstat::work(&list.list, crate::barstat::Work::Other);
                    if !crate::gpuskip::skip_pipeline(self.pipeline as This, false) {
                        // SAFETY: an open list with the pipeline bound and a grid within host limits.
                        unsafe { l6.DispatchMesh(x, y, z) };
                    }
                    self.drew(crate::pipeline::host_pipeline(self.pipeline as This));
                    self.mesh_scissor(list, false);
                    self.finish_depth_writes(list);
                    crate::tally::add(&DRAWN, 1);
                    true
                }
                Err(_) => false,
            }
        } else {
            false
        };
        if !ran {
            list.taint_queries();
            not_run(self.pipeline as This);
            #[cfg(feature = "diagnostics")]
            dropped(self.pipeline);
        }
    }

    /// The walls trace (`crate::host::walls_trace`): one log line per
    /// frame with the draws of its main pass (four or more colour targets)
    /// by scissor rectangle, and how often each of the title's culling
    /// programs was dispatched. The title clips what it draws
    /// through a window or door to that opening's rectangle while it holds
    /// the camera to be in a room (run 182, frame 1529: 1,386 draws under
    /// `531 0 1789 1337`); in a launch without the room's walls the same
    /// shot has no such rectangle (run 187, frame 1414). The line shows
    /// the frame in which that changes.
    fn walls_census(&self, p: &HostPipeline, compute: bool) {
        const CULL: [(&str, &str); 9] = [
            ("55679a0547649d0b", "tree"),
            ("89d08e561897d4e5", "tree_imposter"),
            ("9209777e8face9dd", "grass"),
            ("17af15c4015cb4b6", "prop"),
            ("fdd56d97a806bcca", "prop_nocull"),
            ("42f717f1b4d18e94", "simple"),
            ("1c4b3c0547e3e6fa", "slod"),
            ("9146291b38ea9ce1", "meshlet_args"),
            ("42683eebec081520", "depth_pyramid_cpu_occlusion"),
        ];
        type Census = (u64, std::collections::BTreeMap<[i32; 4], u32>, [u32; 9]);
        static CENSUS: std::sync::Mutex<Census> =
            std::sync::Mutex::new((u64::MAX, std::collections::BTreeMap::new(), [0; 9]));
        let frame = crate::frame::current();
        let mut census = CENSUS.lock().unwrap_or_else(|e| e.into_inner());
        if census.0 != frame {
            let draws: u32 = census.1.values().sum();
            if draws > 0 {
                let mut rects: Vec<([i32; 4], u32)> = census.1.iter().map(|(r, n)| (*r, *n)).collect();
                rects.sort_unstable_by_key(|r| std::cmp::Reverse(r.1));
                let scissors: Vec<String> = rects
                    .iter()
                    .take(5)
                    .map(|(r, n)| format!("{} {} {} {} x{n}", r[0], r[1], r[2], r[3]))
                    .collect();
                let counts = census.2;
                let culling: Vec<String> = CULL
                    .iter()
                    .zip(counts)
                    .filter(|(_, n)| *n > 0)
                    .map(|(c, n)| format!("{}={n}", c.1))
                    .collect();
                tracing::info!(
                    frame = census.0,
                    main_pass_draws = draws,
                    rectangles = rects.len(),
                    scissors = ?scissors,
                    culling = ?culling,
                    "walls trace: the frame's main pass by scissor rectangle, and its culling dispatches"
                );
            }
            census.0 = frame;
            census.1.clear();
            census.2 = [0; 9];
        }
        if compute {
            for (i, c) in CULL.iter().enumerate() {
                if p.stages.iter().any(|s| s.shader.hash.as_str() == c.0) {
                    census.2[i] += 1;
                }
            }
        } else if self.targets.iter().filter(|&&t| t != 0).count() >= 4 {
            let r = self.scissors.first().map_or([0; 4], |r| [r.left, r.top, r.right, r.bottom]);
            *census.1.entry(r).or_insert(0) += 1;
        }
    }

    fn roots_ref(&self, compute: bool) -> &Vec<Root> {
        if compute {
            &self.compute
        } else {
            &self.graphics
        }
    }

    fn table_entry(
        &self,
        list: &HostList,
        u: &UsedResource,
        compute: bool,
        flusher: &mut Option<crate::descriptor::host::QueueFlusher<'static>>,
    ) {
        let Some(Root::Table(table)) = self.roots_ref(compute).get(usize::from(u.slot)) else {
            return;
        };
        let handle = table + u64::from(u.table_offset_dwords) * 4;
        let Some(heap) = self.heap_of(handle) else {
            return;
        };
        let (Some(host), Some(index)) = (heap.host(), heap.index(handle)) else {
            return;
        };
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::TableEntries, 1);
        // `DARNER_REF_STATS`: the entry's chunk class, and whether the quick
        // answer holds before it is mirrored ([`ENTRY_CHUNKS`]).
        let counted = ref_stats().then(|| (chunk_class(index) * ENTRY_OUTCOMES, host.quick_holds(index, handle)));
        let outcome = |at: usize| {
            if let Some((class, _)) = counted {
                crate::tally::add(&ENTRY_CHUNKS[class + at], 1);
            }
        };
        // The same entry brought up to date in this list for the same
        // reader, with nothing changed in the list since: done already.
        let key: Option<SameEntry> = (table_same() && u.kind != ResourceType::Uav).then(|| {
            // SAFETY: a descriptor slot in title memory.
            let record = unsafe { (handle as *const [u64; 4]).read_unaligned() };
            (handle, std::ptr::from_ref(heap) as usize, u.kind, record, TESTED_DEPTH.get().0)
        });
        if let Some(key) = &key {
            let epoch = list.epoch();
            let known = SAME_ENTRIES.with_borrow(|cache| cache.get(epoch, key));
            if let Some(depth) = known {
                if depth {
                    TESTED_DEPTH.set((key.4, true));
                }
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::TableEntriesSame, 1);
                outcome(ENTRY_SAME);
                return;
            }
        }
        let depth_before = TESTED_DEPTH.get();
        if key.is_some() {
            TESTED_DEPTH.set((depth_before.0, false));
        }
        if !flusher.as_ref().is_some_and(|f| f.same_host(host)) {
            *flusher = Some(crate::descriptor::host::QueueFlusher::new(host));
        }
        let batch = flusher.as_mut().expect("flusher initialized");
        if let Some((mut view, mut already_tabled)) = batch.mirror_tabled(index, handle) {
            // A slot made on a window a longer one took the place of is made
            // again on the longer one here, as the pass over the heap does
            // for the slots it looks at (`crate::shadow::grow`): the pass
            // leaves a draw's table to the draw, and the slot would show the
            // shorter window until the title wrote it again, while root
            // views, vertex buffers and the slots made since use the longer
            // one. What shaders write through the one is in the other only
            // after the copy back and a refresh: a frame late.
            if host.shows_taken_over(index) {
                host.make_again(index);
                match batch.mirror_tabled(index, handle) {
                    Some((again, tabled)) => {
                        view = again;
                        already_tabled = tabled;
                    }
                    None => {
                        outcome(ENTRY_NONE);
                        return;
                    }
                }
                crate::shadow::GROWN[2].fetch_add(1, Ordering::Relaxed);
            }
            // (`mirror_inner` says it was tabled exactly when it made the slot.)
            outcome(match counted {
                _ if already_tabled => ENTRY_MADE,
                Some((_, true)) => ENTRY_QUICK,
                _ => ENTRY_UNCHANGED,
            });
            // Read through slot `index` of the title's heap: with the
            // sampled marks on, a slot no shader sampled lately is no read
            // (`crate::alias_rt::Via::Idle`).
            crate::alias_rt::in_slot(index, || readable(list, u.kind, &view));
            // Up to date by this draw: not the texture pass's to make.
            if !already_tabled {
                if crate::descriptor::host::is_texture_view(&view) {
                    host.texture_slot_tabled(index, true);
                } else {
                    host.slot_tabled(index);
                }
            }
            if let Some(key) = key {
                let depth = TESTED_DEPTH.get().1;
                TESTED_DEPTH.set((depth_before.0, depth_before.1 || depth));
                // (The epoch as it is now: what this entry changed itself it
                // need not do again.)
                let epoch = list.epoch();
                SAME_ENTRIES.with_borrow_mut(|cache| {
                    cache.insert(epoch, key, depth);
                });
            }
        } else {
            outcome(ENTRY_NONE);
            if key.is_some() {
                TESTED_DEPTH.set(depth_before);
            }
        }
    }

    /// [`ref_stats`]: what the table entries of `plan` hold and where it lies;
    /// `fresh` the slots of tables of their own, `cbv_own` those of them made
    /// for their constant buffers. Only counts: reads the title's slots. Also
    /// whether the records changed since the table's last bind in the list
    /// ([`TABLE_RECORDS`]).
    fn note_table_refs(&mut self, plan: &TablePlan, compute: bool, fresh: &[u64; 4], cbv_own: &[u64; 4]) {
        let bit = |mask: &[u64; 4], slot: u8| mask[usize::from(slot / 64)] & (1u64 << (slot % 64)) != 0;
        for group in &plan.groups {
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(group.slot)) else {
                continue;
            };
            let own = bit(fresh, group.slot);
            if crate::heap_twin::contains(table, 32) {
                crate::tally::add(&REF_GROUPS[4], 1);
            }
            if let Some(first) = self.heap_of(table).and_then(|heap| heap.index(table)) {
                let chunk = (first >> 16) as usize;
                crate::tally::add(&REF_CHUNKS[chunk.min(REF_CHUNKS.len() - 1)], 1);
                note_ref_page(first, group.max_dword / 8 + 1);
                // Every 500th table start past chunk 5, in order, with the frame.
                static EVERY: AtomicU64 = AtomicU64::new(0);
                if chunk >= 6 && EVERY.fetch_add(1, Ordering::Relaxed) % 500 == 0 {
                    let mut s = REF_SAMPLES.lock().unwrap_or_else(|e| e.into_inner());
                    if s.len() >= 256 {
                        s.pop_front();
                    }
                    s.push_back((crate::queue::presented(), first));
                }
            }
            // The pages the table spans in the title's view heap, through
            // the last entry declared or picked (`tables_inner`'s `n`), and
            // the slots picked by index (`crate::viewpages`).
            if let Some(heap) = self.heap_of(table)
                && !heap.samplers()
                && heap.handle(crate::viewpages::title_slots() - 1).is_some()
                && let Some(first) = heap.index(table)
            {
                let frame = crate::queue::presented();
                let slots = crate::viewpages::title_slots();
                let mut most = group.max_dword / 8;
                for index in &group.indexed {
                    let constant = self.user_value(compute, index.constant_slot, RootType::Constants, index.constant_dword);
                    let k = index.byte_offset.wrapping_add(constant << index.shift) / 32;
                    // (A pick past the heap: `tables_inner` makes no table of it.)
                    if first.checked_add(k).is_some_and(|slot| slot < slots) {
                        most = most.max(k);
                        crate::viewpages::note(crate::viewpages::PICKS, frame, first + k, 1);
                    }
                }
                crate::viewpages::note(crate::viewpages::TABLES, frame, first, most + 1);
            }
            let (mut all_twin, mut all16) = (true, true);
            let (mut constants, mut others) = (RecordHash::default(), RecordHash::default());
            for u in &group.entries {
                let handle = table + u64::from(u.table_offset_dwords) * 4;
                // SAFETY: the descriptor slot `view` reads below, in title memory.
                let record = unsafe { (handle as *const [u32; 3]).read_unaligned() };
                // Per entry, whoever names it: the record at this heap address
                // against its last sight in this list.
                {
                    let mut one = RecordHash::default();
                    one.add(record);
                    let now = (one.0, 0, 0);
                    let kind = usize::from(u.kind != ResourceType::Cbv) * 2;
                    let at = match self.table_records.insert(handle ^ 0xa5a5_0000_0000_0000, now) {
                        Some(before) if before == now => kind,
                        Some(_) => kind + 1,
                        None => 4,
                    };
                    crate::tally::add(&ENTRY_RECORDS[at], 1);
                }
                if u.kind == ResourceType::Cbv {
                    constants.add(record);
                } else {
                    others.add(record);
                }
                match crate::descriptor::view(handle) {
                    Some(View::Constant(address, size)) => {
                        let len = u64::from(size);
                        let twin = crate::heap_twin::contains(address, len.max(1));
                        note_ref(REF_TABLE_CBV, address, len, own);
                        if twin {
                            crate::tally::add(&REF_GROUPS[if address.is_multiple_of(256) { 5 } else { 6 }], 1);
                            crate::tally::add(&REF_GROUPS[7], len);
                        } else {
                            crate::tally::add(&REF_GROUPS[8], len);
                        }
                        all_twin &= twin;
                        all16 &= address.is_multiple_of(16);
                    }
                    Some(view) => {
                        let bytes = crate::descriptor::host::placed_buffer_bytes(&view)
                            .map(|(start, len, _)| (start, len))
                            .or_else(|| match &view {
                                View::Shader(r, _) | View::Unordered(r, _, _) => {
                                    crate::resource::buffer_bytes(*r as This).map(|(at, len)| (at as u64, len))
                                }
                                _ => None,
                            });
                        match bytes {
                            Some((start, len)) => note_ref(REF_TABLE_BUFFER, start, len, own),
                            None => note_ref(REF_TABLE_TEXTURE, 0, 1, own),
                        }
                    }
                    None => {}
                }
            }
            if bit(cbv_own, group.slot) {
                crate::tally::add(&REF_GROUPS[0], 1);
                if all_twin {
                    crate::tally::add(&REF_GROUPS[2], 1);
                    if all16 {
                        crate::tally::add(&REF_GROUPS[3], 1);
                    }
                }
            } else if own {
                crate::tally::add(&REF_GROUPS[1], 1);
            }
            let class = if bit(cbv_own, group.slot) { 0 } else if own { 1 } else { 2 };
            let version = if crate::tablefill::active() { self.tablefill.version(compute, group.slot) } else { 0 };
            let now = (constants.0, others.0, version);
            // Per plan and slot as well as per table: another shader names
            // other entries of the same table, which is no rewrite.
            let key = table
                ^ (std::ptr::from_ref(plan) as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
                ^ u64::from(group.slot).wrapping_mul(0xc2b2_ae3d_27d4_eb4f);
            let (seen, fill) = records_between(self.table_records.insert(key, now), now);
            crate::tally::add(&TABLE_RECORDS[class * 4 + seen as usize], 1);
            if let Some(fill) = fill {
                crate::tally::add(&TABLE_RECORDS[fill as usize], 1);
            }
        }
    }

    /// `DARNER_TRANSIENT_CENSUS`: the tables of `plan` in the title's
    /// transient pool, their entries, and the slots shaders pick by index
    /// anywhere in the view heap (`crate::transient_census`). Only counts:
    /// reads the title's slots.
    fn note_transient(&self, plan: &TablePlan, compute: bool) {
        use crate::transient_census::{self as census, Kind};
        let pool = census::pool_range();
        for group in &plan.groups {
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(group.slot)) else {
                continue;
            };
            let Some(heap) = self.heap_of(table).filter(|heap| !heap.samplers()) else {
                continue;
            };
            let first = heap.index(table);
            let (mut pick, mut most) = (None, group.max_dword / 8);
            if let Some(first) = first {
                for index in &group.indexed {
                    let constant = self.user_value(compute, index.constant_slot, RootType::Constants, index.constant_dword);
                    let k = index.byte_offset.wrapping_add(constant << index.shift) / 32;
                    if let Some(slot) = first.checked_add(k).filter(|&slot| heap.handle(slot).is_some()) {
                        pick = pick.max(Some(slot));
                        most = most.max(k);
                    }
                }
            }
            let in_pool = pool.is_some_and(|(start, end)| (start..end).contains(&table));
            if !in_pool && pick.is_none() {
                continue;
            }
            let mut entries = Vec::new();
            let mut records = 0xcbf2_9ce4_8422_2325u64;
            if in_pool {
                for u in &group.entries {
                    let handle = table + u64::from(u.table_offset_dwords) * 4;
                    // SAFETY: a descriptor slot in title memory, as `note_table_refs` reads.
                    let record = unsafe { (handle as *const [u64; 4]).read_unaligned() };
                    for word in std::iter::once(u64::from(u.table_offset_dwords)).chain(record) {
                        records = (records ^ word).wrapping_mul(0x0000_0100_0000_01b3).rotate_left(17);
                    }
                    let mut constant = None;
                    let kind = match crate::descriptor::view(handle) {
                        None => Kind::Null,
                        Some(View::Constant(address, _)) => {
                            constant = Some(address);
                            Kind::Constant
                        }
                        Some(View::Unordered(..) | View::Placed(true, ..)) => Kind::Unordered,
                        Some(view @ View::Placed(false, ..)) => {
                            if crate::descriptor::host::placed_buffer_bytes(&view).is_some() { Kind::Buffer } else { Kind::Texture }
                        }
                        Some(View::Shader(r, _)) => {
                            if crate::resource::buffer_bytes(r as This).is_some() { Kind::Buffer } else { Kind::Texture }
                        }
                        Some(View::Sampler(_) | View::ConsoleSampler(_)) => continue,
                    };
                    entries.push((handle, kind, constant));
                }
            }
            let pool_slots = pool.and_then(|(start, end)| Some((heap.index(start)?, heap.index(end - 1)?)));
            census::table_used(census::Use {
                table,
                in_pool,
                slots: most + 1,
                records,
                entries,
                pick,
                dynamic: heap.host().map(|host| host.dynamic_taken()),
                pool_slots,
            });
        }
    }

    /// `DARNER_TABLE_BUFFERS=census`: what the entries of the tables of
    /// `plan` are, each table classified once a frame per content
    /// (`crate::table_buffers`). Only counts: reads the title's slots.
    fn note_table_buffers(&self, plan: &TablePlan, compute: bool) {
        let pool = crate::transient_census::pool_range();
        for group in &plan.groups {
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(group.slot)) else {
                continue;
            };
            if self.heap_of(table).is_none_or(|heap| heap.samplers()) {
                continue;
            }
            let mut records = 0xcbf2_9ce4_8422_2325u64;
            for u in &group.entries {
                let handle = table + u64::from(u.table_offset_dwords) * 4;
                // SAFETY: a descriptor slot in title memory, as `note_table_refs` reads.
                let record = unsafe { (handle as *const [u64; 2]).read_unaligned() };
                for word in std::iter::once(u64::from(u.table_offset_dwords)).chain(record) {
                    records = (records ^ word).wrapping_mul(0x0000_0100_0000_01b3).rotate_left(17);
                }
            }
            if !crate::table_buffers::table_bound(table, records) {
                continue;
            }
            let in_pool = pool.is_some_and(|(start, end)| (start..end).contains(&table));
            let mut t = crate::table_buffers::Table::new(in_pool);
            for u in &group.entries {
                let handle = table + u64::from(u.table_offset_dwords) * 4;
                t.entry(crate::descriptor::record_at(handle), crate::descriptor::view(handle).as_ref());
            }
            t.done();
        }
    }

    /// `DARNER_TABLE_BUFFERS=rows` with its self-check: one entry of every
    /// `DARNER_TABLE_BUFFERS_CHECK` of the view tables `plan` reads is
    /// resolved through the rows and compared with the host path
    /// (`crate::table_buffers::rows::check`). Reads the title's slots only.
    fn check_table_buffers(&self, plan: &TablePlan, compute: bool) {
        for group in &plan.groups {
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(group.slot)) else {
                continue;
            };
            if self.heap_of(table).is_none_or(|heap| heap.samplers()) {
                continue;
            }
            let Some(u) = crate::table_buffers::rows::check_due(group.entries.len()).and_then(|k| group.entries.get(k)) else {
                continue;
            };
            let handle = table + u64::from(u.table_offset_dwords) * 4;
            crate::table_buffers::rows::check(crate::descriptor::record_at(handle), crate::descriptor::view(handle).as_ref());
        }
    }

    /// `DARNER_TABLE_BUFFERS=shader` ([`crate::table_buffers::bind`]): for each
    /// table of `plan` in the scope asked for, its title index (noted for
    /// [`Self::host_word`]; `u32::MAX` for the others) and which of its entries
    /// a shader resolves from the rows as they stand now, by the rows' own
    /// resolving: per root parameter, a mask of its group's entries (the first
    /// 64) whose host work is skipped, and whether the table needs none at all
    /// (every entry DIRECT or null: bound with its index alone). DIRECT
    /// entries' piece or pool buffers are kept with the list. Nothing is
    /// skipped with `DARNER_TABLE_BUFFERS_VERIFY=1`. Empty with the switch off.
    ///
    /// A DIRECT entry is skipped only if every stage of the bound pipeline
    /// (`stages`) reads it resolved only (`bind::resolved_only`): a byte or
    /// 16-bit load, a typed load or a load at an entry the code computes
    /// reads the host view, which the host then makes as before. A null entry
    /// counts toward a table bound by its index alone only if the host slot
    /// at its place shows no view (a shader reads that slot for it).
    fn table_binds(&mut self, list: &HostList, plan: &TablePlan, compute: bool, stages: &[crate::pipeline::host::Stage]) -> Few<(u8, u64, bool), 16> {
        use crate::table_buffers::bind::{self, Decision, HostWhy};
        let mut out = Few::default();
        let Some(scope) = bind::scope() else {
            return out;
        };
        let verify = bind::verify();
        let pool = if scope == bind::Scope::Transient { crate::transient_census::pool_range() } else { None };
        for group in &plan.groups {
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(group.slot)) else {
                continue;
            };
            if self.heap_of(table).is_none_or(|heap| heap.samplers()) {
                continue;
            }
            bind::count(bind::TABLES, 1);
            let transient = pool.is_some_and(|(start, end)| (start..end).contains(&table));
            let index = if bind::qualifies(scope, compute, transient) { bind::index_of(table) } else { u32::MAX };
            match self.table_index.iter_mut().find(|t| t.0 == compute && t.1 == group.slot) {
                Some(t) => *t = (compute, group.slot, table, index),
                None => self.table_index.push((compute, group.slot, table, index)),
            }
            if index == u32::MAX {
                continue;
            }
            bind::count(bind::INDEXED, 1);
            BIND_SCRATCH.with_borrow_mut(|(decisions, asked, at, resolved)| {
                decisions.clear();
                asked.clear();
                at.clear();
                resolved.clear();
                for (e, u) in group.entries.iter().enumerate() {
                    // (Read as a buffer shader view on 32 bytes, and as nothing else there.)
                    let read = u.kind == ResourceType::Srv
                        && u.table_offset_dwords.is_multiple_of(8)
                        && !((group.has_uav || group.has_cbv) && group.entries.iter().any(|o| o.table_offset_dwords == u.table_offset_dwords && o.kind != ResourceType::Srv));
                    let why = if !read {
                        Some(HostWhy::NotRead)
                    } else if !group.indexed.is_empty() {
                        Some(HostWhy::Picked)
                    } else {
                        None
                    };
                    if let Some(why) = why {
                        bind::host(why);
                        decisions.push(Decision::Host);
                        continue;
                    }
                    let handle = table + u64::from(u.table_offset_dwords) * 4;
                    match crate::descriptor::record_at(handle) {
                        Some(record) => {
                            // (The shader's loads of structured elements, `lower.rs`'s `buffer`.)
                            let structured = u.stride >= 4 && u.stride.is_multiple_of(4);
                            asked.push((handle, record, structured));
                            at.push(e);
                            decisions.push(Decision::Host);
                        }
                        // (A null record has no row: the shader reads the host slot at
                        // the table's place for it, which must then show none.)
                        None if crate::descriptor::view(handle).is_none() => {
                            let shown_none = self.heap_of(table).is_some_and(|heap| {
                                heap.host().zip(heap.index(handle)).is_some_and(|(host, i)| i < host.count() && host.shows_none(i))
                            });
                            if shown_none {
                                bind::count(bind::NULL, 1);
                                decisions.push(Decision::Null);
                            } else {
                                bind::host(HostWhy::NullNotShown);
                                decisions.push(Decision::Host);
                            }
                        }
                        None => {
                            bind::host(HostWhy::Row(crate::table_buffers::rows::Reason::NotSrv));
                            decisions.push(Decision::Host);
                        }
                    }
                }
                if !asked.is_empty() && !crate::table_buffers::rows::resolve_bound(asked, resolved) {
                    for _ in asked.iter() {
                        bind::host(HostWhy::NotReady);
                    }
                }
                for (&e, r) in at.iter().zip(resolved.drain(..)) {
                    match r {
                        Ok((buffer, view)) => {
                            bind::count(bind::by_slot(view), 1);
                            // (Every stage's loads of it resolved by the shader.)
                            let k = group.entries[e].table_offset_dwords / 8;
                            let root = group.slot;
                            let read = stages.iter().map(|s| {
                                let t = s.translated();
                                (t.host.table_reads.iter().find(|r| r.slot == root), t.tables.declares(root, k))
                            });
                            if !bind::resolved_only(k, read) {
                                bind::count(bind::KEPT_FOR_LOAD, 1);
                                continue;
                            }
                            bind::count(bind::RESOLVED_ONLY, 1);
                            // What the shader reads lives as long as the list, as a
                            // refresh keeps a piece's buffer (`crate::shadow`).
                            if list.first_use(windows::core::Interface::as_raw(&buffer) as usize | 4) {
                                list.keep(&buffer);
                            }
                            decisions[e] = Decision::Direct;
                        }
                        Err(why) => bind::host(why),
                    }
                }
                if verify {
                    return;
                }
                let mask = decisions
                    .iter()
                    .take(64)
                    .enumerate()
                    .filter(|(_, d)| **d == Decision::Direct)
                    .fold(0u64, |mask, (e, _)| mask | 1 << e);
                let whole = decisions.len() <= 64 && bind::no_host_work(decisions);
                if whole {
                    bind::count(bind::NO_HOST_WORK, 1);
                }
                if mask != 0 {
                    out.push((group.slot, mask, whole));
                }
            });
        }
        out
    }

    /// The direct table entries of `plan` ([`Self::tables`]), with
    /// `DARNER_TABLEFILL` and `DARNER_TABLE_SAME` on: a group whose table the
    /// title filled, at the same version, for the same plan, brought up to
    /// date with nothing recorded in the host list since, is skipped whole.
    /// It is skipped exactly when every one of its entries would find itself
    /// in `SAME_ENTRIES` (its record is the same, as nothing writes a filled
    /// table; the epoch is the one each entry left), so a group with an
    /// unordered access view, which that cache never holds, is never skipped.
    /// Entries are walked in the plan's order as before, the epoch read at
    /// each.
    fn direct_described(&mut self, list: &HostList, plan: &TablePlan, compute: bool, fresh: &[u64; 4], binds: &Few<(u8, u64, bool), 16>) {
        use crate::tablefill::GroupKey;
        const MOST: usize = 16;
        let selected_slot = |slot: u8| fresh[usize::from(slot / 64)] & (1u64 << (slot % 64)) != 0;
        // Per group: its key (version 0: not described), the epoch each of
        // its entries left (None: not one yet; u64::MAX: not all the same),
        // and whether one read the tested depth target.
        let mut groups = [(GroupKey::default(), None::<u64>, false); MOST];
        let depth0 = TESTED_DEPTH.get().0;
        for (g, group) in plan.groups.iter().enumerate().take(MOST) {
            if !group.has_uav
                && !group.entries.is_empty()
                && !selected_slot(group.slot)
                && let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(group.slot))
                && let Some(heap) = self.heap_of(table)
            {
                groups[g].0 = GroupKey {
                    plan: std::ptr::from_ref(plan) as usize,
                    group: g,
                    compute,
                    version: self.tablefill.version(compute, group.slot),
                    heap: std::ptr::from_ref(heap) as usize,
                    depth: depth0,
                };
            }
        }
        let mut flusher: Option<crate::descriptor::host::QueueFlusher<'static>> = None;
        for &(g, e) in &plan.direct {
            let group = &plan.groups[g];
            if selected_slot(group.slot) {
                continue;
            }
            // (`DARNER_TABLE_BUFFERS=shader`: resolved by the shader. Its group
            // is not noted done: once its row turns HOST, a later draw must
            // bring it up to date.)
            if bound_direct(binds, group.slot, e) {
                crate::table_buffers::bind::count(crate::table_buffers::bind::SKIPPED, 1);
                if let Some(slot) = groups.get_mut(g) {
                    slot.1 = Some(u64::MAX);
                }
                continue;
            }
            let Some(slot) = groups.get_mut(g).filter(|x| x.0.version != 0) else {
                self.table_entry(list, &group.entries[e], compute, &mut flusher);
                continue;
            };
            if let Some(depth) = self.tablefill.done(&slot.0, list.epoch()) {
                // (Not noted again: an entry of it skipped here is good for
                // this epoch, not for one a later entry may leave.)
                slot.1 = Some(u64::MAX);
                if depth {
                    TESTED_DEPTH.set((depth0, true));
                }
                if e + 1 == group.entries.len() {
                    self.tablefill.skipped(group.entries.len() as u64);
                }
                continue;
            }
            let before = TESTED_DEPTH.get();
            TESTED_DEPTH.set((before.0, false));
            self.table_entry(list, &group.entries[e], compute, &mut flusher);
            let depth = TESTED_DEPTH.get().1;
            TESTED_DEPTH.set((before.0, before.1 || depth));
            let after = list.epoch();
            let slot = &mut groups[g];
            slot.2 |= depth;
            slot.1 = match slot.1 {
                None => Some(after),
                Some(was) if was == after => Some(after),
                _ => Some(u64::MAX),
            };
        }
        drop(flusher);
        for &(key, epoch, depth) in &groups {
            if key.version != 0
                && let Some(epoch) = epoch
                && epoch != u64::MAX
            {
                self.tablefill.note_done(key, epoch, depth);
            }
        }
    }

    /// The descriptors a shader reads through tables. Tables holding a
    /// constant buffer are made afresh for the draw in dynamic slots, with
    /// the constant data copied to upload memory when the list is
    /// submitted: the host wants constant buffers 256-byte aligned, the
    /// console only 16. Returns those tables' new byte offsets by root
    /// parameter; the other tables' slots are made from the title's.
    ///
    /// Within a list, the same table holding the same descriptors is made
    /// once: its constant data is copied at submission either way, and the
    /// big tables the world binds would otherwise take hundreds of slots per
    /// draw, wrapping the dynamic slots onto lists not yet submitted.
    /// See [`table_line`].
    pub(crate) fn tables(
        &mut self,
        list: &HostList,
        plan: &TablePlan,
        compute: bool,
        stages: &[crate::pipeline::host::Stage],
    ) -> Few<(u8, u32), 16> {
        #[cfg(feature = "diagnostics")]
        {
            // (Its counts, and those of what it calls, held on the thread
            // and added when it returns: `copystat::Batch`.)
            let _counts = crate::copystat::Batch::open();
            // (Timed with `DARNER_CALL_STATS=1` only, `copystat::timer`; counted always.)
            let started = crate::copystat::timer();
            let made = self.tables_inner(list, plan, compute, stages);
            crate::copystat::add(crate::copystat::C::TablesCalls, 1);
            crate::copystat::add_since(crate::copystat::C::TablesNs, started);
            made
        }
        #[cfg(not(feature = "diagnostics"))]
        self.tables_inner(list, plan, compute, stages)
    }

    fn tables_inner(
        &mut self,
        list: &HostList,
        plan: &TablePlan,
        compute: bool,
        stages: &[crate::pipeline::host::Stage],
    ) -> Few<(u8, u32), 16> {
        #[cfg(feature = "diagnostics")]
        let mut mark = crate::copystat::stage_mark();
        let mut fresh = [0u64; 4];
        let mut cbv_own = [0u64; 4];
        // Once for the call (`DARNER_AB` may change them meanwhile): whether
        // tables are shared, and the list views' way (its slab of slots).
        let shared = shared_tables();
        let fast_lv = crate::descriptor::host::fast_list_views();
        let selected_slot = |mask: &[u64; 4], slot: u8| mask[usize::from(slot / 64)] & (1u64 << (slot % 64)) != 0;
        crate::tally::add(&TABLES[0], plan.groups.len() as u64);
        crate::tally::add(&TABLES[2], plan.direct.len() as u64);
        for group in &plan.groups {
            let slot = group.slot;
            // (A table whose constant buffers all read in the graphics heap's
            // twin, `DARNER_CBV_ALIGN`, is mirrored at its place like others.)
            let cbvs_fresh = group.has_cbv
                && !(crate::heap_twin::cbv_direct()
                    && matches!(self.roots_ref(compute).get(usize::from(slot)), Some(&Root::Table(table)) if cbvs_direct(group, table)))
                && !(tables_raw_cbv()
                    && matches!(self.roots_ref(compute).get(usize::from(slot)), Some(&Root::Table(table)) if cbvs_raw(group, table)))
                // (`DARNER_PORTED_CORE_CONST`: so is one whose constant views all lie in the fed heap.)
                && !(crate::ported_core_const::on()
                    && matches!(self.roots_ref(compute).get(usize::from(slot)), Some(&Root::Table(table)) if cbvs_fed(group, table)));
            let snapshot = match self.roots_ref(compute).get(usize::from(slot)) {
                Some(&Root::Table(table)) => self.heap_of(table).is_some_and(|heap| {
                    heap.host()
                        .is_some_and(|host| group.needs_snapshot(heap, host.count(), table))
                }),
                _ => false,
            };
            let needs_snapshot = cbvs_fresh || snapshot;
            if needs_snapshot {
                crate::tally::add(&TABLES[1], 1);
                fresh[usize::from(slot / 64)] |= 1u64 << (slot % 64);
                if cbvs_fresh {
                    cbv_own[usize::from(slot / 64)] |= 1u64 << (slot % 64);
                }
            }
        }
        if ref_stats() {
            self.note_table_refs(plan, compute, &fresh, &cbv_own);
        }
        if crate::transient_census::on() {
            self.note_transient(plan, compute);
        }
        if crate::table_buffers::census() {
            self.note_table_buffers(plan, compute);
        } else if crate::table_buffers::rows::checking() {
            self.check_table_buffers(plan, compute);
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("tables.check", &mut mark);
        // `DARNER_TABLE_BUFFERS=shader`: the entries shaders resolve themselves.
        let binds = self.table_binds(list, plan, compute, stages);
        if crate::tablefill::active() && table_same() {
            self.direct_described(list, plan, compute, &fresh, &binds);
        } else {
            let mut flusher: Option<crate::descriptor::host::QueueFlusher<'static>> = None;
            for &(g, e) in &plan.direct {
                let group = &plan.groups[g];
                let entry = &group.entries[e];
                if selected_slot(&fresh, group.slot) {
                    continue;
                }
                if bound_direct(&binds, group.slot, e) {
                    crate::table_buffers::bind::count(crate::table_buffers::bind::SKIPPED, 1);
                    continue;
                }
                self.table_entry(list, entry, compute, &mut flusher);
            }
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("tables.direct", &mut mark);
        let mut made = Few::default();
        for group in &plan.groups {
            let slot = group.slot;
            if !selected_slot(&fresh, slot) {
                continue;
            }
            // `DARNER_TABLE_BUFFERS=shader`: every entry DIRECT or null, bound
            // with the table's index alone (its title offset, as at its place).
            if binds.iter().any(|b| b.0 == slot && b.2) {
                crate::table_buffers::bind::count(crate::table_buffers::bind::SKIPPED, group.entries.len() as u64);
                continue;
            }
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(slot)) else {
                continue;
            };
            let entries = &group.entries;
            let Some(heap) = self.heap_of(table) else {
                continue;
            };
            if heap.samplers() || (table - heap.start) % 32 != 0 {
                continue;
            }
            let Some(host) = heap.host() else {
                continue;
            };
            let mut selected: Few<u32, 16> = Few::default();
            for index in &group.indexed {
                let constant = self.user_value(
                    compute,
                    index.constant_slot,
                    RootType::Constants,
                    index.constant_dword,
                );
                // The shader adds i32 byte offsets and shifts by 5.
                selected.push(index.byte_offset.wrapping_add(constant << index.shift) / 32);
            }
            if selected.len() > 1 {
                selected.sort_unstable();
                selected.dedup();
            }
            let n = (group.max_dword / 8).max(selected.last().copied().unwrap_or(0)) + 1;
            let last = table.checked_add(u64::from(n - 1) * 32);
            if n > crate::descriptor::host::DYNAMIC
                || last.and_then(|handle| heap.index(handle)).is_none()
            {
                once!(slot, n, "fresh descriptor table exceeds the available span");
                continue;
            }
            // The table and what its entries hold (record words).
            #[cfg(feature = "diagnostics")]
            let hash_started = crate::copystat::timer();
            let key = {
                let mut h = RecordHash::default();
                for k in 0..n {
                    let at = table + u64::from(k) * 32;
                    // SAFETY: a descriptor slot in title memory.
                    h.add(unsafe { (at as *const [u32; 3]).read_unaligned() });
                }
                // (Slots left null for constant buffers read as root views make
                // another table than one with their views.)
                for &k in &group.rooted {
                    h.add([k, u32::MAX, 0x726f_6f74]);
                }
                (table, n, h.0)
            };
            #[cfg(feature = "diagnostics")]
            {
                crate::copystat::add_since(crate::copystat::C::HashNs, hash_started);
                crate::copystat::add(crate::copystat::C::HashRecords, u64::from(n));
            }
            // Who reads of it, and as what, as far as [`readable`] goes by it.
            let reader = ReadyReader {
                plan: std::ptr::from_ref(plan) as usize,
                tested_depth: TESTED_DEPTH.get().0,
                direct_len: plan.direct.len() as u32,
                stores: STORES.get(),
                depth: false,
            };
            let heap_key = (std::ptr::from_ref(heap) as usize, key);
            if shared
                && !self.fresh_tables.contains_key(&key)
                && let Some(first) = SharedTables::find(heap_key, host.id())
            {
                // Another list made it this frame, with no constant views in
                // it: its slots are used as they are, brought up to date for
                // this list's draw below.
                self.shared.push((heap_key.0, host.id(), first));
                self.fresh_tables.insert(key, FreshTable { first, epoch: 0, ready: Vec::new() });
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("tables.key", &mut mark);
            if let Some(known) = self.fresh_tables.get_mut(&key) {
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::TableHits, 1);
                let first = known.first;
                // This reader had it brought up to date, and nothing in the
                // list changed since: nothing to do again.
                let once = ready_once() && selected.is_empty() && !group.has_uav;
                if once && let Some(depth) = known.find_ready(list.epoch(), &reader) {
                    crate::tally::add(&TABLES[3], 1);
                    if depth {
                        TESTED_DEPTH.set((reader.tested_depth, true));
                    }
                    #[cfg(feature = "diagnostics")]
                    crate::copystat::stage("tables.hit", &mut mark);
                    made.push((slot, first * 32));
                    continue;
                }
                let depth_before = TESTED_DEPTH.get();
                TESTED_DEPTH.set((depth_before.0, false));
                crate::tally::add(&TABLES[4], 1);
                crate::tally::add(&TABLES[10], entries.len() as u64);
                for u in entries.iter().filter(|u| u.kind != ResourceType::Cbv) {
                    let handle = table + u64::from(u.table_offset_dwords) * 4;
                    if let Some(view) = crate::descriptor::view(handle) {
                        readable(list, u.kind, &view);
                    }
                }
                for &k in selected.iter() {
                    if group.entry(k).is_some() {
                        continue;
                    }
                    let handle = table + u64::from(k) * 32;
                    if let Some(view) = crate::descriptor::view(handle)
                        && let Some(kind) = view_kind(&view)
                    {
                        readable(list, kind, &view);
                    }
                }
                let depth = TESTED_DEPTH.get().1;
                TESTED_DEPTH.set((depth_before.0, depth_before.1 || depth));
                // (`known` as found above: nothing here changes the map.)
                if once {
                    // (The epoch as it is now: what this changed itself it
                    // need not do again.)
                    known.note_ready(list.epoch(), reader, depth);
                }
                #[cfg(feature = "diagnostics")]
                crate::copystat::stage("tables.hit", &mut mark);
                made.push((slot, first * 32));
                continue;
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::TableMisses, 1);
            let use_slab = fast_lv && !shared;
            let mut from_slab = false;
            let first_opt = if use_slab
                && self.dyn_slab.0 == heap_key.0
                && self.dyn_slab.1 == host.id()
                && self.dyn_slab.3 >= n
            {
                let f = self.dyn_slab.2;
                self.dyn_slab.2 += n;
                self.dyn_slab.3 -= n;
                from_slab = true;
                Some(f)
            } else if use_slab && n < 32 {
                const SLAB: u32 = 32;
                if let Some(slab_first) = host.dynamic(SLAB) {
                    self.dynamic.push((heap_key.0, host.id(), slab_first, SLAB));
                    self.dyn_slab = (heap_key.0, host.id(), slab_first + n, SLAB - n);
                    from_slab = true;
                    Some(slab_first)
                } else {
                    host.dynamic(n)
                        .or_else(|| unparked_room(heap_key.0, host, n))
                        .or_else(|| {
                            crate::host::settle_for_fence(crate::host::Settler::OutOfSlots);
                            host.dynamic(n)
                        })
                }
            } else {
                host.dynamic(n)
                    .or_else(|| unparked_room(heap_key.0, host, n))
                    .or_else(|| {
                        crate::host::settle_for_fence(crate::host::Settler::OutOfSlots);
                        host.dynamic(n)
                    })
            };
            let Some(first) = first_opt else {
                // No room, but another list made a table of the same
                // records this frame at another table: the draw reads that
                // run, and this table's title slots are marked a table's as
                // a made one's are.
                if shared
                    && same_tables()
                    && let Some(first) = SharedTables::find_same(heap_key.0, host.id(), n, key.2)
                {
                    #[cfg(feature = "diagnostics")]
                    {
                        crate::copystat::add(crate::copystat::C::FreshSameUsed, 1);
                        crate::copystat::add(crate::copystat::C::FreshSameUsedSlots, u64::from(n));
                    }
                    self.shared.push((heap_key.0, host.id(), first));
                    self.fresh_tables.insert(key, FreshTable { first, epoch: 0, ready: Vec::new() });
                    for u in entries.iter().filter(|u| u.kind != ResourceType::Cbv) {
                        let handle = table + u64::from(u.table_offset_dwords) * 4;
                        if let Some(view) = crate::descriptor::view(handle) {
                            readable(list, u.kind, &view);
                        }
                    }
                    for &k in selected.iter() {
                        if group.entry(k).is_some() {
                            continue;
                        }
                        let handle = table + u64::from(k) * 32;
                        if let Some(view) = crate::descriptor::view(handle)
                            && let Some(kind) = view_kind(&view)
                        {
                            readable(list, kind, &view);
                        }
                    }
                    if let Some(title) = heap.index(table).filter(|first| first + n <= host.count()) {
                        for k in 0..n {
                            let named = group.entry(k).is_some();
                            let read = named || selected.binary_search(&k).is_ok();
                            if n <= 64 || named {
                                host.slot_tabled(title + k);
                            }
                            let at = table + u64::from(k) * 32;
                            if let Some(view) = crate::descriptor::view(at)
                                && crate::descriptor::host::is_texture_view(&view)
                            {
                                host.texture_slot_tabled(title + k, read);
                                if read {
                                    host.mirror_after(list, title + k, at);
                                }
                            }
                        }
                    }
                    made.push((slot, first * 32));
                    continue;
                }
                // The draw must not run with the title's own offsets
                // (slots never made for it); `bind` drops it.
                made.push((slot, u32::MAX));
                continue;
            };
            crate::tally::add(&TABLES[5], 1);
            crate::tally::add(&TABLES[6], u64::from(n));
            crate::tally::add(&TABLES[9], u64::from(n > 64));
            // `DARNER_REF_STATS`: the same by the chunk class the table begins in.
            let made_chunk = if ref_stats() { heap.index(table).map(|first| chunk_class(first) * 4) } else { None };
            if let Some(class) = made_chunk {
                crate::tally::add(&MADE_CHUNKS[class], 1);
                crate::tally::add(&MADE_CHUNKS[class + 1], u64::from(n));
            }
            self.fresh_tables.insert(key, FreshTable { first, epoch: 0, ready: Vec::new() });
            // A constant view's bytes are this list's (copied at its
            // submission), so a table holding one is not shared.
            let mut constants = false;
            // The title's own slots of this table: what the draw reads of
            // them it brings up to date here, in the dynamic slots.
            let title_first = heap.index(table).filter(|first| first + n <= host.count());
            // They are such a table's, whatever they hold. (Of a big one,
            // which may lie over slots shaders pick by index, only the ones
            // the shader names.)
            if let Some(title) = title_first {
                for k in (0..n).filter(|&k| n <= 64 || group.entry(k).is_some()) {
                    host.slot_tabled(title + k);
                }
            }
            let list_views = crate::descriptor::host::list_views();
            if self.recording == 0 {
                static NEXT: AtomicU64 = AtomicU64::new(1);
                self.recording = NEXT.fetch_add(1, Ordering::Relaxed);
            }
            let recording = self.recording;
            let card_table = CARD_TABLE.get();
            let mut copy_batch = crate::descriptor::host::CopyBatch::new();
            if fast_lv {
                crate::host::settle();
            }
            let list_epoch = list.epoch();
            // (Its calls counted; timed with `DARNER_CALL_STATS=1` only.)
            #[cfg(feature = "diagnostics")]
            let fill_started = {
                crate::copystat::fill_begin();
                crate::copystat::timer()
            };
            // The whole range: a shader may index past the entries its
            // used-resource list names (descriptor arrays).
            for k in 0..n {
                let index = first + k;
                // A constant buffer the shader reads as a root view
                // (`DARNER_TABLE_CBV_ROOT`): nothing reads it here.
                if group.rooted.binary_search(&k).is_ok() {
                    host.make_null(index);
                    continue;
                }
                let used = group.entry(k);
                // A small placed buffer the shader reads, from its copy on
                // the card. The copy is this list's: the table is not shared.
                if card_table
                    && used.is_some_and(|u| u.kind == ResourceType::Srv)
                    && let Some(view @ View::Placed(false, ..)) = crate::descriptor::view(table + u64::from(k) * 32)
                    && let Some((start, len, element)) = crate::descriptor::host::placed_buffer_bytes(&view)
                    && let Some(shadow) = crate::shadow::find(start, len)
                    && let Some((ring, at)) = list.card_copy(&shadow, start, len, element)
                    && host.placed_copy_at(index, &view, &ring, at)
                {
                    readable(list, ResourceType::Srv, &view);
                    constants = true;
                    continue;
                }
                // A view this list has made before: its descriptor copied,
                // and nothing more if nothing changed in the list since.
                if list_views
                    && let Some(words) = crate::descriptor::record_at(table + u64::from(k) * 32)
                    && let Some((mut listed, buf_copy)) = crate::copystat::listed(|| {
                        host.make_listed_batched(
                            recording,
                            list_epoch,
                            TESTED_DEPTH.get().0,
                            words,
                            index,
                            &mut copy_batch,
                            fast_lv,
                        )
                    })
                {
                    crate::tally::add(&TABLES[7], 1);
                    if let Some(class) = made_chunk {
                        crate::tally::add(&MADE_CHUNKS[class + 2], 1);
                    }
                    #[cfg(feature = "diagnostics")]
                    crate::copystat::add(crate::copystat::C::ListedHits, 1);
                    let kind = used
                        .map(|u| u.kind)
                        .or_else(|| selected.binary_search(&k).ok().and(listed.kind));
                    let was = (listed.ready, listed.tabled);
                    if let Some(kind) = kind {
                        let tested = TESTED_DEPTH.get();
                        if kind == ResourceType::Srv && listed.ready.0 == list.epoch() && listed.ready.1 == tested.0 {
                            if listed.ready.2 {
                                TESTED_DEPTH.set((tested.0, true));
                            }
                        } else if let Some((shadow, address, len)) = buf_copy {
                            // Fast path: cached buffer shadow from ListView (no listed_view(),
                            // View::clone(), placed_texture(), or shadow::find()).
                            let _naming = crate::winused::naming(crate::winused::Namer::Table);
                            shadow.refresh(list, address, len);
                            if kind == ResourceType::Uav {
                                if STORES.get() || !write_skip() {
                                    shadow.shader_writes(list, address, len, 0);
                                }
                            } else {
                                listed.ready = (list.epoch(), tested.0, false);
                            }
                        } else if let Some(view) = crate::descriptor::host::listed_view(recording, words) {
                            let _ = crate::residency::take_staging_deferred();
                            TESTED_DEPTH.set((tested.0, false));
                            readable(list, kind, &view);
                            let depth = TESTED_DEPTH.get().1;
                            TESTED_DEPTH.set((tested.0, tested.1 || depth));
                            if kind == ResourceType::Srv && !crate::residency::take_staging_deferred() {
                                listed.ready = (list.epoch(), tested.0, depth);
                            }
                        }
                    }
                    // (Told once per record and recording; with
                    // `DARNER_TABLED_REREAD=1` also of a slot the queue
                    // holds again since: written after its first read.)
                    if let Some(title) = title_first
                        && listed.texture
                        && (listed.tabled != Some((title + k, kind.is_some()))
                            || (crate::descriptor::host::tabled_reread()
                                && kind.is_some()
                                && host.texture_slot_queued(title + k)))
                    {
                        listed.tabled = Some((title + k, kind.is_some()));
                        host.texture_slot_tabled(title + k, kind.is_some());
                        if kind.is_some() {
                            host.mirror_after(list, title + k, table + u64::from(k) * 32);
                        }
                    }
                    if was != (listed.ready, listed.tabled) {
                        crate::descriptor::host::note_listed(recording, words, listed);
                    }
                    continue;
                }
                crate::tally::add(&TABLES[8], 1);
                if let Some(class) = made_chunk {
                    crate::tally::add(&MADE_CHUNKS[class + 3], 1);
                }
                match crate::descriptor::view(table + u64::from(k) * 32) {
                    Some(View::Constant(address, size)) => {
                        constants = true;
                        constant_at(list, std::ptr::from_ref(heap) as usize, host, index, address, size);
                    }
                    Some(view) => {
                        #[cfg(feature = "diagnostics")]
                        crate::copystat::add(crate::copystat::C::CreateViews, 1);
                        let made = host.make_at(index, &view);
                        let kind = used.map(|u| u.kind).or_else(|| {
                            selected.binary_search(&k).ok().and_then(|_| view_kind(&view))
                        });
                        if let Some(kind) = kind {
                            readable(list, kind, &view);
                        }
                        // Not made: the neutral texture, unless
                        // `DARNER_NO_NEUTRAL` makes it now that its upload
                        // is in this list, or shows its tiny copy.
                        if !made && crate::descriptor::host::is_texture_view(&view) {
                            // (`DARNER_STREAM_STAGES`: a read of it is one of the title's slot.)
                            let _reading = crate::stagetimes::standwait::reading(
                                std::ptr::from_ref(host) as usize,
                                title_first.map(|title| title + k),
                            );
                            host.table_slot_unmade(index, &view, kind.is_some());
                        }
                        // The title's slot is a table's: out of the queue
                        // of textures picked by index if the draw read it
                        // (its texture is up to date now), and made in
                        // place as the texture pass would have made it,
                        // for a shader that picks it by index all the same.
                        if let Some(title) = title_first
                            && crate::descriptor::host::is_texture_view(&view)
                        {
                            host.texture_slot_tabled(title + k, kind.is_some());
                            if kind.is_some() {
                                host.mirror_after(list, title + k, table + u64::from(k) * 32);
                            }
                        }
                    }
                    None => {
                        host.make_null(index);
                        if used.is_some() {
                            once!(slot, "a table entry without a view");
                        }
                    }
                }
            }
            copy_batch.flush();
            #[cfg(feature = "diagnostics")]
            {
                let fill_ns = crate::copystat::since(fill_started);
                crate::copystat::add(crate::copystat::C::FillNs, fill_ns);
                crate::copystat::fill_end(fill_ns);
                crate::copystat::add(crate::copystat::C::FillSlots, u64::from(n));
            }
            if shared && !constants {
                SharedTables::add(heap_key, host.id(), first, n);
                self.shared.push((heap_key.0, host.id(), first));
            } else if !from_slab {
                self.dynamic.push((heap_key.0, host.id(), first, n));
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("tables.new", &mut mark);
            made.push((slot, first * 32));
        }
        made
    }

    /// The first draws, at debug level: what they bind and read
    /// (diagnostics builds).
    #[cfg(feature = "diagnostics")]
    fn trace(&self, kind: &str, count: u32, first: u32) {
        static TRACED: AtomicU64 = AtomicU64::new(0);
        if !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }
        let listed = crate::capture::listed(crate::queue::presented() + 1);
        let logged = listed || TRACED.fetch_add(1, Ordering::Relaxed) < 64;
        let targets: Vec<String> = self
            .targets
            .iter()
            .filter_map(|&t| crate::resource::host_made(t as This))
            .map(|t| {
                // SAFETY: a live resource.
                let d = unsafe { t.GetDesc() };
                format!("{}x{} f{}", d.Width, d.Height, d.Format.0)
            })
            .collect();
        let v = self.vertex[0];
        let line = format!(
            "{kind} {count} from {first} topology {} pipeline {:#x} targets {targets:?} vb {:#x}+{} stride {} reads {:?}",
            self.topology,
            self.pipeline,
            v.address,
            v.size,
            v.stride,
            self.reads(false)
        );
        if logged {
            tracing::debug!("draw {line}");
        }
        let mut frame = FRAME.lock().unwrap_or_else(|e| e.into_inner());
        if frame.len() < 256 {
            frame.push(line);
        }
    }

    /// What a draw's shaders read, one line per used resource (diagnostics
    /// builds).
    #[cfg(feature = "diagnostics")]
    fn reads(&self, compute: bool) -> Vec<String> {
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return vec!["no host pipeline".into()];
        };
        let mut out = Vec::new();
        for stage in &p.stages {
            let t = stage.translated();
            for u in &t.used {
                let what = match (u.root, self.roots_ref(compute).get(usize::from(u.slot))) {
                    (RootType::Table, Some(Root::Table(table))) => {
                        // The handle only: a table the list has moved past can name memory given
                        // back (the streaming arena), and reading it there faults.
                        let handle = table + u64::from(u.table_offset_dwords) * 4;
                        format!("table slot {handle:#x}")
                    }
                    (root, _) => format!("{root:?}"),
                };
                out.push(format!(
                    "{} {:?} s{}+{}: {what}",
                    stage.shader.hash, u.kind, u.slot, u.table_offset_dwords
                ));
            }
        }
        out
    }

    fn record_framegen_camera(&self, list: &HostList) {
        if !crate::streamline::fsr::ml_active() {
            return;
        }
        let Some(pipeline) = crate::pipeline::host_pipeline(self.pipeline as This) else { return };
        // The fullscreen velocity pass verified in an upstream report.
        if !pipeline.stages.iter().any(|stage| stage.shader.hash == "4adcfeaa24ae6450")
            || !pipeline.stages.iter().any(|stage| stage.shader.hash == "9ab96b7a002d6ac8")
        {
            return;
        }
        let Some(Root::Table(table)) = self.roots_ref(false).get(1) else { return };
        let Some(handle) = table.checked_add(8 * 4) else { return };
        let Some(View::Constant(address, size)) = crate::descriptor::view(handle) else { return };
        let Some(viewport) = self.viewports.first() else { return };
        crate::streamline::fsr::camera::record(list, address, size, [viewport.Width, viewport.Height]);
    }

    pub(crate) fn draw(
        &mut self,
        list: &HostList,
        vertices: u32,
        instances: u32,
        first: u32,
        first_instance: u32,
    ) {
        self.window = None;
        if vertices == 0 || instances == 0 {
            return;
        }
        #[cfg(feature = "diagnostics")]
        self.trace("draw", vertices, first);
        if crate::streamline::hudless_wanted() {
            self.before_shown_target(list, vertices == 3 && instances == 1);
        }
        // Our barriers for the draw wait for it (`DARNER_BARRIER_BATCH`).
        let _queue = crate::barstat::queue_here();
        let ready = self.prepare(list, false);
        // A pipeline with the rectangle geometry stage draws the title's
        // vertices as they are; any other gets its rectangles expanded.
        let rects = self.topology == RECTANGLES && !self.completes_rects();
        let expanded = if rects {
            (vertices / 3).checked_mul(6)
        } else {
            Some(vertices)
        };
        let ran = ready
            && expanded.is_some()
            && (!rects || self.rectangles(list, vertices, first));
        if rects {
            // (The expansion set vertex buffers of its own on the host list.)
            self.recorded.vertex_set();
        }
        if ran {
            // Rectangles were expanded into their own vertex buffers.
            let (count, from) = if rects {
                (expanded.unwrap_or(0), 0)
            } else {
                (vertices, first)
            };
            #[cfg(feature = "diagnostics")]
            list.note_op(|| self.op_text(format!("draw {count}x{instances}"), false));
            // (From the port source: the HUD layout's viewport, `crate::hud_layout`.)
            let hud = self.hud_viewport();
            let frontend =
                hud.or_else(|| if count == 3 && instances == 1 { self.native_frontend_viewport() } else { None });
            if let Some(viewport) = hud {
                self.set_hud_scissors(list, viewport);
            }
            if let Some(viewport) = frontend {
                viewports(list, &[viewport]);
            }
            crate::barstat::work(&list.list, crate::barstat::Work::Other);
            if !crate::gpuskip::skip_pipeline(self.pipeline as This, false) {
                // SAFETY: an open list with everything set.
                unsafe {
                    list.list
                        .DrawInstanced(count, instances, from, first_instance)
                };
            }
            if hud.is_some() {
                self.sync_scissors(list, true);
            }
            if frontend.is_some() {
                viewports(list, &self.viewports);
            }
            if count == 3 && instances == 1 {
                self.record_framegen_camera(list);
            }
            self.drew(crate::pipeline::host_pipeline(self.pipeline as This));
            self.finish_depth_writes(list);
            crate::tally::add(&DRAWN, 1);
        }
        if !ran {
            list.taint_queries();
            not_run(self.pipeline as This);
            #[cfg(feature = "diagnostics")]
            dropped(self.pipeline);
        }
    }

    /// With frame generation (`crate::streamline`), before a draw into one
    /// colour target without depth: if the target is one the title presents,
    /// the draw is told there, where the colour without the interface is
    /// copied in front of the title's interface composite. `triangle`: one
    /// triangle, one instance (the composite's shape). Only copies and
    /// barriers are recorded; the target is moved back to a render target by
    /// the draw's own preparation.
    fn before_shown_target(&self, list: &HostList, triangle: bool) {
        if self.depth != 0 {
            return;
        }
        let &[target] = self.targets.as_slice() else {
            return;
        };
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return;
        };
        if p.compute || p.mesh {
            return;
        }
        crate::streamline::before_target_draw(list, target as This, p, triangle);
    }

    /// Whether the bound pipeline completes rectangles itself, in the
    /// geometry stage rectangle pipelines get (`HostPipeline::rects`).
    fn completes_rects(&self) -> bool {
        crate::pipeline::host_pipeline(self.pipeline as This).is_some_and(|p| p.rects)
    }

    /// From the port source: the title's scissors, authored on the 3840x2160 canvas,
    /// mapped into the HUD layout's `viewport` ([`Self::hud_viewport`]) and
    /// clamped to the bound targets as Darner's own are. The draw puts the
    /// title's back after it ([`Self::sync_scissors`]).
    fn set_hud_scissors(&self, list: &HostList, viewport: D3D12_VIEWPORT) {
        if self.scissors.is_empty() {
            return;
        }
        let rects: Vec<RECT> = self
            .scissors
            .iter()
            .map(|r| {
                clamp_scissor(
                    RECT {
                        left: (viewport.TopLeftX + r.left as f32 * viewport.Width / 3840.0).floor() as i32,
                        right: (viewport.TopLeftX + r.right as f32 * viewport.Width / 3840.0).ceil() as i32,
                        top: (viewport.TopLeftY + r.top as f32 * viewport.Height / 2160.0).floor() as i32,
                        bottom: (viewport.TopLeftY + r.bottom as f32 * viewport.Height / 2160.0).ceil() as i32,
                    },
                    self.target_bounds,
                )
            })
            .collect();
        scissors(list, &rects);
    }

    /// From the port source: with the HUD layout on (`crate::hud_layout::active`, the
    /// F1 minimap placement and scale on a native output), the viewport a
    /// HUD draw into the 3840x2160 interface target is made under: the
    /// radar group (its stencil quad, the radar texture, then its clock and
    /// glyph) placed and scaled as asked, the rest of the HUD on the
    /// layout's stage. `None` for any other draw.
    fn hud_viewport(&mut self) -> Option<D3D12_VIEWPORT> {
        if !crate::hud_layout::active() {
            return None;
        }
        let &[target] = self.targets.as_slice() else { return None };
        let resource = crate::resource::host_copy_made(target as This)?;
        // SAFETY: the shared host copy remains live for this query.
        let desc = unsafe { resource.texture.GetDesc() };
        let [viewport] = self.viewports.as_slice() else { return None };
        let viewport = *viewport;
        if (desc.Width, desc.Height, desc.Format.0) != (3840, 2160, 28)
            || (viewport.TopLeftX, viewport.TopLeftY, viewport.Width, viewport.Height) != (0.0, 0.0, 3840.0, 2160.0)
        {
            return None;
        }
        let pipeline = crate::pipeline::host_pipeline(self.pipeline as This)?;
        // A stencil quad begins the radar background group. Identify its
        // geometry as well as its shader, since menus use the same shader.
        if pipeline.stages.iter().any(|s| s.shader.hash == "2372f66e8b65736f") {
            let matched = (|| {
                let Root::Table(table) = self.roots_ref(false).first()? else { return None };
                let View::Constant(address, 768) = crate::descriptor::view(*table)? else { return None };
                let mut bytes = [0u8; 16];
                if !crate::host::read_into(address as *const u8, &mut bytes) {
                    return None;
                }
                let x = f32::from_le_bytes(bytes[..4].try_into().ok()?);
                let translation = f32::from_le_bytes(bytes[12..].try_into().ok()?);
                Some((x - 0.3229167).abs() < 0.0001 && (translation + 0.97083336).abs() < 0.0001)
            })()
            .unwrap_or(false);
            self.hud_radar_group = u8::from(matched);
        }
        let minimap = (|| {
            if !pipeline.stages.iter().any(|s| s.shader.hash == "67e814f3c3be6dac")
                || !pipeline.stages.iter().any(|s| s.shader.hash == "46447d58f4954cd1")
            {
                return None;
            }
            let Root::Table(table) = self.roots_ref(false).first()? else { return None };
            let View::Shader(source, _) = crate::descriptor::view(*table)? else { return None };
            let source = crate::resource::host_copy_made(source as This)?;
            // SAFETY: the shared host copy remains live for this query.
            let source = unsafe { source.texture.GetDesc() };
            // The isolated radar surface observed in the retail Series X capture.
            Some((source.Width, source.Height, source.Format.0) == (994, 624, 87))
        })()
        .unwrap_or(false);
        let radar_group = self.hud_radar_group != 0;
        if minimap {
            // The adjacent clock and mouse glyph are submitted after the
            // radar texture, until the next stencil group starts.
            self.hud_radar_group = 2;
        }
        crate::hud_layout::viewport(viewport, minimap || radar_group)
    }

    /// With a 1440p output (`DARNER_NATIVE_1440P=1`, set by the runner when
    /// it patches the image for it): the frontend's last triangle is drawn
    /// in output pixels, but some screens project it against the legacy
    /// 3840x2160 canvas; for that draw the viewport is the canvas, so that
    /// the projection lands on the output-sized target (2560x1440, or the
    /// output the runner names in `DARNER_NATIVE_OUTPUT`, 3440x1440 on a
    /// 21:9 monitor). The scissor and target stay the output's. From
    /// a contributor's fork (`State::native_frontend_viewport`, GPL-3.0-or-later).
    fn native_frontend_viewport(&self) -> Option<D3D12_VIEWPORT> {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ENABLED.get_or_init(|| std::env::var("DARNER_NATIVE_1440P").as_deref() == Ok("1"))
            || self.depth != 0
        {
            return None;
        }
        let [viewport] = self.viewports.as_slice() else {
            return None;
        };
        static OUTPUT: std::sync::OnceLock<(f32, f32)> = std::sync::OnceLock::new();
        let &(width, height) =
            OUTPUT.get_or_init(|| native_output_size(std::env::var("DARNER_NATIVE_OUTPUT").ok().as_deref()));
        if (viewport.TopLeftX, viewport.TopLeftY, viewport.Width, viewport.Height) != (0.0, 0.0, width, height) {
            return None;
        }
        let pipeline = crate::pipeline::host_pipeline(self.pipeline as This)?;
        if !pipeline.stages.iter().any(|stage| stage.shader.hash == "0602c2384acbb3b2")
            || !pipeline.stages.iter().any(|stage| stage.shader.hash == "a78d088fa55aa495")
        {
            return None;
        }
        let Root::Table(table) = self.roots_ref(false).first()? else {
            return None;
        };
        let View::Constant(address, 480) = crate::descriptor::view(table.checked_add(64)?)? else {
            return None;
        };
        let mut matrix = [0u8; 64];
        if !crate::host::read_into(address.checked_add(64)? as *const u8, &mut matrix) {
            return None;
        }
        #[rustfmt::skip]
        let legacy_projection: [f32; 16] = [
            2.0 / 3840.0, 0.0, 0.0, 0.0,
            0.0, -2.0 / 2160.0, 0.0, 0.0,
            0.0, 0.0, -1.0, 0.0,
            -1.0, 1.0, 0.0, 1.0,
        ];
        if !matrix.as_chunks::<4>().0.iter().zip(legacy_projection).all(|(word, expected)| f32::from_le_bytes(*word) == expected)
        {
            return None;
        }
        static FIRST: std::sync::Once = std::sync::Once::new();
        FIRST.call_once(|| tracing::info!("the frontend's legacy 4K projection drawn on the 1440p target"));
        Some(D3D12_VIEWPORT { Width: 3840.0, Height: 2160.0, ..*viewport })
    }

    /// Binds vertex buffers holding the rectangles of vertices `first..first
    /// + count` as triangles, made when the list is submitted.
    fn rectangles(&self, list: &HostList, count: u32, first: u32) -> bool {
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return false;
        };
        for slot in 0..32 {
            let elements: Vec<(u32, u32)> = p
                .inputs
                .iter()
                .filter(|e| e.slot == slot && !e.per_instance)
                .map(|e| (e.offset, e.format))
                .collect();
            if elements.is_empty() {
                continue;
            }
            let v = self.vertex[slot as usize];
            let Some((from, src_bytes, dst_bytes)) = rectangle_vertex_bounds(v, count, first)
                .filter(|&(from, src_bytes, _)| crate::shadow::find(from, src_bytes).is_some())
            else {
                once!(slot, "rectangle vertices outside their buffer");
                return false;
            };
            // A piece's address is not memory: its system copy is read (`crate::pieces`, as
            // CNF-Larp does); with no live piece there, nothing is drawn.
            let address = from;
            let from = crate::pieces::readable(from, src_bytes, crate::pieces::Reader::Rects);
            if crate::pieces::holds(from, 1) {
                once!(slot, "rectangle vertices at a piece's address with no piece, not drawn");
                return false;
            }
            let system_copy = from != address;
            let Some((gpu, to)) = list.scratch(u64::from(dst_bytes)) else {
                return false;
            };
            let (from, to, stride) = (from as usize, to as usize, v.stride as usize);
            let (src_len, dst_len) = (src_bytes as usize, dst_bytes as usize);
            list.defer_host_read(from, src_len, move || {
                if system_copy {
                    // The system copy may be gone by submission (the streaming allocator gives
                    // its pages back unordered with it): zeros then, triangles of no area.
                    let mut read = vec![0u8; src_len];
                    // SAFETY: the list's scratch memory, `dst_len` bytes.
                    let dst = unsafe { std::slice::from_raw_parts_mut(to as *mut u8, dst_len) };
                    if crate::host::read_into(from as *const u8, &mut read) {
                        crate::primitive::expand_rects(&read, dst, stride, &elements);
                    } else {
                        dst.fill(0);
                        crate::pieces::rects_gone();
                    }
                    return;
                }
                // The vertices are read through the kernel, at submission; in
                // place only if that fails, with no change of mapping under
                // the read (see `crate::watch::title_memory_reading`): while
                // the world streams a change is under way most of the time,
                // and this is the thread that submits.
                let mut read = vec![0u8; src_len];
                let held = (!crate::host::read_into(from as *const u8, &mut read)).then(crate::watch::title_memory_reading);
                // SAFETY: the vertices lie in a title buffer (checked when
                // recorded) and the scratch memory is the list's.
                let (src, dst) = unsafe {
                    (
                        if held.is_some() { std::slice::from_raw_parts(from as *const u8, src_len) } else { &read[..] },
                        std::slice::from_raw_parts_mut(to as *mut u8, dst_len),
                    )
                };
                crate::primitive::expand_rects(src, dst, stride, &elements);
            });
            let view = D3D12_VERTEX_BUFFER_VIEW {
                BufferLocation: gpu,
                SizeInBytes: dst_bytes,
                StrideInBytes: v.stride,
            };
            // SAFETY: an open list; the view names live scratch memory.
            unsafe { list.list.IASetVertexBuffers(slot, Some(&[view])) };
        }
        true
    }

    pub(crate) fn draw_indexed(
        &mut self,
        list: &HostList,
        indices: u32,
        instances: u32,
        first: u32,
        base: i32,
        first_instance: u32,
    ) {
        self.window = None;
        if indices == 0 || instances == 0 {
            return;
        }
        #[cfg(feature = "diagnostics")]
        self.trace("indexed", indices, first);
        if crate::streamline::hudless_wanted() {
            self.before_shown_target(list, false);
        }
        // Indexed rectangles are drawn by the rectangle geometry stage
        // alone (nothing expands them on the CPU).
        let lost = self.topology == RECTANGLES && !self.completes_rects();
        if lost {
            once!("indexed rectangles not drawn");
        }
        // Our barriers for the draw wait for it (`DARNER_BARRIER_BATCH`).
        let _queue = crate::barstat::queue_here();
        let ran = !lost && self.prepare(list, true);
        if ran {
            #[cfg(feature = "diagnostics")]
            list.note_op(|| self.op_text(format!("indexed {indices}x{instances}"), false));
            // (From the port source: the HUD layout's viewport, `crate::hud_layout`.)
            let hud = self.hud_viewport();
            if let Some(viewport) = hud {
                self.set_hud_scissors(list, viewport);
                viewports(list, &[viewport]);
            }
            crate::barstat::work(&list.list, crate::barstat::Work::Other);
            if !crate::gpuskip::skip_pipeline(self.pipeline as This, false) {
                // SAFETY: an open list with everything set.
                unsafe {
                    list.list
                        .DrawIndexedInstanced(indices, instances, first, base, first_instance)
                };
            }
            if hud.is_some() {
                self.sync_scissors(list, true);
                viewports(list, &self.viewports);
            }
            self.drew(crate::pipeline::host_pipeline(self.pipeline as This));
            self.finish_depth_writes(list);
            crate::tally::add(&DRAWN, 1);
        }
        if !ran {
            list.taint_queries();
            not_run(self.pipeline as This);
            #[cfg(feature = "diagnostics")]
            dropped(self.pipeline);
        }
    }
}

impl State {
    fn finish_depth_writes(&mut self, list: &HostList) {
        if list.twins_written() {
            self.replay(list);
        }
    }

    /// Shaders that can write buffers were recorded: arguments may be others
    /// from here on.
    fn buffers_written(&mut self) {
        self.quiet = false;
        match &mut self.batch {
            Some(batch) if batches() >= 2 => batch.wrote = true,
            batch => *batch = None,
        }
    }

    /// `DARNER_BARRIER_STATS`: what a dispatch of `p` touches, from its bindings (`None`: not known).
    fn barstat_access(&self, p: &HostPipeline, compute: bool) -> Option<crate::barstat::Access> {
        use crate::barstat::{Access, Key};
        let mut a = Access::default();
        let roots = self.roots_ref(compute);
        // A view as the shader reads or writes it; false if it is not understood.
        let view = |a: &mut Access, v: &View| -> bool {
            let (resource, counter, write) = match v {
                View::Constant(address, size) => {
                    a.range(*address, u64::from(*size), false);
                    return true;
                }
                View::Sampler(_) | View::ConsoleSampler(_) => return true,
                View::Placed(..) => return false,
                View::Shader(r, _) => (*r, 0, false),
                View::Unordered(r, c, _) => (*r, *c, true),
            };
            let one = |a: &mut Access, r: usize, range: Option<(u64, u64)>| -> bool {
                if let Some((at, len)) = range {
                    a.range(at, len, write);
                } else if let Some((data, size)) = crate::resource::buffer_bytes(r as This) {
                    a.range(data as u64, size, write);
                } else if crate::resource::alias_of(r as This).is_some() {
                    return false;
                } else {
                    let twin = crate::resource::twin_resource(r as This).map(|t| t.as_raw() as usize);
                    let host = crate::resource::host_resource(r as This).map(|t| t.as_raw() as usize);
                    if twin.is_none() && host.is_none() {
                        return false;
                    }
                    for t in twin.into_iter().chain(host) {
                        a.0.push((Key::Texture(t), write));
                    }
                }
                true
            };
            if !one(a, resource, crate::descriptor::host::buffer_range(v).filter(|r| r.1 > 0)) {
                return false;
            }
            counter == 0 || one(a, counter, None)
        };
        for stage in &p.stages {
            let t = stage.translated();
            if stage.root_srvs.iter().any(|b| b.slot == darner_shader::emit::SLOT_MEMORY || b.slot == darner_shader::emit::SLOT_STRIDES) {
                return None;
            }
            for group in &t.tables.groups {
                if !group.indexed.is_empty() {
                    return None;
                }
                let Some(&Root::Table(table)) = roots.get(usize::from(group.slot)) else {
                    return None;
                };
                for u in &group.entries {
                    let v = crate::descriptor::view(table + u64::from(u.table_offset_dwords) * 4)?;
                    if !view(&mut a, &v) {
                        return None;
                    }
                }
            }
            for (views, write) in [(&stage.root_cbvs, false), (&stage.root_srvs, false), (&stage.root_uavs, true)] {
                for &RootViewBinding { slot, .. } in views {
                    if slot == darner_shader::emit::SLOT_FAULTS || slot == darner_shader::emit::SLOT_TABLE_STRIDES {
                        continue;
                    }
                    // (A table's constant buffer, `DARNER_TABLE_CBV_ROOT`: its view's bytes.)
                    if !write && crate::pipeline::host::table_cbv_register(slot) {
                        if let Some(c) = t.host.table_cbvs.iter().find(|c| c.register == slot)
                            && let Some(&Root::Table(table)) = roots.get(usize::from(c.slot))
                            && let Some(v) = crate::descriptor::view(table + u64::from(c.dword) * 4)
                            && !view(&mut a, &v)
                        {
                            return None;
                        }
                        continue;
                    }
                    let Some(&Root::View(address)) = roots.get(usize::from(slot)) else {
                        return None;
                    };
                    let (start, len) = crate::shadow::extent(address)?;
                    a.range(address, start + len - address.min(start + len), write);
                }
            }
        }
        Some(a)
    }

    /// A draw with the pipeline `p` was recorded (as [`State::buffers_written`]
    /// if its shaders can store to buffers).
    fn drew(&mut self, p: Option<&HostPipeline>) {
        if crate::barstat::on() {
            self.bar.other_work();
        }
        if p.is_none_or(|p| p.stages.iter().any(|stage| stage.translated().stores)) {
            self.batch = None;
        }
        if p.is_none_or(|p| p.stages.iter().any(|stage| stage.translated().writes)) {
            self.quiet = false;
        }
    }

    /// A copy, clear or resolve was recorded ([`quiet_waits`]).
    pub(crate) fn wrote(&mut self) {
        self.quiet = false;
    }

    /// Whether a full wait recorded now in `list` has anything to wait for,
    /// or is kept anyway ([`quiet_waits`]).
    pub(crate) fn wait_needed(&mut self, list: &HostList) -> bool {
        if list.first_use(Self::QUIET_USE) {
            self.quiet = false;
        }
        let needed = !self.quiet;
        self.quiet = true;
        #[cfg(feature = "diagnostics")]
        if !needed {
            crate::copystat::add(crate::copystat::C::WaitsQuiet, 1);
        }
        needed || !quiet_waits()
    }

    const QUIET_USE: usize = usize::MAX - 0x79;

    /// Whether anything that writes was recorded in `list` since our last
    /// full wait, without counting one (`list::uav_fold`).
    pub(crate) fn wrote_since_wait(&mut self, list: &HostList) -> bool {
        if list.first_use(Self::QUIET_USE) {
            self.quiet = false;
        }
        !self.quiet
    }

    /// A full wait of the title's was kept (`list::uav_fold`).
    pub(crate) fn waited(&mut self) {
        self.quiet = true;
    }

    /// A buffer was copied to: what was clamped of it ahead is clamped anew.
    pub(crate) fn copied(&mut self) {
        self.quiet = false;
        if crate::barstat::on() {
            self.bar.other_work();
        }
        self.window = None;
        self.batch = None;
    }

    /// The title waits for earlier work (a barrier or a pipeline sync).
    pub(crate) fn synced(&mut self) {
        self.recorded.targets_set();
        self.targets_synced = false;
        self.last_depth_state = 0;
        if self.batch.as_ref().is_some_and(|b| b.wrote && (batches() != 3 || b.anywhere)) {
            self.batch = None;
        }
    }

    /// Where the clamped record of `kind` at `arguments` (`len` bytes) of the copy `args`
    /// is, from the open batch or a new one ([`batches`]): the scratch
    /// buffer, the offset, the step between records there (a slot), and
    /// whether the pass of a new batch was recorded for it. `None` if it
    /// cannot be clamped in one.
    fn batched(
        &mut self,
        list: &HostList,
        args: &std::sync::Arc<crate::shadow::Shadow>,
        (arguments, len): (u64, u64),
        kind: u32,
    ) -> Option<(ID3D12Resource, u64, u32, bool)> {
        const SLOT: u32 = crate::indirect::batch::SLOT;
        const BATCH_USE: usize = usize::MAX - 0x78;
        const DISPATCH: u32 = 2;
        // Another host list, or this one after its reset ([`windows`]).
        if list.first_use(BATCH_USE) {
            self.batch = None;
        }
        // A draw after dispatches waits for them.
        if kind != DISPATCH {
            self.synced();
        }
        // (Also with 2: a record a shader since the pass is declared to write is clamped after
        // that shader. The title's meshlet culling runs three indirect dispatches with no wait
        // between them, the last reading arguments the first two write; clamped in their batch,
        // it read stale ones, and an Arc A770 lost its device there, about 110 s in, in both
        // fast runs, but not with each dispatch clamped on its own (an earlier note on the Arc A770).)
        if batches() >= 2 && self.batch.is_some() && list.batch_written(arguments, len) {
            self.batch = None;
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::BatchArgsWritten, 1);
        }
        let (id, offset) = (args.id(), args.offset(arguments));
        if let Some(b) = &mut self.batch
            && let Some(at) = b.table.place(id, offset, kind)
        {
            return Some((b.scratch.clone(), at, SLOT, false));
        }
        self.batch = None;
        // What is held back runs before the new batch's pass.
        unsettle_indirect(list);
        let wait = self.wait_needed(list);
        let (mut table, scratch) = crate::indirect::open_batch(list, (id, &args.buffer), &argument_copies(args), wait)?;
        self.host_pipeline = 0;
        self.host_roots[1] = 0;
        let at = table.place(id, offset, kind)?;
        self.batch = Some(Batch { table, scratch: scratch.clone(), wrote: false, anywhere: false });
        if batches() >= 2 {
            list.batch_opened();
        }
        Some((scratch, at, SLOT, true))
    }

    /// Indirect execution of a one-argument signature of `kind` (PC
    /// numbering: 0 draw, 1 indexed draw, 2 dispatch, 10 mesh dispatch) with
    /// records `stride` bytes apart at title address `arguments`, and the
    /// record count at `count` if the title gives one: the GPU reads them
    /// from the buffer's host copy, where earlier dispatches may have
    /// written them. False if it cannot run on the host.
    pub(crate) fn execute_indirect(
        &mut self,
        list: &HostList,
        signature: (u32, u32, u32),
        arguments: u64,
        count: Option<u64>,
    ) -> bool {
        // (`DARNER_ROOT_ARG_SKIP`, `_RANGE`: the passes of ours an indirect execution
        // records around it are not followed argument by argument, so what
        // the host list held before it and after it is not known.)
        self.root_args.clear();
        // Our barriers for it (its textures, the clamp's) wait for it (`DARNER_BARRIER_BATCH`).
        let _queue = crate::barstat::queue_here();
        if ref_stats() {
            note_ref(REF_INDIRECT, arguments, 16, false);
        }
        let ran = self.execute_indirect_inner(list, signature, arguments, count);
        self.root_args.clear();
        ran
    }

    fn execute_indirect_inner(
        &mut self,
        list: &HostList,
        (kind, stride, max): (u32, u32, u32),
        arguments: u64,
        count: Option<u64>,
    ) -> bool {
        #[cfg(feature = "diagnostics")]
        let mut mark = crate::copystat::stage_mark();
        // Skip before the argument clamp can mutate the indirect buffer.
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            crate::pipeline::note_drop(self.pipeline as This);
            return false;
        }
        if crate::pipeline::is_builder(self.pipeline as This) && !crate::pipeline::builder_runs() {
            return false;
        }
        const DRAW: u32 = 0;
        const INDEXED: u32 = 1;
        const DISPATCH: u32 = 2;
        const MESH: u32 = 10;
        #[cfg(feature = "diagnostics")]
        let why = |what: &str| crate::pipeline::note_why(format!("indirect kind {kind}: {what}"));
        #[cfg(not(feature = "diagnostics"))]
        let why = |_: &str| {};
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            #[cfg(feature = "diagnostics")]
            crate::pipeline::note_drop(self.pipeline as This);
            if kind == DISPATCH
                && let Some(shaders) = crate::pipeline::refused(self.pipeline as This)
            {
                crate::indirect::direct::guard(&shaders);
            }
            return false;
        };
        if kind == DISPATCH && self.sky_miss_left_out(p) {
            once!("reflections' miss program left out for opaque surfaces: ray tracing off or DARNER_RAYMISS_KEEP=0 (=1 runs it)");
            self.clear_miss_image(list, p);
            return false;
        }
        // Indirect rectangles (the title's tiled lighting, 256
        // indirect draws a frame, makes their corners from the vertex
        // number) are completed by the pipeline's geometry stage: the
        // arguments stay the title's, three vertices a rectangle. They
        // cannot be expanded on the CPU, which does not know their count.
        // shortcut: in a pipeline without that stage, a rectangle with no
        // per-vertex inputs is drawn as its first triangle (three vertices,
        // half of it), and one with vertex buffers is not drawn.
        let made_rects = !p.rects
            && kind == DRAW
            && self.topology == RECTANGLES
            && !p.inputs.iter().any(|e| !e.per_instance);
        if made_rects {
            once!("indirect rectangles without vertex inputs drawn as their first triangle");
        }
        let matches_kind = match kind {
            DRAW | INDEXED => {
                (self.topology != RECTANGLES || made_rects || p.rects) && !p.compute && !p.mesh
            }
            MESH => !p.compute && p.mesh,
            DISPATCH => p.compute,
            _ => false,
        };
        if !matches_kind {
            why(&format!(
                "pipeline mismatch (compute {}, mesh {}, topology {})",
                p.compute, p.mesh, self.topology
            ));
            return false;
        }
        // The copies and clamp passes below are recorded past no mesh
        // pipeline (`crate::mesh_rest`; an execution's own one is bound
        // again by its bind).
        list.leave_mesh();
        let len = u64::from(stride) * u64::from(max.max(1));
        let Some(args) = crate::shadow::find_any(arguments, len) else {
            why("arguments outside title buffers");
            return false;
        };
        let counter = match count {
            Some(at) => match crate::shadow::find_any(at, 4) {
                Some(s) => Some((s, at)),
                None => {
                    why("count outside title buffers");
                    return false;
                }
            },
            None => None,
        };
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("ei.lookup", &mut mark);
        let Some(signature) = matches!(kind, DRAW | INDEXED | DISPATCH | MESH)
            .then(|| host_signature(kind, stride))
            .flatten()
        else {
            why("no host signature");
            return false;
        };
        if kind == MESH && (mesh_test() == 1 || !mesh_kept(self.pipeline)) {
            why("mesh draws are switched off (DARNER_MESH_TEST=skip)");
            return false;
        }
        // `DARNER_INDIRECT_DIRECT` (`crate::indirect::direct`): the record
        // is executed where it is, in its host copy, with no clamp pass.
        // (`DARNER_PORTED_CORE_INDIRECT`: on with it too, but not in a frame
        // a pass was dropped in, `crate::indirect::ported_core`; never after a
        // refused program's dispatch was dropped: `crate::indirect::direct::guard`.)
        let direct_mode = if crate::indirect::direct::guarded() { 0 } else { crate::indirect::ported_core::mode() };
        let direct = crate::indirect::direct::runs_direct(
            direct_mode,
            kind,
            p.stages.first().map(|stage| stage.shader.hash.as_str()),
            args.offset(arguments),
            counter.as_ref().map(|(s, at)| s.offset(*at)),
        );
        // One record without a count: clamped in a batch (`batches`).
        let batch = if !direct && batches() > 0 && max == 1 && count.is_none() {
            let _naming = crate::winused::naming(crate::winused::Namer::Vertex);
            args.refresh(list, arguments, len);
            self.batched(list, &args, (arguments, len), kind)
        } else {
            None
        };
        if batch.is_some() {
            self.window = None;
        }
        // A window of records clamped in one pass (`windows`): for single
        // records without a count buffer, drawn by shaders that store to no
        // buffer. Anything else ends the window: it uses the scratch buffer
        // or may write the arguments.
        const WINDOW_USE: usize = usize::MAX - 0x77;
        let offset = args.offset(arguments);
        let windowed = windows()
            && !direct
            && kind != DISPATCH
            && max == 1
            && count.is_none()
            && !p.stages.iter().any(|stage| stage.translated().stores);
        // Another host list (a new one after a cut, or this one after its
        // reset) has another scratch buffer, or this one's with old bytes.
        if !windowed || list.first_use(WINDOW_USE) {
            self.window = None;
        }
        let same = |w: &Window| w.copy == args.id() && w.kind == kind && w.stride == stride;
        let hit = self
            .window
            .as_ref()
            .filter(|w| same(w) && offset >= w.base)
            .filter(|w| (offset - w.base) % u64::from(w.step) == 0 && (offset - w.base) / u64::from(w.step) < u64::from(w.records))
            .map(|w| (w.scratch.clone(), offset - w.base, w.step, false));
        // The scratch buffer, the record's offset there, the step to the
        // next record there, and whether a clamp pass was recorded for it.
        let direct_record = direct.then(|| {
            args.refresh(list, arguments, len);
            if let Some((s, at)) = &counter {
                s.refresh(list, *at, 4);
            }
            // Mode 2: the clamp's wait, without the clamp. What is held
            // back runs before it, and it ends the run.
            let waited = crate::indirect::direct::waits(direct_mode) && self.wait_needed(list);
            if waited {
                unsettle_indirect(list);
                crate::indirect::direct::wait(list, &args.buffer, counter.as_ref().map(|(s, _)| &s.buffer));
            }
            (args.buffer.clone(), offset, stride, waited)
        });
        let (bounded, at, step, clamped) = match direct_record.or(batch).or(hit) {
            Some(hit) => hit,
            None => {
                // A record a short step after the last window's last one
                // (the same step as that window's, if it had one): the
                // title walks the buffer, so the ones that step apart
                // after it are clamped with it.
                let (step, records) = match &self.window {
                    Some(w) if windowed && same(w) => {
                        let last = w.base + u64::from(w.records - 1) * u64::from(w.step);
                        let step = offset.saturating_sub(last);
                        let walks = step >= u64::from(stride)
                            && step <= 256
                            && step % 4 == 0
                            && (w.records == 1 || step == u64::from(w.step));
                        if walks {
                            let fit = (args.left(arguments) / step).min(WINDOW_MOST) as u32;
                            // No whole record left before the arguments end: a window of one
                            // would read past them (#190), so the plain stride is kept.
                            if fit > 0 {
                                (step as u32, (if w.records == 1 { 16 } else { w.records * 2 }).min(fit))
                            } else {
                                (stride, max)
                            }
                        } else {
                            (stride, max)
                        }
                    }
                    _ => (stride, max),
                };
                let naming = crate::winused::naming(crate::winused::Namer::Vertex);
                args.refresh(list, arguments, len.max(u64::from(step) * u64::from(records)));
                if let Some((s, at)) = &counter {
                    s.refresh(list, *at, 4);
                }
                drop(naming);
                // Bounded first: the clamp binds a compute pipeline of its
                // own and copies clamped active records into a scratch
                // buffer at offset 0. What is held back runs before it.
                unsettle_indirect(list);
                let count_arg = counter.as_ref().map(|(s, at)| (&s.buffer, s.offset(*at)));
                // More than the record asked for: a window clamped ahead,
                // whose unfilled slots must not spend the list's budget.
                let wait = self.wait_needed(list);
                let bounded = if windowed && records > 1 {
                    crate::indirect::bound_ahead(list, (&args.buffer, offset), (kind, step, records), wait)
                } else {
                    crate::indirect::bound(list, (&args.buffer, offset), count_arg, (kind, step, records), wait)
                };
                let Some(bounded) = bounded else {
                    self.window = None;
                    self.quiet = false;
                    why("not bounded (no clamp, or arguments not 4-byte aligned)");
                    return false;
                };
                self.host_pipeline = 0;
                self.host_roots[1] = 0;
                self.window = windowed.then(|| Window {
                    copy: args.id(),
                    kind,
                    stride,
                    step,
                    base: offset,
                    records,
                    scratch: bounded.clone(),
                });
                (bounded, 0, step, true)
            }
        };
        // `DARNER_GPU_SKIP`: left out with its render stage, or with the
        // clamp it reads from; nothing recorded or held back.
        if crate::gpuskip::skip_guarded(self.pipeline as This, kind == DISPATCH, !direct) {
            return true;
        }
        // Joined to the run before it, or weighed for the frame line
        // (`crate::indirect::merge`).
        use crate::indirect::merge;
        let call = merge::Call {
            calls: list.title_calls(),
            rebinds: self.rebinds(),
            kind,
            pipeline: p.pso.as_raw() as usize,
            single: max == 1 && count.is_none(),
            alone: crate::pipeline::is_builder(self.pipeline as This) || kind == MESH && mesh_test() == 2,
            clamped,
            epoch: list.epoch(),
            buffer: bounded.as_raw() as usize,
            at,
            step,
        };
        let joining = merge::on();
        let verdict;
        let joined = {
            let mut run = list.indirect_run();
            verdict = merge::verdict(run.as_ref().map(|(r, _)| r), &call);
            // One record more for the execution held back, recorded with a
            // signature of the run's step; this one's binding would be the
            // same as the run's.
            let joined = verdict == merge::Verdict::Joins
                && joining
                && match run.as_mut() {
                    Some((r, Some(held))) => match host_signature(kind, r.step) {
                        Some(signature) => {
                            if held.signature.as_raw() != signature.as_raw() {
                                held.signature = ID3D12CommandSignature::clone(signature);
                            }
                            r.join(&call, call.epoch);
                            true
                        }
                        None => false,
                    },
                    _ => false,
                };
            if !joined {
                // What is held back runs before this binding; a binding
                // that fails halfway leaves the list as no run's.
                list.record_held(&mut run);
                if let Some((r, _)) = run.as_mut() {
                    r.settled = false;
                }
            }
            joined
        };
        merge::count(verdict, joined);
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("ei.window_bound", &mut mark);
        if !joined {
            let ran = match kind {
                DRAW | INDEXED => self.prepare(list, kind == INDEXED),
                MESH => self.prepare_for(list, false, true),
                DISPATCH => {
                    let bound = self.bind(list, p, true);
                    if bound {
                        note_defrag(p, None);
                        crate::hwrt::census::used(p);
                    }
                    bound
                }
                _ => false,
            };
            if !ran {
                why("prepare failed");
                crate::indirect::ported_core::writer_dropped(|| format!("an indirect execution of {} that could not be bound", p.name));
                return false;
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("ei.prepare_bind", &mut mark);
            #[cfg(feature = "diagnostics")]
            list.note_op(|| {
                self.op_text(format!("indirect kind {kind} max {max} at {arguments:#x}"), kind == DISPATCH)
            });
            let epoch = list.epoch();
            if joining && call.single && !call.alone {
                // Held back for the next ones to join.
                *list.indirect_run() = Some((
                    merge::Run::of(&call, epoch),
                    Some(merge::Held {
                        signature: ID3D12CommandSignature::clone(signature),
                        buffer: bounded.clone(),
                    }),
                ));
                list.hold_indirect();
            } else {
                if kind == MESH {
                    self.mesh_scissor(list, true);
                }
                let work = if kind == DISPATCH { crate::barstat::Work::Dispatch } else { crate::barstat::Work::Other };
                crate::barstat::work(&list.list, work);
                // SAFETY: an open list with everything set; the scratch buffer and
                // host copies are kept alive by the list, and the signature is cached.
                unsafe {
                    list.list.ExecuteIndirect(
                        signature,
                        max,
                        &bounded,
                        at,
                        counter.as_ref().map(|(s, _)| &s.buffer),
                        counter.as_ref().map_or(0, |(s, at)| s.offset(*at)),
                    )
                };
                if kind == MESH {
                    self.mesh_scissor(list, false);
                }
                let mut run = list.indirect_run();
                match run.as_mut() {
                    Some((r, _)) if verdict == merge::Verdict::Joins => r.join(&call, epoch),
                    _ => *run = Some((merge::Run::of(&call, epoch), None)),
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        list.ran_indirect(p.pso.as_raw() as usize, &p.name, kind, max, &self.user);
        if kind == DISPATCH {
            if crate::barstat::on() {
                let access = self.barstat_access(p, true).map(|mut a| {
                    a.range(arguments, u64::from(stride) * u64::from(max.max(1)), false);
                    if let Some(c) = count {
                        a.range(c, 4, false);
                    }
                    a
                });
                self.bar.dispatch(access, true);
            }
            self.buffers_written();
        } else {
            self.drew(Some(p));
        }
        // The stand-in for reflections after the program that gives rays
        // that found nothing the sky (`crate::ambient`, `Role::Miss`): the
        // execution held back is recorded first. (Not after one joined to
        // the run before: the tables noted are another program's.)
        if kind == DISPATCH
            && !joined
            && let Some(role @ crate::ambient::Role::Miss) = p.stages.first().and_then(|s| s.shader.ambient)
            && crate::ambient::on(role)
        {
            unsettle_indirect(list);
            if self.ambient(list, p, role) {
                self.host_compute_lost();
            }
        }
        self.finish_depth_writes(list);
        // The scratch buffer stays readable as arguments: the next draw of
        // the window reads it with no barrier, and the next clamp moves it
        // back (`crate::indirect`).
        if kind == DISPATCH {
            crate::tally::add(&DISPATCHED, 1);
        } else {
            crate::tally::add(&DRAWN, 1);
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("ei.after", &mut mark);
        true
    }
}

/// Before something is recorded into `list` for an indirect execution (a
/// clamp pass, a binding): the execution held back is recorded first, and
/// the list's run is no longer one the next execution can join without
/// binding again ([`crate::indirect::merge`]).
fn unsettle_indirect(list: &HostList) {
    list.flush_indirect();
    if let Some((run, _)) = list.indirect_run().as_mut() {
        run.settled = false;
    }
}

/// `DispatchX`: the counts are threads (the console's dispatch initiator bit
/// "use thread dimensions"; a contributor's fork). Taken for groups, a
/// rehydration stage of the structure builder ran up to 64 times its threads
/// and stored over the structures after its own (runs light-1 to light-9).
const THREAD_DIMENSIONS: u32 = 0x20;

/// `DARNER_THREAD_DIMENSIONS=0`: such counts are taken for groups, as before.
fn thread_dimensions() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_THREAD_DIMENSIONS").is_none_or(|v| v != "0"))
}

/// The groups of `size` threads that hold `threads`.
fn dispatch_groups(threads: [u32; 3], size: [u32; 3]) -> [u32; 3] {
    std::array::from_fn(|i| threads[i].div_ceil(size[i]))
}

/// Where a compute pipeline's user data has a word the host computes: the
/// root parameter and the dword in it.
fn compute_word(p: &HostPipeline, kind: u32) -> Option<(u32, u32)> {
    let stage = p.stages.first().filter(|_| p.compute)?;
    let (param, _) = stage.user_data?;
    let word = stage.translated().host.user_data.iter().find(|u| u.root == RootType::Other(kind))?;
    Some((param, word.index))
}

#[cfg(test)]
mod thread_tests {
    use super::*;

    #[test]
    fn threads_are_counted_in_the_programs_groups() {
        assert_eq!(dispatch_groups([8847, 1, 1], [64, 1, 1]), [139, 1, 1]);
        assert_eq!(dispatch_groups([74, 1, 1], [64, 1, 1]), [2, 1, 1]);
        assert_eq!(dispatch_groups([32, 1, 1], [32, 1, 1]), [1, 1, 1]);
        assert_eq!(dispatch_groups([0, 12, 9], [64, 4, 4]), [0, 3, 3]);
    }
}

/// The host command signature for one argument of `kind` with records
/// `stride` bytes apart (no root arguments, so no root signature), made
/// once and cached per thread as a `'static` reference (zero COM refcount
/// traffic per indirect execution and zero COM calls during thread teardown).
fn host_signature(kind: u32, stride: u32) -> Option<&'static ID3D12CommandSignature> {
    type Entry = ((u32, u32), &'static ID3D12CommandSignature);
    static MADE: std::sync::Mutex<Vec<Entry>> = std::sync::Mutex::new(Vec::new());
    thread_local! {
        static CACHE: std::cell::RefCell<Vec<Entry>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let key = (kind, stride);
    if let Ok(Some(sig)) = CACHE.try_with(|cache| {
        cache
            .borrow()
            .iter()
            .find_map(|&(k, s)| (k == key).then_some(s))
    }) {
        return Some(sig);
    }
    let sig = {
        let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&(_, s)) = made.iter().find(|&&(k, _)| k == key) {
            s
        } else {
            let argument = D3D12_INDIRECT_ARGUMENT_DESC {
                Type: D3D12_INDIRECT_ARGUMENT_TYPE(kind as i32),
                ..Default::default()
            };
            let desc = D3D12_COMMAND_SIGNATURE_DESC {
                ByteStride: stride,
                NumArgumentDescs: 1,
                pArgumentDescs: &argument,
                NodeMask: 0,
            };
            let mut signature: Option<ID3D12CommandSignature> = None;
            // SAFETY: a description of one argument; no root arguments.
            let result = unsafe {
                crate::host::host()?.device.CreateCommandSignature(
                    &desc,
                    None::<&ID3D12RootSignature>,
                    &mut signature,
                )
            };
            if let Err(e) = result {
                once!(error = %e, kind, stride, "host command signature refused");
                return None;
            }
            let sig: &'static ID3D12CommandSignature = Box::leak(Box::new(signature?));
            made.push((key, sig));
            sig
        }
    };
    let _ = CACHE.try_with(|cache| {
        let mut cache = cache.borrow_mut();
        if !cache.iter().any(|&(k, _)| k == key) {
            cache.push((key, sig));
        }
    });
    Some(sig)
}

/// Gets what a shader reads or writes through a view ready: buffer data
/// copied, textures moved to the state they need.
pub(crate) fn view_kind(view: &View) -> Option<ResourceType> {
    match view {
        View::Shader(..) | View::Placed(false, ..) => Some(ResourceType::Srv),
        View::Unordered(..) | View::Placed(true, ..) => Some(ResourceType::Uav),
        _ => None,
    }
}

/// The host state a depth view needs of its texture: the read state if the
/// view writes no plane the format has (the title's read-only flags), else
/// the write state.
/// shortcut: whole textures have one state, so a view that writes one of
/// two planes counts as writing.
/// `DARNER_TWIN_TEST_ONLY=1`: a depth target bound only to test leaves its
/// colour twin as it is (the bind is a read of the depth side, not a write
/// the twin must be brought up to). Off by default.
pub(crate) fn twin_test_only() -> bool {
    crate::asked_for!("DARNER_TWIN_TEST_ONLY")
}

/// Whether a depth target bind may write depth or stencil: not with a view
/// read-only for both planes (`read_only`), nor with a pipeline whose state
/// writes neither (`pipeline`: `None` when not known, a write).
fn bind_writes_depth(read_only: bool, pipeline: Option<bool>) -> bool {
    !read_only && pipeline != Some(false)
}

/// `DARNER_TWIN_READ_UAV=1`: an unordered view of a twin named by a pipeline
/// none of whose programs store is a read of the twin, not a write the depth
/// texture must be brought up to ([`readable`]). Off by default.
pub(crate) fn twin_read_uav() -> bool {
    crate::asked_for!("DARNER_TWIN_READ_UAV")
}

/// Whether the unordered views of twins a pipeline names count as written:
/// always with `DARNER_TWIN_READ_UAV` off (`on`), else when any of its
/// stages may store (`Translated::writes`, true when not known) or no stage
/// is known.
fn twin_uav_writes(on: bool, stages: impl IntoIterator<Item = bool>) -> bool {
    if !on {
        return true;
    }
    let mut stages = stages.into_iter().peekable();
    stages.peek().is_none() || stages.any(|writes| writes)
}

/// Sets [`TWIN_UAV_WRITES`] for a bind; the value before it comes back
/// when dropped.
struct TwinUavWrites(bool);

impl TwinUavWrites {
    fn set(writes: bool) -> Self {
        TwinUavWrites(TWIN_UAV_WRITES.replace(writes))
    }
}

impl Drop for TwinUavWrites {
    fn drop(&mut self) {
        TWIN_UAV_WRITES.set(self.0);
    }
}

#[cfg(test)]
mod twin_tests {
    use super::{bind_writes_depth, twin_uav_writes};

    #[test]
    fn twin_a_bind_is_a_read_only_when_known_not_to_write() {
        assert!(bind_writes_depth(false, None));
        assert!(bind_writes_depth(false, Some(true)));
        assert!(!bind_writes_depth(false, Some(false)));
        assert!(!bind_writes_depth(true, None));
        assert!(!bind_writes_depth(true, Some(true)));
    }

    #[test]
    fn twin_a_view_is_a_read_only_when_no_stage_stores() {
        assert!(twin_uav_writes(false, [false, false]));
        assert!(twin_uav_writes(true, [false, true]));
        assert!(twin_uav_writes(true, []));
        assert!(!twin_uav_writes(true, [false, false]));
    }
}

fn depth_state(texture: &ID3D12Resource, desc: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>) -> u32 {
    // D16_UNORM and D32_FLOAT: depth formats without a stencil plane.
    const ONE_PLANE: [i32; 2] = [55, 40];
    let Some(desc) = desc else {
        return DEPTH_WRITE;
    };
    let format = if desc.Format.0 == 0 {
        // SAFETY: a live texture; a view without a format has its own.
        unsafe { texture.GetDesc() }.Format.0
    } else {
        desc.Format.0
    };
    let mut needed = D3D12_DSV_FLAG_READ_ONLY_DEPTH.0;
    if !ONE_PLANE.contains(&format) {
        needed |= D3D12_DSV_FLAG_READ_ONLY_STENCIL.0;
    }
    if desc.Flags.0 & needed == needed {
        DEPTH_READ
    } else {
        DEPTH_WRITE
    }
}

/// A few things, up to `N` of them without memory of the heap: what a draw's
/// tables are gone through with, some six lists a stage.
pub(crate) struct Few<T, const N: usize> {
    few: [T; N],
    len: usize,
    /// All of them, if they are more.
    many: Vec<T>,
}

impl<T: Copy + Default, const N: usize> Default for Few<T, N> {
    fn default() -> Self {
        Few { few: [T::default(); N], len: 0, many: Vec::new() }
    }
}

impl<T: Copy, const N: usize> Few<T, N> {
    fn push(&mut self, what: T) {
        if self.many.is_empty() && self.len < N {
            self.few[self.len] = what;
            self.len += 1;
        } else {
            if self.many.is_empty() {
                self.many.extend_from_slice(&self.few);
            }
            self.many.push(what);
        }
    }

    fn dedup(&mut self)
    where
        T: PartialEq,
    {
        if self.many.is_empty() {
            if self.len <= 1 {
                return;
            }
            let mut write = 1;
            for read in 1..self.len {
                if self.few[read] != self.few[write - 1] {
                    self.few[write] = self.few[read];
                    write += 1;
                }
            }
            self.len = write;
        } else {
            self.many.dedup();
            if self.many.len() <= N {
                let n = self.many.len();
                self.few[..n].copy_from_slice(&self.many);
                self.len = n;
                self.many.clear();
            }
        }
    }
}

impl<T: PartialEq, const N: usize> PartialEq for Few<T, N> {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl<T: Eq, const N: usize> Eq for Few<T, N> {}

impl<T: std::fmt::Debug, const N: usize> std::fmt::Debug for Few<T, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<T, const N: usize> std::ops::Deref for Few<T, N> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        if self.many.is_empty() { &self.few[..self.len] } else { &self.many }
    }
}

impl<T, const N: usize> std::ops::DerefMut for Few<T, N> {
    fn deref_mut(&mut self) -> &mut [T] {
        if self.many.is_empty() { &mut self.few[..self.len] } else { &mut self.many }
    }
}

/// A reader whose entries of a [`FreshTable`] were brought up to date at the
/// table's epoch, plus whether those entries read the tested depth target.
#[derive(Clone, Copy, Default)]
struct ReadyReader {
    plan: usize,
    tested_depth: usize,
    direct_len: u32,
    stores: bool,
    depth: bool,
}

impl ReadyReader {
    #[inline]
    fn same_reader(&self, other: &Self) -> bool {
        self.plan == other.plan
            && self.direct_len == other.direct_len
            && self.stores == other.stores
            && self.tested_depth == other.tested_depth
    }
}

/// A table made afresh in dynamic slots, in a list ([`State::tables`]).
struct FreshTable {
    first: u32,
    /// The list's epoch ([`HostList::epoch`]) at which all its entries that
    /// these readers (a stage's list of what it reads, whether it stores, the
    /// tested depth target) read were brought up to date, and whether that read the
    /// tested depth target.
    epoch: u64,
    ready: Vec<ReadyReader>,
}

impl FreshTable {
    fn find_ready(&self, epoch: u64, reader: &ReadyReader) -> Option<bool> {
        (self.epoch == epoch)
            .then(|| self.ready.iter().find(|r| r.same_reader(reader)).map(|r| r.depth))
            .flatten()
    }

    fn note_ready(&mut self, epoch: u64, mut reader: ReadyReader, depth: bool) {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.ready.clear();
        }
        if self.ready.len() < 16 {
            reader.depth = depth;
            self.ready.push(reader);
        }
    }
}

/// Whether a table a list reads again, with nothing changed in the list
/// since, is left as it is (`DARNER_READY_ONCE=0`: every entry is gone
/// through again at every draw).
fn ready_once() -> bool {
    crate::toggled!("DARNER_READY_ONCE")
}

/// Whether a table made afresh with no constant views in it is used as it
/// is by the frame's other lists that ask for the same one
/// (`DARNER_SHARED_TABLES=1`; off, each list makes its own, as before).
///
/// With `DARNER_AB` naming it: read once per [`State::tables`] call, so a
/// table cut from a list's slab (only when off) is never handed to others.
/// A shared run is held by the lists that use it and goes back as before
/// whatever the switch is then; while it is off nothing is looked up.
fn shared_tables() -> bool {
    crate::on_if_set!("DARNER_SHARED_TABLES")
}

/// Whether a shared table whose last list has run is kept for the frame's
/// later lists (parked) instead of going back at once
/// (`DARNER_PARK_TABLES=1`, with [`shared_tables`]). In one run lists asked
/// again for 516 million slots' worth of tables another list had made that
/// frame with no constant views, of 656 million made, and found none of
/// them shared: the first list had run and given them back before the next
/// one asked.
///
/// With `DARNER_AB` naming it: each run's last release decides; runs parked
/// go back at the next frame (or when room is short) either way.
fn park_tables() -> bool {
    crate::on_if_set!("DARNER_PARK_TABLES")
}

/// Whether a table that finds no dynamic slots reads a run another list
/// made this frame from the same records at another table, rather than
/// its draw being dropped (`DARNER_SAME_TABLES=1`, with [`shared_tables`];
/// off, dropped as before). In one frame of a flash of light the title asked
/// for 451,641 slots against a ring of 606,784, 340,417 of them for tables
/// remade, and 4,531 tables were refused.
fn same_tables() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("DARNER_SAME_TABLES"))
}

/// `n` dynamic slots of `host` once the tables parked in the title heap at
/// `heap` went back, if any were.
/// Makes the title's constant view of `size` bytes at `address` in host slot `index` of `host`
/// (of the title's heap `heap`), for `list`: in title memory in place when renderer port 5 has
/// it there, else in the list's upload memory, copied when it is submitted.
fn constant_at(list: &HostList, heap: usize, host: &crate::descriptor::host::HostHeap, index: u32, address: u64, size: u32) {
    // `DARNER_PORTED_CORE_CONST`: in the fed graphics heap it is bound where it lies; nothing
    // is copied.
    if let Some((buffer, gpu, how)) = crate::ported_core_const::table_constant(address, size) {
        let raw = how == crate::ported_core_const::Bind::Raw;
        if !raw || host.constant_raw_at(index, buffer, gpu, size) {
            if !raw {
                host.constant_at(index, buffer, gpu, size);
            }
            crate::ported_core_const::bound(how);
            return;
        }
    }
    // `DARNER_PORTED_CORE_OWNED_READS`: memory the GPU owns, from its host copy.
    if let Some((buffer, gpu)) = crate::ported_core_owned_reads::table_constant(list, address, size) {
        host.constant_at(index, &buffer, gpu, size);
        return;
    }
    // Renderer port 5: title memory in place is the card's to read where it is; nothing is
    // copied.
    if crate::port_cbv::in_place_on() {
        match crate::shadow::find(address, u64::from(size)).filter(|s| s.in_place()) {
            Some(shadow) => {
                if host.constant_raw_at(index, &shadow.buffer, shadow.gpu(address), size) {
                    crate::port_cbv::in_place(size);
                    return;
                }
                crate::port_cbv::copied(false);
            }
            None => crate::port_cbv::copied(true),
        }
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::CreateViews, 1);
    if let Some((buffer, gpu)) = list.place_constant(address as usize, size as usize) {
        host.constant_at(index, &buffer, gpu, size);
        return;
    }
    match list.constants_held(address as *const u8, u64::from(size), (heap, index)) {
        Some((buffer, gpu)) => host.constant_at(index, &buffer, gpu, size),
        None => host.make_null(index),
    }
}

/// `DARNER_TABLE_CBV_ROOT`, since the last [`table_line`]: tables' constant
/// buffers bound as root views in the graphics heap's twin, in title memory in
/// place, copied; zeros bound (no constant view in the table there).
static TABLE_CBV_ROOTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
const TABLE_CBV_TWIN: usize = 0;
const TABLE_CBV_IN_PLACE: usize = 1;
const TABLE_CBV_COPIED: usize = 2;
const TABLE_CBV_ZEROS: usize = 3;
/// Bytes of [`table_cbv_zeros`]: a constant buffer's most.
const TABLE_CBV_ZEROS_LEN: u64 = 1 << 16;

/// `DARNER_TABLE_CBV_ROOT`: where the card reads `size` bytes of constants at title `address`
/// for a shader whose loads reach `reach` bytes from it (all of which lie in what is given):
/// the buffer (`None` only from a shared fill or the twin without `need_buffer`, never with
/// `need_buffer`), the host address, the bytes there, and how ([`TABLE_CBV_ROOTS`]). In
/// order: in the graphics heap's twin (which lives as long as the process: nothing kept);
/// in title memory in place where a table's would be (`crate::port_cbv::in_place_on`, as
/// [`constant_at`]); else a copy at the list's submission, as a table's (zeros past `size`).
fn constants_for_root(
    list: &HostList,
    address: u64,
    size: u32,
    reach: u32,
    need_buffer: bool,
) -> Option<(Option<ID3D12Resource>, u64, u64, usize)> {
    if size == 0 {
        return None;
    }
    let need = u64::from(size.max(reach));
    if need_buffer || !crate::heap_twin::no_clone() {
        if let Some((buffer, gpu)) = crate::heap_twin::constants_at(address, need) {
            return Some((Some(buffer), gpu, need, TABLE_CBV_TWIN));
        }
    } else if let Some(gpu) = crate::heap_twin::constants_gpu(address, need) {
        return Some((None, gpu, need, TABLE_CBV_TWIN));
    }
    if crate::port_cbv::in_place_on()
        && let Some(shadow) = crate::shadow::find(address, need).filter(|s| s.in_place())
    {
        list.keep(&shadow.buffer);
        return Some((Some(shadow.buffer.clone()), shadow.gpu(address), need, TABLE_CBV_IN_PLACE));
    }
    // (Copies take 256-byte pieces: reads to the piece's end stay in it.)
    if need <= u64::from(size).next_multiple_of(256) {
        if let Some((buffer, gpu)) = list.place_constant(address as usize, size as usize) {
            list.keep(&buffer);
            return Some((Some(buffer), gpu, need, TABLE_CBV_COPIED));
        }
        if !need_buffer {
            return list
                .fill_scratch(address as *const u8, u64::from(size))
                .map(|gpu| (None, gpu, need, TABLE_CBV_COPIED));
        }
    }
    let (buffer, gpu, data) = list.scratch_held(need)?;
    // SAFETY: `need` bytes of the list's scratch, ours until it is reset; the
    // title's `size` bytes are copied into the first of them at its submission.
    unsafe { std::ptr::write_bytes(data.add(size as usize), 0, (need - u64::from(size)) as usize) };
    list.defer_fill(data, address as *const u8, size as usize);
    Some((Some(buffer), gpu, need, TABLE_CBV_COPIED))
}

/// `DARNER_TABLE_CBV_ROOT`: 64 KiB of zeros (made once, kept), bound where a
/// shader's table holds no constant view.
fn table_cbv_zeros() -> Option<(ID3D12Resource, u64)> {
    static ZEROS: std::sync::OnceLock<Option<(ID3D12Resource, u64)>> = std::sync::OnceLock::new();
    ZEROS
        .get_or_init(|| {
            let (buffer, data) = crate::host::host()?.upload_buffer(TABLE_CBV_ZEROS_LEN)?;
            // SAFETY: the buffer's mapped bytes; its GPU address while it lives (always).
            unsafe {
                std::ptr::write_bytes(data, 0, TABLE_CBV_ZEROS_LEN as usize);
                Some((buffer.clone(), buffer.GetGPUVirtualAddress()))
            }
        })
        .clone()
}

fn unparked_room(heap: usize, host: &crate::descriptor::host::HostHeap, n: u32) -> Option<u32> {
    SharedTables::unpark(heap, host).then(|| host.dynamic(n)).flatten()
}

/// Title heap, then the table, its slot count and a hash of its records.
type FreshKey = (usize, (u64, u32, u64));

/// Tables made afresh this frame that other lists use as they are
/// ([`shared_tables`]). A run of dynamic slots is given back once the last
/// list using it has run, or with [`park_tables`] kept until the next frame
/// or until a table finds no room.
#[derive(Default)]
struct SharedTables {
    frame: u64,
    /// Key and host heap id: first dynamic slot, made this frame.
    made: darner_core::FastHashMap<(FreshKey, u64), u32>,
    /// (title heap, host heap id, first dynamic slot): slot count, lists
    /// using it (0: parked), key.
    held: darner_core::FastHashMap<(usize, u64, u32), (u32, u32, (u64, u32, u64))>,
    /// (title heap, host heap id, slot count, contents): the run of `made`
    /// last made from them, at whichever table ([`same_tables`]).
    same: darner_core::FastHashMap<(usize, u64, u32, u64), u32>,
    /// Runs parked.
    parked: u32,
    /// Parked runs of past frames, to go back once the lock is let go:
    /// (title heap, host heap id, first dynamic slot, slot count).
    gone: Vec<(usize, u64, u32, u32)>,
    /// With [`keep_tables`]: the [`table_epoch`] each run was made at, and the
    /// epoch the runs were last checked against.
    born: std::collections::HashMap<(usize, u64, u32), u64>,
    checked: u64,
}

static SHARED_TABLES: std::sync::Mutex<Option<SharedTables>> = std::sync::Mutex::new(None);

/// `DARNER_KEEP_TABLES=1` (with [`shared_tables`]; off by default): tables made
/// afresh with no constant views are kept across frames (parked while no list
/// uses them) and used again while nothing their host descriptors depend on
/// changed ([`table_epoch`]). Most of them are tables past the host heap's
/// title slots, whose records the title wrote once and binds every frame
/// (runs `rs-chunks-1`, `rs-sync-1`). A run goes back once no list uses it, as
/// with [`park_tables`], so a slot is never written while a list reads it.
///
/// Read once, also where `DARNER_AB` turns [`shared_tables`] on and off: then
/// it goes by the variable alone (a run made while it was off would have no
/// epoch to go stale by).
fn keep_tables() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| (shared_tables() || shared_tables_flip()) && crate::switch::on("DARNER_KEEP_TABLES"))
}

/// Whether `DARNER_AB` turns [`shared_tables`] on and off.
fn shared_tables_flip() -> bool {
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    {
        crate::ab::bit("DARNER_SHARED_TABLES").is_some()
    }
    #[cfg(not(any(feature = "diagnostics", feature = "ab")))]
    {
        false
    }
}

/// What a kept table's host descriptors depend on: buffer copies
/// (`crate::shadow::changes`) and views remade or released
/// (`crate::descriptor::VIEW_EPOCH`). Both only grow.
fn table_epoch() -> u64 {
    crate::shadow::changes().wrapping_add(crate::descriptor::VIEW_EPOCH.load(Ordering::SeqCst) << 32)
}

/// Counts for the frame-rate line: kept tables used again, dropped as stale.
static KEPT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

impl SharedTables {
    /// With [`keep_tables`]: runs made at another [`table_epoch`] are no longer
    /// found; those no list uses go back.
    fn drop_stale(&mut self) {
        let now = table_epoch();
        if self.checked == now {
            return;
        }
        self.checked = now;
        let stale: Vec<(usize, u64, u32)> = self.born.iter().filter(|&(_, &e)| e != now).map(|(&k, _)| k).collect();
        for (at, id, first) in stale {
            self.born.remove(&(at, id, first));
            let Some(&(n, users, key)) = self.held.get(&(at, id, first)) else {
                continue;
            };
            crate::tally::add(&KEPT[1], 1);
            if self.made.get(&((at, key), id)) == Some(&first) {
                self.made.remove(&((at, key), id));
            }
            if self.same.get(&(at, id, key.1, key.2)) == Some(&first) {
                self.same.remove(&(at, id, key.1, key.2));
            }
            if users == 0 {
                self.held.remove(&(at, id, first));
                self.parked -= 1;
                self.gone.push((at, id, first, n));
            }
        }
    }

    fn this_frame(&mut self, frame: u64) {
        if keep_tables() {
            self.frame = frame;
            self.drop_stale();
            return;
        }
        if self.frame != frame {
            self.frame = frame;
            self.made.trim();
            self.same.trim();
            self.unparked(None);
        }
    }

    /// Moves the parked runs of one title heap and host heap (of all for
    /// `None`) to `gone`; whether there were any.
    fn unparked(&mut self, heap: Option<(usize, u64)>) -> bool {
        if self.parked == 0 {
            return false;
        }
        let before = self.gone.len();
        let (made, same, gone, born) = (&mut self.made, &mut self.same, &mut self.gone, &mut self.born);
        self.held.retain(|&(at, id, first), &mut (n, users, key)| {
            if users > 0 || heap.is_some_and(|h| h != (at, id)) {
                return true;
            }
            born.remove(&(at, id, first));
            if made.get(&((at, key), id)) == Some(&first) {
                made.remove(&((at, key), id));
            }
            if same.get(&(at, id, key.1, key.2)) == Some(&first) {
                same.remove(&(at, id, key.1, key.2));
            }
            gone.push((at, id, first, n));
            false
        });
        let taken = self.gone.len() - before;
        self.parked -= taken as u32;
        taken > 0
    }

    /// The first slot of the table made this frame for `key`, now used by
    /// one list more.
    fn found(&mut self, frame: u64, key: FreshKey, id: u64) -> Option<u32> {
        self.this_frame(frame);
        let first = *self.made.get(&(key, id))?;
        if keep_tables() {
            crate::tally::add(&KEPT[0], 1);
        }
        self.used(key.0, id, first)
    }

    /// The first slot of a run made this frame from the records `contents`
    /// of `n` slots in title heap `heap` and host heap `id`, at any table,
    /// now used by one list more.
    fn found_same(&mut self, frame: u64, heap: usize, id: u64, n: u32, contents: u64) -> Option<u32> {
        self.this_frame(frame);
        let first = *self.same.get(&(heap, id, n, contents))?;
        self.used(heap, id, first)
    }

    fn used(&mut self, heap: usize, id: u64, first: u32) -> Option<u32> {
        let users = &mut self.held.get_mut(&(heap, id, first))?.1;
        if *users == 0 {
            self.parked -= 1;
        }
        *users += 1;
        Some(first)
    }

    fn added(&mut self, frame: u64, key: FreshKey, id: u64, first: u32, n: u32) {
        self.this_frame(frame);
        self.made.insert((key, id), first);
        self.same.insert((key.0, id, key.1.1, key.1.2), first);
        self.held.insert((key.0, id, first), (n, 1, key.1));
        if keep_tables() {
            self.born.insert((key.0, id, first), table_epoch());
        }
    }

    /// One list less uses the run at `first`: its slot count once none does
    /// and it is not parked.
    fn dropped(&mut self, heap: usize, id: u64, first: u32, park: bool) -> Option<u32> {
        let held = self.held.get_mut(&(heap, id, first))?;
        held.1 -= 1;
        if held.1 > 0 {
            return None;
        }
        // Still the run a list asking for this table would find.
        if park && self.made.get(&((heap, held.2), id)) == Some(&first) {
            self.parked += 1;
            return None;
        }
        let (n, _, key) = self.held.remove(&(heap, id, first))?;
        self.born.remove(&(heap, id, first));
        if self.made.get(&((heap, key), id)) == Some(&first) {
            self.made.remove(&((heap, key), id));
        }
        if self.same.get(&(heap, id, key.1, key.2)) == Some(&first) {
            self.same.remove(&(heap, id, key.1, key.2));
        }
        Some(n)
    }

    fn find(key: FreshKey, id: u64) -> Option<u32> {
        let mut guard = SHARED_TABLES.lock().unwrap_or_else(|e| e.into_inner());
        let shared = guard.get_or_insert_with(Default::default);
        let found = shared.found(crate::frame::current(), key, id);
        let gone = std::mem::take(&mut shared.gone);
        drop(guard);
        Self::give_back(gone);
        found
    }

    fn find_same(heap: usize, id: u64, n: u32, contents: u64) -> Option<u32> {
        let mut guard = SHARED_TABLES.lock().unwrap_or_else(|e| e.into_inner());
        let shared = guard.get_or_insert_with(Default::default);
        let found = shared.found_same(crate::frame::current(), heap, id, n, contents);
        let gone = std::mem::take(&mut shared.gone);
        drop(guard);
        Self::give_back(gone);
        found
    }

    fn add(key: FreshKey, id: u64, first: u32, n: u32) {
        let mut guard = SHARED_TABLES.lock().unwrap_or_else(|e| e.into_inner());
        let shared = guard.get_or_insert_with(Default::default);
        shared.added(crate::frame::current(), key, id, first, n);
        let gone = std::mem::take(&mut shared.gone);
        drop(guard);
        Self::give_back(gone);
    }

    /// Runs parked in past frames go back.
    fn give_back(gone: Vec<(usize, u64, u32, u32)>) {
        for (heap, id, first, n) in gone {
            crate::descriptor::release_dynamic(heap, id, first, n, true);
        }
    }

    /// The runs parked in the title heap at `heap` go back to `host`, its
    /// host heap; whether there were any.
    fn unpark(heap: usize, host: &crate::descriptor::host::HostHeap) -> bool {
        let mut guard = SHARED_TABLES.lock().unwrap_or_else(|e| e.into_inner());
        let Some(shared) = guard.as_mut() else {
            return false;
        };
        let before = shared.gone.len();
        if !shared.unparked(Some((heap, host.id()))) {
            return false;
        }
        let ours = shared.gone.split_off(before);
        drop(guard);
        for (_, id, first, n) in ours {
            host.release(id, first, n, true);
        }
        true
    }

    fn let_go(heap: usize, id: u64, first: u32, retire_resources: bool) {
        let n = SHARED_TABLES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .and_then(|shared| shared.dropped(heap, id, first, park_tables() || keep_tables()));
        if let Some(n) = n {
            crate::descriptor::release_dynamic(heap, id, first, n, retire_resources);
        }
    }
}

/// Whether an entry of a table not made afresh, read again in a list for the
/// same reader with nothing changed in the list since, is left as it is
/// (`DARNER_TABLE_SAME=1`; off by default: every entry is gone through again
/// at every draw). Not entries read as unordered access.
fn table_same() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("DARNER_TABLE_SAME") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("DARNER_TABLE_SAME"))
}

/// A hash of records' words: 64 bits, two multiplications a record. (The
/// standard library's took 3 % of the recording threads' time.)
#[derive(Default)]
struct RecordHash(u64);

impl RecordHash {
    fn add(&mut self, [a, b, c]: [u32; 3]) {
        let fold = |x: u64, y: u64| {
            let p = u128::from(x) * u128::from(y);
            p as u64 ^ (p >> 64) as u64
        };
        let words = u64::from(a) << 32 | u64::from(b);
        let first = fold(self.0 ^ words ^ 0x2d35_8dcc_aa6c_78a5, 0x8bb8_4b93_962e_acc9 ^ u64::from(c));
        self.0 = fold(first ^ 0x4b33_a62e_d433_d4a3, 0x4d5a_2da5_1de1_aa47 ^ self.0.rotate_left(23)) ^ first;
    }
}

/// A constant buffer view read where the title wrote it, in the graphics
/// heap's twin (`crate::heap_twin`, `DARNER_CBV_ALIGN`): nothing to bring up
/// to date, and no copy at 256 bytes to make.
fn constant_direct(view: &View) -> bool {
    let &View::Constant(address, size) = view else {
        return false;
    };
    let bytes = u64::from(size).next_multiple_of(256).max(256);
    address.is_multiple_of(256) && crate::heap_twin::constants_gpu(address, bytes).is_some_and(|gpu| gpu.is_multiple_of(256))
}

/// HARMFUL, do not turn on (run rc-raw, 2026-12-04: materials read the wrong constants;
/// the title rewrites a table's slots between draws of one list, so a table mirrored at
/// its place shows the last write to every draw).
/// `DARNER_TABLES_RAW_CBV=1` (off by default; needs renderer port 5,
/// `DARNER_PORT_CBV=1`): a table whose constant buffers all lie in buffer copies on
/// 16 bytes is mirrored at its place like any other ([`cbvs_raw`]). With port 5
/// shaders read them as raw bytes through the slots' twins, which the mirror
/// makes raw views of the copy, and each draw refreshes what it reads
/// ([`readable`]); before, such a table was made afresh in dynamic slots for
/// every draw that bound it (about 9,200 tables and 64,000 entries a frame).
fn tables_raw_cbv() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::port_cbv::on() && std::env::var_os("DARNER_TABLES_RAW_CBV").is_some_and(|v| v == "1"))
}

/// Whether every constant buffer view of `group`'s table at `table` lies in a
/// buffer copy on 16 bytes, where the mirror makes a raw view of it.
fn cbvs_raw(group: &TableGroup, table: u64) -> bool {
    group.entries.iter().filter(|u| u.kind == ResourceType::Cbv).all(|u| {
        let handle = table + u64::from(u.table_offset_dwords) * 4;
        matches!(crate::descriptor::view(handle), Some(View::Constant(address, size))
            if address.is_multiple_of(16)
                && crate::shadow::find(address, u64::from(size)).is_some_and(|s| s.gpu(address).is_multiple_of(16)))
    })
}

/// Whether every constant buffer view of `group`'s table at `table` lies in
/// the fed graphics heap, bound there (`crate::ported_core_const`): the
/// table is then left at its place.
fn cbvs_fed(group: &TableGroup, table: u64) -> bool {
    let all = group.entries.iter().filter(|u| u.kind == ResourceType::Cbv).all(|u| {
        let handle = table + u64::from(u.table_offset_dwords) * 4;
        crate::descriptor::view(handle).is_some_and(|view| crate::ported_core_const::direct(&view))
    });
    if all {
        crate::ported_core_const::table_left();
    }
    all
}

/// Whether every constant buffer view of `group`'s table at `table` reads in
/// the twin ([`constant_direct`]).
fn cbvs_direct(group: &TableGroup, table: u64) -> bool {
    group.entries.iter().filter(|u| u.kind == ResourceType::Cbv).all(|u| {
        let handle = table + u64::from(u.table_offset_dwords) * 4;
        crate::descriptor::view(handle).is_some_and(|view| constant_direct(&view))
    })
}

/// Whether entry `e` of the group at root parameter `slot` is one the shader
/// resolves itself (`binds` from [`State::table_binds`]): its host work skipped.
fn bound_direct(binds: &Few<(u8, u64, bool), 16>, slot: u8, e: usize) -> bool {
    e < 64 && binds.iter().any(|b| b.0 == slot && b.1 & (1 << e) != 0)
}

/// What a bind found of a table's entries: [`State::table_binds`]' lists,
/// kept for the thread.
type BindLists = (
    Vec<crate::table_buffers::bind::Decision>,
    Vec<(u64, [u32; 3], bool)>,
    Vec<usize>,
    Vec<Result<(ID3D12Resource, u32), crate::table_buffers::bind::HostWhy>>,
);

thread_local! {
    static BIND_SCRATCH: std::cell::RefCell<BindLists> = const { std::cell::RefCell::new((Vec::new(), Vec::new(), Vec::new(), Vec::new())) };
}

fn readable(list: &HostList, kind: ResourceType, view: &View) {
    if kind == ResourceType::Cbv && crate::heap_twin::cbv_direct() && constant_direct(view) {
        return;
    }
    // (`DARNER_PORTED_CORE_CONST`: nor of one bound in the fed graphics heap.)
    if kind == ResourceType::Cbv && crate::ported_core_const::direct(view) {
        return;
    }
    #[cfg(feature = "diagnostics")]
    let mut mark = crate::copystat::stage_mark();
    const UNORDERED_ACCESS: u32 = 0x8;
    let placed = crate::descriptor::host::placed_texture(view);
    let view = placed.as_ref().unwrap_or(view);
    // Buffer views read title memory: their range is copied at submission;
    // what shaders write through unordered access goes back to it after.
    if let Some((shadow, address, len)) = crate::descriptor::host::buffer_copy(view) {
        let _naming = crate::winused::naming(crate::winused::Namer::Table);
        shadow.refresh(list, address, len);
        if kind == ResourceType::Uav {
            // A shader that cannot store to buffers leaves the range as
            // the title has it: nothing to find afterwards.
            if STORES.get() || !write_skip() {
                shadow.shader_writes(list, address, len, 0);
            } else {
                #[cfg(feature = "diagnostics")]
                {
                    crate::copystat::add(crate::copystat::C::GpuWritesLeftOut, 1);
                    crate::copystat::add(crate::copystat::C::GpuWritesLeftOutBytes, len);
                }
            }
        }
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::stage("rd.buffer", &mut mark);
    match (view, kind) {
        (View::Shader(resource, _), ResourceType::Srv) => {
            // A view the title placed, in another format, in the memory of
            // a texture the host writes: that texture's texels, copied on
            // the host (title memory does not have them).
            // (Both copies on the host stand in for title memory the
            // console reads as it is: the layer's uses of the textures,
            // `crate::alias_rt::Via::Layer`.)
            crate::alias_rt::layer(crate::alias_rt::Site::Seed, || {
                crate::texture::seed_pending(list, *resource as This);
            });
            let aliased = crate::alias_rt::layer(crate::alias_rt::Site::FormatAlias, || {
                crate::resource::alias_of(*resource as This)
                    .is_some_and(|source| crate::texture::alias(list, *resource as This, source.get()))
            });
            if !aliased
                && let Some(t) = crate::resource::host_copy(*resource as This)
                && t.flags() & 0x7 == 0
            {
                // (A texture the title writes: no target, depth or unordered
                // access, `crate::texture::title_written`.)
                // Of a texture the title placed, the levels the view shows.
                let first = match (&placed, view) {
                    (Some(_), View::Shader(_, Some(desc))) => crate::resource::first_mip(desc),
                    _ => 0,
                };
                crate::texture::upload_from(list, *resource as This, first);
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("rd.texture", &mut mark);
            // A depth texture shaders also write: what they wrote, first.
            list.twin_use(*resource as This, false, false, crate::twintrace::Trigger::ShaderRead);
            // The depth target the draw only tests is read in both ways at
            // once: both read states, which its preparation asks for too.
            let (tested, _) = TESTED_DEPTH.get();
            let state = if tested != 0 && tested == *resource {
                TESTED_DEPTH.set((tested, true));
                DEPTH_READ | SHADER_RESOURCE
            } else {
                SHADER_RESOURCE
            };
            // (A slot the draw's shaders declare: a read, for aliased
            // textures, `crate::alias_rt::Via`.)
            crate::alias_rt::via(crate::alias_rt::Via::Bind, || {
                crate::list::ensure_state(list, *resource as This, state);
            });
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("rd.state", &mut mark);
            // `DARNER_DUMP_READS=1`: textures shaders read are dumped with the targets too
            // (a pass's input written in an earlier frame, which no pass of the frame writes).
            #[cfg(feature = "diagnostics")]
            {
                static READS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                // Only textures the card writes (targets, depth, unordered access), not materials.
                if *READS.get_or_init(|| crate::switch::on("DARNER_DUMP_READS"))
                    && crate::resource::host_copy(*resource as This).is_some_and(|t| t.flags() & 0x7 != 0)
                {
                    crate::capture::note_target(*resource as This);
                }
            }
            #[cfg(feature = "diagnostics")]
            if tracing::enabled!(tracing::Level::DEBUG)
                && let Some(t) = crate::resource::host_resource(*resource as This)
            {
                // SAFETY: a live resource.
                let d = unsafe { t.GetDesc() };
                if d.Flags.0 & 7 == 0 {
                    tracing::debug!(
                        resource = format_args!("{resource:#x}"),
                        ?d,
                        "a shader reads a texture the title fills"
                    );
                }
            }
        }
        (View::Unordered(resource, _, _), ResourceType::Uav) => {
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(*resource as This);
            // Some compute-written textures are also read by the title CPU.
            list.texture_written(*resource as This);
            crate::readwatch::written(*resource as This, crate::readwatch::UAV);
            // Unordered access to a depth texture is its colour twin's.
            // (`DARNER_TWIN_READ_UAV`: of a pipeline that never stores, a
            // read: the twin brought up to date, not marked written.)
            let write = TWIN_UAV_WRITES.get();
            if !list.twin_use(*resource as This, true, write, crate::twintrace::Trigger::UnorderedView) {
                crate::alias_rt::via(crate::alias_rt::Via::Bind, || {
                    crate::list::ensure_state(list, *resource as This, UNORDERED_ACCESS);
                });
            } else if !write {
                crate::resource::TWINS[5].fetch_add(1, Ordering::Relaxed);
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("rd.uav", &mut mark);
        }
        _ => {}
    }
}

/// The pixel shaders whose draws get their slots listed
/// ([`State::slots_text`]): `DARNER_LIST_SLOTS`, hash prefixes separated
/// by commas. None by default.
#[cfg(feature = "diagnostics")]
fn list_slots() -> &'static [String] {
    static LIST: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    LIST.get_or_init(|| {
        std::env::var("DARNER_LIST_SLOTS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    })
}

/// A fingerprint of the 4 KiB of title memory at `at` (FNV-1a, 64 bits; of
/// 4 KiB of zeros it is always the same value, which `slots.py` knows), or
/// "unreadable".
#[cfg(feature = "diagnostics")]
fn print_4k(at: u64) -> String {
    let mut bytes = [0u8; 4096];
    if at == 0 || !crate::host::read_into(at as *const u8, &mut bytes) {
        return "unreadable".into();
    }
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for b in bytes {
        hash = (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The `bytes` of title memory at `at`: how many are mapped, and the
/// fingerprints of the first and the last 4 KiB (a texture's smallest
/// levels lie first, its largest last).
#[cfg(feature = "diagnostics")]
fn memory_state(at: u64, bytes: u64) -> String {
    let mapped = crate::texture::mapped_bytes(at as *const u8, bytes as usize);
    let last = at + bytes.saturating_sub(4096);
    format!("memory={at:#x} mapped={mapped}/{bytes} first4k={} last4k={}", print_4k(at), print_4k(last))
}

/// Title texture `this` for the frame listing: its size, whether it has a
/// host copy (not made here), its staging buffer's state, whether the host
/// copied into it, and its memory ([`memory_state`]).
#[cfg(feature = "diagnostics")]
fn texture_state(this: This) -> String {
    let Some((at, desc)) = crate::resource::texture_memory(this) else {
        return "not a texture".into();
    };
    // SAFETY: 56 bytes in the description's layout.
    let words = unsafe { std::ptr::from_ref(&desc).cast::<[u32; 14]>().read_unaligned() };
    let bytes = crate::resource::placed_bytes(&words).unwrap_or(0);
    let staged = match crate::texture::staged_state(this) {
        Some((uploaded, dirty)) => format!("staged=yes uploaded={uploaded} dirty={dirty}"),
        None => "staged=no".into(),
    };
    format!(
        "{}x{} f{} levels={} host_copy={} {staged} host_written={} title_fills={} {}",
        u64::from(words[4]) | u64::from(words[5]) << 32,
        words[6],
        words[8],
        words[7] >> 16,
        crate::resource::host_made(this).is_some(),
        crate::texture::host_wrote(this as usize),
        crate::resource::title_fills(this),
        memory_state(at as u64, bytes)
    )
}

/// A view of the title's heap for the frame listing: a texture with its
/// state ([`texture_state`]; a placed one that has no resource yet with
/// its memory alone), anything else in a few words.
#[cfg(feature = "diagnostics")]
fn view_state(view: Option<&View>) -> String {
    match view {
        None => "no view".into(),
        Some(View::Placed(false, r, d)) if r[0] != 1 => {
            let address = u64::from(d[10]) | u64::from(d[11]) << 32;
            let state = match crate::resource::texture_at_made(address, r) {
                Some(this) => texture_state(this),
                None => format!(
                    "{}x{} f{} levels={} resource=none {}",
                    u64::from(r[4]) | u64::from(r[5]) << 32,
                    r[6],
                    r[8],
                    r[7] >> 16,
                    memory_state(address, crate::resource::placed_bytes(r).unwrap_or(0))
                ),
            };
            // (Last, so that readers of the older lines still find
            // theirs: the level the view starts at, and how many it shows.)
            format!("placed texture view_format={} {state} view_levels={}+{}", d[0], d[4], d[5] as i32)
        }
        Some(View::Shader(r, d)) if crate::resource::texture_memory(*r as This).is_some() => {
            format!(
                "texture object {r:#x} view_format={} {} view_levels={}",
                d.as_ref().map_or(0, |d| d[0]),
                texture_state(*r as This),
                d.as_ref().map_or("all".to_owned(), |d| format!("{}+{}", d[4], d[5] as i32))
            )
        }
        Some(v) => format!("{v:?}").chars().take(80).collect(),
    }
}

/// A view in a few words (diagnostics builds).
#[cfg(feature = "diagnostics")]
fn describe(view: Option<&View>) -> String {
    let texture = |r: This| {
        crate::resource::host_made(r).map(|t| {
            // SAFETY: a live resource.
            let d = unsafe { t.GetDesc() };
            format!("{}x{} f{} flags {:#x} of {r:?}", d.Width, d.Height, d.Format.0, d.Flags.0)
        })
    };
    match view {
        None => "no view".into(),
        Some(v @ View::Shader(r, _)) => texture(*r as This)
            .unwrap_or_else(|| format!("buffer {:?}", crate::descriptor::host::buffer_range(v))),
        Some(v @ View::Unordered(r, ..)) => match texture(*r as This) {
            Some(t) => format!("uav texture {t}"),
            None => format!(
                "uav resource {r:#x} buffer {:?}",
                crate::descriptor::host::buffer_range(v)
            ),
        },
        Some(View::Placed(u, r, d)) => format!(
            "placed uav={u} dim {} {}x{} f{} layout {:#x} at {:#x}",
            r[0],
            u64::from(r[4]) | u64::from(r[5]) << 32,
            r[6],
            r[8],
            r[11],
            u64::from(d[10]) | u64::from(d[11]) << 32
        ),
        // The first four values, as a colour rectangle's constants are.
        Some(View::Constant(address, size))
            if *size >= 16 && crate::texture::committed(*address as *const u8, 16) =>
        {
            // SAFETY: 16 committed bytes of title memory.
            let v = unsafe { (*address as *const [f32; 4]).read_unaligned() };
            format!("Constant({address:#x}, {size}) {v:?}")
        }
        Some(v) => format!("{v:?}").chars().take(60).collect(),
    }
}

/// The console's own primitive topologies.
const TRIANGLE_FAN: u32 = 6;
const RECTANGLES: u32 = 17;
const LINE_LOOP: u32 = 18;
const QUADS: u32 = 19;
const QUAD_STRIP: u32 = 20;

/// Effective `(width, height)` of a bound render target view at its mip slice.
fn rtv_bounds(texture: &ID3D12Resource, desc: Option<&D3D12_RENDER_TARGET_VIEW_DESC>) -> Option<(i32, i32)> {
    // SAFETY: a live resource.
    let r = unsafe { texture.GetDesc() };
    if r.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        return None;
    }
    let mip = match desc {
        // SAFETY: each arm reads the union variant matching `d.ViewDimension`.
        Some(d) => unsafe {
            match d.ViewDimension {
                D3D12_RTV_DIMENSION_TEXTURE1D => d.Anonymous.Texture1D.MipSlice,
                D3D12_RTV_DIMENSION_TEXTURE1DARRAY => d.Anonymous.Texture1DArray.MipSlice,
                D3D12_RTV_DIMENSION_TEXTURE2D => d.Anonymous.Texture2D.MipSlice,
                D3D12_RTV_DIMENSION_TEXTURE2DARRAY => d.Anonymous.Texture2DArray.MipSlice,
                D3D12_RTV_DIMENSION_TEXTURE3D => d.Anonymous.Texture3D.MipSlice,
                _ => 0,
            }
        },
        None => 0,
    };
    let w = (r.Width >> mip).max(1).min(i32::MAX as u64) as i32;
    let h = if r.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE1D {
        1
    } else {
        (r.Height >> mip).max(1).min(i32::MAX as u32) as i32
    };
    Some((w, h))
}

/// Effective `(width, height)` of a bound depth-stencil view at its mip slice.
fn dsv_bounds(texture: &ID3D12Resource, desc: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>) -> (i32, i32) {
    // SAFETY: a live resource.
    let r = unsafe { texture.GetDesc() };
    let mip = match desc {
        // SAFETY: each arm reads the union variant matching `d.ViewDimension`.
        Some(d) => unsafe {
            match d.ViewDimension {
                D3D12_DSV_DIMENSION_TEXTURE1D => d.Anonymous.Texture1D.MipSlice,
                D3D12_DSV_DIMENSION_TEXTURE1DARRAY => d.Anonymous.Texture1DArray.MipSlice,
                D3D12_DSV_DIMENSION_TEXTURE2D => d.Anonymous.Texture2D.MipSlice,
                D3D12_DSV_DIMENSION_TEXTURE2DARRAY => d.Anonymous.Texture2DArray.MipSlice,
                _ => 0,
            }
        },
        None => 0,
    };
    let w = (r.Width >> mip).max(1).min(i32::MAX as u64) as i32;
    let h = if r.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE1D {
        1
    } else {
        (r.Height >> mip).max(1).min(i32::MAX as u32) as i32
    };
    (w, h)
}

/// Clamps `rect` to `[0..width, 0..height]` when target bounds are present so
/// the viewport/scissor render area never exceeds the smallest bound target.
fn clamp_scissor(rect: RECT, bounds: Option<(i32, i32)>) -> RECT {
    match bounds {
        Some((w, h)) => {
            let left = rect.left.clamp(0, w);
            let top = rect.top.clamp(0, h);
            RECT {
                left,
                top,
                right: rect.right.clamp(left, w),
                bottom: rect.bottom.clamp(top, h),
            }
        }
        None => rect,
    }
}

/// Fixed-function state, straight onto the host list.
pub(crate) fn viewports(list: &HostList, viewports: &[D3D12_VIEWPORT]) {
    // SAFETY: an open list.
    unsafe { list.list.RSSetViewports(viewports) };
}

pub(crate) fn scissors(list: &HostList, rects: &[RECT]) {
    // SAFETY: an open list.
    unsafe { list.list.RSSetScissorRects(rects) };
}

pub(crate) fn blend_factor(list: &HostList, factor: Option<&[f32; 4]>) {
    // SAFETY: an open list.
    unsafe { list.list.OMSetBlendFactor(factor) };
}

pub(crate) fn stencil_ref(list: &HostList, reference: u32) {
    #[cfg(feature = "diagnostics")]
    crate::capture::op(std::ptr::from_ref(list) as usize, || format!("STENCIL REF {reference:#x}"));
    // SAFETY: an open list.
    unsafe { list.list.OMSetStencilRef(reference) };
}

pub(crate) fn depth_bounds(list: &HostList, min: f32, max: f32) {
    #[cfg(feature = "diagnostics")]
    crate::capture::op(std::ptr::from_ref(list) as usize, || {
        format!("DEPTH BOUNDS {min}..{max}")
    });
    if crate::host::host().is_some_and(|h| h.depth_bounds())
        && let Ok(l1) = list.list.cast::<ID3D12GraphicsCommandList1>()
    {
        // SAFETY: an open list on a device that supports depth bounds.
        unsafe { l1.OMSetDepthBounds(min, max) };
    }
}

/// The frame [`PASS_FRAME_NANOS`] counts for, and the nanoseconds its runs
/// of the pass over textures picked by index took ([`texspk_pass_ms`]).
static PASS_FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
static PASS_FRAME_NANOS: AtomicU64 = AtomicU64::new(0);

/// `DARNER_TEXSPK_SHARED_CLOCK=1` (off, under test): a frame's runs of the
/// pass are held to the frame's cap together while they run. Without it the
/// frame's total ([`PASS_FRAME_NANOS`]) grows only at a run's end, and runs
/// that start together on several threads each see the whole cap left: the
/// cap bounds each run, not the frame (on a route at 1440p the pass took
/// 46.8 ms in slow frames against 5.2 ms in others; 206 of 254 frames over
/// 40 ms had 15 ms or more of it). With it each run adds its time to the
/// frame's total as it goes (every [`STEP_NS`] or more, from the run's
/// start, its prep before the loop included), and the loop stops at the
/// frame's total; a run that begins with the total at the cap only flips
/// the slots whose uploads finished. Each run adds only its own time since
/// its last addition, so the total never counts a run twice and goes down
/// only at the next frame.
///
/// And for the pass's 5-second line, with or without it (frames with
/// `DARNER_TEXSPK_PASS_MS` set): frames whose total passed their cap, the
/// largest total, runs begun with the frame's total at the cap.
mod pass_clock {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::time::Instant;

    use super::{PASS_FRAME, PASS_FRAME_NANOS};

    /// A run adds its time to the frame's once this much has gathered.
    pub(super) const STEP_NS: u64 = 250_000;

    pub(super) fn shared() -> bool {
        crate::asked_for!("DARNER_TEXSPK_SHARED_CLOCK")
    }

    /// The frame's cap (the largest a run of it used, ns), 0 before its
    /// first run.
    pub(super) static FRAME_CAP_NANOS: AtomicU64 = AtomicU64::new(0);
    /// Runs begun with the frame's total at its cap, since the last line.
    pub(super) static AT_CAP: AtomicU64 = AtomicU64::new(0);
    /// Since the last line: frames, those over their cap, the largest total.
    static FRAMES: AtomicU64 = AtomicU64::new(0);
    static OVER: AtomicU64 = AtomicU64::new(0);
    static MOST_NANOS: AtomicU64 = AtomicU64::new(0);

    /// At a frame's first run: the last frame's total into the line, and the
    /// new frame's from 0.
    pub(super) fn frame_ended() {
        let spent = PASS_FRAME_NANOS.swap(0, Relaxed);
        let cap = FRAME_CAP_NANOS.swap(0, Relaxed);
        if cap == 0 {
            return;
        }
        FRAMES.fetch_add(1, Relaxed);
        MOST_NANOS.fetch_max(spent, Relaxed);
        if spent > cap {
            OVER.fetch_add(1, Relaxed);
        }
    }

    /// One run on the shared clock: its frame, the cap, when it last added
    /// to the frame's total, and all it has added (or would have, had the
    /// frame not moved on) since its start.
    pub(super) struct Run {
        frame: u64,
        cap_ns: u64,
        mark: Instant,
        accounted: u64,
    }

    impl Run {
        pub(super) fn new(frame: u64, cap_ns: u64, from: Instant) -> Run {
            Run { frame, cap_ns, mark: from, accounted: 0 }
        }

        /// `ns` more of this run into its frame's total; the total after
        /// it. A frame moved on gets none of it: then the run's own.
        fn add(&self, ns: u64) -> u64 {
            if PASS_FRAME.load(Relaxed) == self.frame {
                PASS_FRAME_NANOS.fetch_add(ns, Relaxed).saturating_add(ns)
            } else {
                self.accounted
            }
        }

        /// Whether the frame's runs reached the cap by `now`, this run's time
        /// not yet added included (added once [`STEP_NS`] gathered).
        pub(super) fn reached(&mut self, now: Instant) -> bool {
            let delta = now.saturating_duration_since(self.mark).as_nanos() as u64;
            let total = if delta >= STEP_NS {
                self.mark = now;
                self.accounted = self.accounted.saturating_add(delta);
                self.add(delta)
            } else if PASS_FRAME.load(Relaxed) == self.frame {
                PASS_FRAME_NANOS.load(Relaxed).saturating_add(delta)
            } else {
                self.accounted.saturating_add(delta)
            };
            total >= self.cap_ns
        }

        /// At the run's end, `spent` ns from its start: the rest not added.
        pub(super) fn end(mut self, spent: u64) {
            let rest = spent.saturating_sub(self.accounted);
            if rest > 0 {
                self.accounted = spent;
                self.add(rest);
            }
        }
    }

    /// The 5-second line's part (empty when no frame had a cap since the
    /// last), and starts the period again.
    pub(crate) fn take_line() -> String {
        let frames = FRAMES.swap(0, Relaxed);
        let over = OVER.swap(0, Relaxed);
        let most = MOST_NANOS.swap(0, Relaxed);
        let at_cap = AT_CAP.swap(0, Relaxed);
        if frames == 0 && at_cap == 0 {
            return String::new();
        }
        format!(
            "; frames under DARNER_TEXSPK_PASS_MS {frames}, of them {over} with the pass's total past the cap, the largest total \
             {:.1} ms; runs begun with the frame's total at the cap {at_cap} (shared clock {})",
            most as f64 / 1e6,
            if shared() { "on" } else { "off" }
        )
    }
}

pub(crate) use pass_clock::take_line as texspk_clock_line;

/// The milliseconds a frame's runs of the pass over textures picked by index
/// take together at most (`DARNER_TEXSPK_PASS_MS=<n>`, 1 to 1000; unset or
/// 0: each run within `DARNER_TEXTURE_STAGE_MS` alone, as before). The
/// slots left wait for the next frame's runs, as those past a run's time do
/// now; runs before a bake keep their own budget.
///
/// The pass runs several times a frame (its own, the early one at the
/// frame's first draw, 16 ms each in the launcher): walking through the
/// world it took 2.2-2.7 s of each 5 seconds in the stretches with frames
/// over 50 ms (3,000 uploads a second, every one through a staging buffer
/// made for it and detiled whole), 0.6-0.9 s in calm ones. With 8 ms (RTX
/// 4090, Ryzen 9 7950X3D, DLSS Quality, no frame cap, the walking route
/// through the first boat mission) the mean went from 39.4 to 47.0 fps.
/// What changes for the picture: a texture picked by index may show a frame
/// or more later in such a burst (its slot shows what it showed until then,
/// `DARNER_SHOW_NEW_LATER`).
///
/// With `DARNER_AB` (`DARNER_TEXSPK_PASS_MS=8|16`, or `8|auto`): each run
/// takes the cap of the moment; slots left wait for the next run either way.
///
/// `DARNER_TEXSPK_PASS_MS=auto` (opt-in, under test): the frame's baseline
/// from the slack of the frames before it ([`pass_auto`]).
fn texspk_pass_ms() -> Option<u64> {
    texspk_pass_setting().map(PassMs::ms)
}

/// What `DARNER_TEXSPK_PASS_MS` says ([`parse_pass_ms`]).
fn texspk_pass_setting() -> Option<PassMs> {
    crate::valued!("DARNER_TEXSPK_PASS_MS", Option<PassMs>, parse_pass_ms)
}

/// `DARNER_TEXSPK_PASS_MS`: a number of milliseconds or `auto`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PassMs {
    Fixed(u64),
    Auto,
}

impl PassMs {
    /// The frame's baseline: the number, or under `auto` the one
    /// [`pass_auto::frame`] chose at the frame's first run.
    fn ms(self) -> u64 {
        match self {
            PassMs::Fixed(ms) => ms,
            PassMs::Auto => pass_auto::BUDGET_MS.load(Ordering::Relaxed),
        }
    }
}

/// `auto` (any case, spaces around it allowed), or a number as before: 1 to
/// 1000 (more is 1000); 0, garbage or unset is `None`, as before.
fn parse_pass_ms(v: Option<&str>) -> Option<PassMs> {
    let v = v?.trim();
    if v.eq_ignore_ascii_case("auto") {
        return Some(PassMs::Auto);
    }
    v.parse::<u64>().ok().filter(|&ms| ms > 0).map(|ms| PassMs::Fixed(ms.min(1000)))
}

/// `DARNER_TEXSPK_PASS_MS=auto`: the pass's baseline a frame from the frame's
/// slack. The 8 ms of the launcher was chosen where the processor limits the
/// frame; at native 1440p, where the card does (frame 27 ms, the submitting
/// thread about 10 ms of it), 16 ms halved how long late textures waited
/// (median 29 -> 12 ms) at no frame cost, and 32 ms gained nothing more and
/// cost frames.
///
/// slack = smoothed frame time - smoothed submitting time (the submitting
/// thread's time in its submissions, `host::submitting_ns`), each an
/// exponential average over about [`SMOOTH_FRAMES`] frames; budget =
/// clamp([`FLOOR_MS`] + slack x [`SHARE`], [`FLOOR_MS`], [`CEILING_MS`]).
/// `texspk_cap_ms` applies on top as with a number.
///
/// It cannot run away: the pass runs inside the submitting thread's time, so
/// each millisecond more of budget it uses is a millisecond more of
/// submitting time and a millisecond less of slack, which takes back half a
/// millisecond of budget (a gain of one half against itself); where the
/// submitting thread fills the frame the slack is near 0 and the budget the
/// floor, and the ceiling holds it whatever the measures say.
///
/// No clock is read for it: frame times are the intervals the frame meter
/// already measures at each present (`host::presented_totals`), the
/// submitting time the sum the frame-rate line prints, both run totals
/// read once a frame and differenced.
mod pass_auto {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    pub(super) const FLOOR_MS: f64 = 8.0;
    pub(super) const CEILING_MS: f64 = 16.0;
    /// The share of the slack the budget grows by.
    pub(super) const SHARE: f64 = 0.5;
    /// The span of the exponential averages, in frames.
    pub(super) const SMOOTH_FRAMES: f64 = 30.0;

    /// The current frame's budget (milliseconds), the floor until a frame
    /// has been measured.
    pub(super) static BUDGET_MS: AtomicU64 = AtomicU64::new(FLOOR_MS as u64);
    /// Since the last 5-second line: frames chosen for, their budgets' sum,
    /// lowest, highest; and the last smoothed slack (microseconds, may be
    /// under zero), frame and submitting times (microseconds).
    static FRAMES: AtomicU64 = AtomicU64::new(0);
    static SUM_MS: AtomicU64 = AtomicU64::new(0);
    static LOW_MS: AtomicU64 = AtomicU64::new(u64::MAX);
    static HIGH_MS: AtomicU64 = AtomicU64::new(0);
    static SLACK_US: AtomicU64 = AtomicU64::new(0);
    static FRAME_US: AtomicU64 = AtomicU64::new(0);
    static SUBMIT_US: AtomicU64 = AtomicU64::new(0);

    /// The smoothed frame and submitting times (milliseconds); `primed` once
    /// a frame was measured.
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub(super) struct Smoothed {
        pub(super) frame_ms: f64,
        pub(super) submit_ms: f64,
        pub(super) primed: bool,
    }

    /// The averages, and the run totals last read: presents, their
    /// nanoseconds, the submitting thread's nanoseconds.
    struct State {
        smoothed: Smoothed,
        last: Option<[u64; 3]>,
    }

    static STATE: Mutex<State> = Mutex::new(State { smoothed: Smoothed { frame_ms: 0.0, submit_ms: 0.0, primed: false }, last: None });

    /// One frame's step: the frame's frame and submitting times
    /// (milliseconds) into the averages; the new averages and the budget in
    /// whole milliseconds. The first measured frame starts the averages.
    pub(super) fn step(prev: Smoothed, frame_ms: f64, submit_ms: f64) -> (Smoothed, u64) {
        let alpha = 2.0 / (SMOOTH_FRAMES + 1.0);
        let next = if prev.primed {
            Smoothed {
                frame_ms: prev.frame_ms + alpha * (frame_ms - prev.frame_ms),
                submit_ms: prev.submit_ms + alpha * (submit_ms - prev.submit_ms),
                primed: true,
            }
        } else {
            Smoothed { frame_ms, submit_ms, primed: true }
        };
        (next, budget(next.frame_ms - next.submit_ms))
    }

    /// clamp(floor + slack x share, floor, ceiling), whole milliseconds
    /// (rounded); a slack that is not a number gives the floor.
    pub(super) fn budget(slack_ms: f64) -> u64 {
        let ms = FLOOR_MS + slack_ms * SHARE;
        if ms.is_nan() { FLOOR_MS as u64 } else { ms.clamp(FLOOR_MS, CEILING_MS).round() as u64 }
    }

    /// At a frame's first run of the pass (once a frame): the frames since
    /// the last call, measured, into the averages and [`BUDGET_MS`].
    pub(super) fn frame() {
        let (presents, present_ns) = crate::host::presented_totals();
        let submitting = crate::host::submitting_ns();
        let Ok(mut state) = STATE.lock() else { return };
        let now = [presents, present_ns, submitting];
        let last = state.last.replace(now);
        let Some([p0, n0, s0]) = last else { return };
        // No present since the last call: nothing new to measure.
        let frames = presents.wrapping_sub(p0);
        if frames == 0 || frames > 1 << 32 {
            return;
        }
        let per = |a: u64, b: u64| a.wrapping_sub(b) as f64 / 1e6 / frames as f64;
        let (smoothed, ms) = step(state.smoothed, per(present_ns, n0), per(submitting, s0));
        state.smoothed = smoothed;
        drop(state);
        BUDGET_MS.store(ms, Ordering::Relaxed);
        FRAMES.fetch_add(1, Ordering::Relaxed);
        SUM_MS.fetch_add(ms, Ordering::Relaxed);
        LOW_MS.fetch_min(ms, Ordering::Relaxed);
        HIGH_MS.fetch_max(ms, Ordering::Relaxed);
        let us = |ms: f64| (ms * 1000.0) as i64 as u64;
        SLACK_US.store(us(smoothed.frame_ms - smoothed.submit_ms), Ordering::Relaxed);
        FRAME_US.store(us(smoothed.frame_ms), Ordering::Relaxed);
        SUBMIT_US.store(us(smoothed.submit_ms), Ordering::Relaxed);
    }

    /// The 5-second line's part (empty when no frame chose a budget since
    /// the last), and starts the period again.
    pub(crate) fn take_line() -> String {
        let frames = FRAMES.swap(0, Ordering::Relaxed);
        let sum = SUM_MS.swap(0, Ordering::Relaxed);
        let low = LOW_MS.swap(u64::MAX, Ordering::Relaxed);
        let high = HIGH_MS.swap(0, Ordering::Relaxed);
        if frames == 0 {
            return String::new();
        }
        let ms = |us: &AtomicU64| us.load(Ordering::Relaxed) as i64 as f64 / 1000.0;
        format!(
            "; budget a frame under DARNER_TEXSPK_PASS_MS=auto over {frames} frames: mean {:.1} ms, lowest {low}, highest \
             {high}; smoothed slack {:.1} ms (frame {:.1} ms, submitting thread {:.1} ms)",
            sum as f64 / frames as f64,
            ms(&SLACK_US),
            ms(&FRAME_US),
            ms(&SUBMIT_US)
        )
    }
}

pub(crate) use pass_auto::take_line as texspk_auto_line;

#[cfg(test)]
mod pass_auto_tests {
    use super::pass_auto::{Smoothed, budget, step};
    use super::{PassMs, parse_pass_ms};

    /// Smoothed (frame, submitting) after `n` frames of the same times.
    fn settled(frame_ms: f64, submit_ms: f64) -> (Smoothed, u64) {
        step(Smoothed::default(), frame_ms, submit_ms)
    }

    /// The measured cases: native 1440p (frame 27 ms, the submitting thread
    /// 10 ms) gives the ceiling; a frame the submitting thread fills, the
    /// floor; a slack below zero, the floor; in between, half the slack.
    #[test]
    fn the_budget_follows_half_the_slack_between_floor_and_ceiling() {
        assert_eq!(settled(27.0, 10.0).1, 16);
        assert_eq!(settled(17.7, 17.7).1, 8);
        assert_eq!(settled(17.0, 19.5).1, 8);
        assert_eq!(settled(20.0, 14.0).1, 11);
        assert_eq!(budget(-100.0), 8);
        assert_eq!(budget(1000.0), 16);
        assert_eq!(budget(f64::NAN), 8);
    }

    /// A step from a full frame to a slack one moves the budget over some
    /// thirty frames, not at once, and back down the same way.
    #[test]
    fn a_step_change_is_smoothed() {
        let (mut s, first) = settled(18.0, 18.0);
        assert_eq!(first, 8);
        let mut budgets = Vec::new();
        for _ in 0..120 {
            let (next, ms) = step(s, 27.0, 10.0);
            s = next;
            budgets.push(ms);
        }
        assert!(budgets[0] <= 9, "one frame moves it little: {}", budgets[0]);
        assert!(budgets.windows(2).all(|w| w[0] <= w[1]), "it only rises: {budgets:?}");
        let reached = budgets.iter().position(|&ms| ms == 16).expect("reaches the ceiling");
        assert!((15..=60).contains(&reached), "over tens of frames: {reached}");
        let (mut down, mut at) = (s, 16);
        for _ in 0..5 {
            (down, at) = step(down, 18.0, 18.0);
        }
        assert!(at > 8, "five full frames do not drop it to the floor: {at}");
        for _ in 0..200 {
            (down, at) = step(down, 18.0, 18.0);
        }
        assert_eq!(at, 8);
    }

    /// `auto` or a number; 0, garbage or unset as before (no cap).
    #[test]
    fn the_switch_reads_auto_a_number_or_nothing() {
        assert_eq!(parse_pass_ms(Some("auto")), Some(PassMs::Auto));
        assert_eq!(parse_pass_ms(Some(" AUTO ")), Some(PassMs::Auto));
        assert_eq!(parse_pass_ms(Some("8")), Some(PassMs::Fixed(8)));
        assert_eq!(parse_pass_ms(Some("5000")), Some(PassMs::Fixed(1000)));
        assert_eq!(parse_pass_ms(Some("0")), None);
        assert_eq!(parse_pass_ms(Some("eight")), None);
        assert_eq!(parse_pass_ms(Some("8ms")), None);
        assert_eq!(parse_pass_ms(None), None);
        assert_eq!(PassMs::Fixed(12).ms(), 12);
    }

    /// `DARNER_TEXSPK_AUTO_FLAT` (on; `=0` off): the auto budget is the cap, on any card
    /// and in a catch-up; without it the doubling and tripling as before.
    #[test]
    fn the_flat_auto_cap_is_the_budget() {
        use super::pass_cap_ms;
        const GIB: u64 = 1 << 30;
        assert_eq!(pass_cap_ms(12, true, Some(16 * GIB), true, false, false), 12);
        assert_eq!(pass_cap_ms(12, true, Some(16 * GIB), true, false, true), 12);
        assert_eq!(pass_cap_ms(16, true, Some(8 * GIB), false, true, true), 16);
        assert_eq!(pass_cap_ms(12, false, Some(16 * GIB), true, false, false), 24);
        assert_eq!(pass_cap_ms(12, false, Some(16 * GIB), true, false, true), 36);
        assert_eq!(pass_cap_ms(12, false, Some(8 * GIB), true, false, false), 12);
    }

    /// The shared clock: two runs of a frame add their own time as they go
    /// (a step at a time), each sees the other's, and their ends add only
    /// what they had not; a frame moved on gets nothing of an older run.
    #[test]
    fn the_runs_of_a_frame_share_its_clock() {
        use super::pass_clock::{Run, STEP_NS};
        use super::{PASS_FRAME, PASS_FRAME_NANOS};
        use std::sync::atomic::Ordering::Relaxed;
        use std::time::{Duration, Instant};
        // (The only test that touches the frame's clock.)
        const FRAME: u64 = u64::MAX - 77;
        PASS_FRAME.store(FRAME, Relaxed);
        PASS_FRAME_NANOS.store(0, Relaxed);
        let t0 = Instant::now();
        let at = |us: u64| t0 + Duration::from_micros(us);
        let cap = 8_000_000;
        let mut a = Run::new(FRAME, cap, t0);
        let mut b = Run::new(FRAME, cap, t0);
        // Under a step: nothing added yet.
        assert!(!a.reached(at(100)));
        assert_eq!(PASS_FRAME_NANOS.load(Relaxed), 0);
        assert!(!a.reached(at(3_000)));
        assert!(!b.reached(at(3_000)));
        assert_eq!(PASS_FRAME_NANOS.load(Relaxed), 6_000_000);
        // Each alone is under the cap, together they are at it.
        assert!(a.reached(at(5_000)));
        assert_eq!(PASS_FRAME_NANOS.load(Relaxed), cap);
        assert!(b.reached(at(3_000 + STEP_NS / 1000 - 1)));
        // The ends add only the rest: a ran 5 ms, b 4.5 ms in all.
        a.end(5_000_000);
        b.end(4_500_000);
        assert_eq!(PASS_FRAME_NANOS.load(Relaxed), 9_500_000);
        // A run of a frame gone by adds nothing to the new one's.
        let mut old = Run::new(FRAME, cap, t0);
        PASS_FRAME.store(FRAME + 1, Relaxed);
        PASS_FRAME_NANOS.store(0, Relaxed);
        assert!(!old.reached(at(1_000)));
        old.end(2_000_000);
        assert_eq!(PASS_FRAME_NANOS.load(Relaxed), 0);
    }
}

/// A run's time within the frame's cap of `cap_ms` milliseconds when the
/// frame's runs took `spent_ns` nanoseconds already: no more than `span`.
fn pass_span_left(span: std::time::Duration, cap_ms: u64, spent_ns: u64) -> std::time::Duration {
    let cap = std::time::Duration::from_millis(cap_ms);
    span.min(cap.saturating_sub(std::time::Duration::from_nanos(spent_ns)))
}

/// The frame's cap of the pass ([`texspk_cap_ms`] on the setting's
/// baseline); with `DARNER_TEXSPK_AUTO_FLAT` (on; `=0` off) under `auto` the auto
/// budget itself ([`pass_cap_ms`]).
fn texspk_frame_cap_ms(setting: PassMs, vram_budget: Option<u64>, room: bool, pressured: bool, catchup_active: bool) -> u64 {
    let flat = setting == PassMs::Auto && crate::toggled!("DARNER_TEXSPK_AUTO_FLAT");
    pass_cap_ms(setting.ms(), flat, vram_budget, room, pressured, catchup_active)
}

/// `flat`: the baseline as it is. The auto budget already follows the
/// frame's slack (8-16 ms); doubled on a card over 12 GiB and tripled in a
/// catch-up it was 16-48 ms, past the slack it was chosen from. A number
/// (and `auto` without the switch) keeps [`texspk_cap_ms`].
fn pass_cap_ms(base_ms: u64, flat: bool, vram_budget: Option<u64>, room: bool, pressured: bool, catchup_active: bool) -> u64 {
    if flat { base_ms } else { texspk_cap_ms(base_ms, vram_budget, room, pressured, catchup_active) }
}

/// Effective per-frame texture pass cap in milliseconds from the configured
/// `DARNER_TEXSPK_PASS_MS` baseline.
///
/// Cards with > 12 GiB VRAM and free room get twice the baseline cap (capped
/// at 1000 ms) so larger staging budgets can drain, and an active catch-up
/// burst (`on_time >= 1024`, `room`, not pressured) triples the baseline cap
/// instead of being clamped back down to the calm-frame cap. Cards at
/// `<= 12 GiB`, full cards (`!room`), or pressured host RAM keep the baseline
/// cap.
fn texspk_cap_ms(
    base_cap_ms: u64,
    vram_budget: Option<u64>,
    room: bool,
    pressured: bool,
    catchup_active: bool,
) -> u64 {
    const GIB: u64 = 1 << 30;
    if !room || pressured {
        return base_cap_ms;
    }
    let scaled = if catchup_active {
        base_cap_ms.saturating_mul(3)
    } else if vram_budget.is_some_and(|b| b > 12 * GIB) {
        base_cap_ms.saturating_mul(2)
    } else {
        base_cap_ms
    };
    scaled.min(1000)
}

/// Preserve the existing per-axis clamp and check the grid before submitting it.
fn direct_mesh_grid(groups: [u32; 3]) -> Option<([u32; 3], u32)> {
    // DirectX-Headers d3d12.h. The pinned windows bindings omit this constant.
    const D3D12_MS_DISPATCH_MAX_THREAD_GROUPS_PER_GRID: u64 = 0x3f_ffff;
    let dims = groups.map(|n| n.min(D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION));
    let [x, y, z] = dims.map(u64::from);
    let total = x * y * z;
    (total <= D3D12_MS_DISPATCH_MAX_THREAD_GROUPS_PER_GRID).then_some((dims, total as u32))
}

/// Per-frame texture staging byte budget scaled from the adapter's local VRAM
/// budget (`None` keeps the 192 MiB 12 GiB baseline).
fn staging_budget_per_frame(vram_budget: Option<u64>) -> u64 {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    match vram_budget {
        Some(budget) if budget <= 6 * GIB => 96 * MIB,
        Some(budget) if budget >= 20 * GIB => 384 * MIB,
        Some(budget) if budget > 12 * GIB => 256 * MIB,
        _ => 192 * MIB,
    }
}

#[cfg(test)]
mod tests {
    use super::{SharedTables, staging_budget_per_frame};

    #[test]
    fn shared_tables_go_back_with_the_last_list() {
        let mut shared = SharedTables::default();
        let (a, b) = ((1, (0x1000, 4, 9)), (1, (0x2000, 4, 9)));
        assert_eq!(shared.found(5, a, 7), None);
        shared.added(5, a, 7, 100, 4);
        // Same records at another table, another title heap or another host
        // heap: not the same table.
        assert_eq!(shared.found(5, b, 7), None);
        assert_eq!(shared.found(5, (2, a.1), 7), None);
        assert_eq!(shared.found(5, a, 8), None);
        assert_eq!(shared.found(5, a, 7), Some(100));
        assert_eq!(shared.found(5, a, 7), Some(100));
        assert_eq!(shared.dropped(1, 7, 100, false), None);
        assert_eq!(shared.dropped(1, 7, 100, false), None);
        // The next frame makes its own; the last list still using the old
        // run gives it back.
        assert_eq!(shared.found(6, a, 7), None);
        assert_eq!(shared.dropped(1, 7, 100, false), Some(4));
        assert_eq!(shared.dropped(1, 7, 100, false), None);
        // Two lists that made the same table at once: each run goes back
        // with its own list, and the one found later is the last made.
        shared.added(6, a, 7, 200, 4);
        shared.added(6, a, 7, 300, 4);
        assert_eq!(shared.found(6, a, 7), Some(300));
        assert_eq!(shared.dropped(1, 7, 200, false), Some(4));
        assert_eq!(shared.found(6, a, 7), Some(300));
        assert_eq!(shared.dropped(1, 7, 300, false), None);
        assert_eq!(shared.dropped(1, 7, 300, false), None);
        assert_eq!(shared.dropped(1, 7, 300, false), Some(4));
        assert_eq!(shared.found(6, a, 7), None);
        assert!(shared.gone.is_empty());
    }

    #[test]
    fn same_records_at_another_table_are_found_until_their_run_goes() {
        let mut shared = SharedTables::default();
        let (a, b) = ((1, (0x1000, 4, 9)), (1, (0x2000, 4, 9)));
        assert_eq!(shared.found_same(5, 1, 7, 4, 9), None);
        shared.added(5, a, 7, 100, 4);
        // Another table of the same records, not another heap, host heap,
        // count or contents.
        assert_eq!(shared.found(5, b, 7), None);
        assert_eq!(shared.found_same(5, 1, 7, 4, 9), Some(100));
        assert_eq!(shared.found_same(5, 2, 7, 4, 9), None);
        assert_eq!(shared.found_same(5, 1, 8, 4, 9), None);
        assert_eq!(shared.found_same(5, 1, 7, 8, 9), None);
        assert_eq!(shared.found_same(5, 1, 7, 4, 7), None);
        // Parked, it is used again; once it goes back, it is not found.
        assert_eq!(shared.dropped(1, 7, 100, true), None);
        assert_eq!(shared.dropped(1, 7, 100, true), None);
        assert_eq!(shared.parked, 1);
        assert_eq!(shared.found_same(5, 1, 7, 4, 9), Some(100));
        assert_eq!(shared.parked, 0);
        assert_eq!(shared.dropped(1, 7, 100, false), Some(4));
        assert_eq!(shared.found_same(5, 1, 7, 4, 9), None);
        // The last made of the same records is the one found; a parked
        // run unparked for room is not.
        shared.added(5, a, 7, 200, 4);
        shared.added(5, b, 7, 300, 4);
        assert_eq!(shared.found_same(5, 1, 7, 4, 9), Some(300));
        assert_eq!(shared.dropped(1, 7, 300, true), None);
        assert_eq!(shared.dropped(1, 7, 300, true), None);
        assert!(shared.unparked(Some((1, 7))));
        assert_eq!(shared.found_same(5, 1, 7, 4, 9), None);
        // Nor one of a frame gone by.
        assert_eq!(shared.found_same(6, 1, 7, 4, 9), None);
        assert_eq!(shared.dropped(1, 7, 200, true), Some(4));
    }

    #[test]
    fn parked_tables_wait_for_the_next_list_or_frame() {
        let mut shared = SharedTables::default();
        let (a, b) = ((1, (0x1000, 4, 9)), (1, (0x2000, 8, 9)));
        shared.added(5, a, 7, 100, 4);
        shared.added(5, b, 7, 200, 8);
        // The list that made them has run: they stay for a later list.
        assert_eq!(shared.dropped(1, 7, 100, true), None);
        assert_eq!(shared.dropped(1, 7, 200, true), None);
        assert_eq!(shared.parked, 2);
        assert_eq!(shared.found(5, a, 7), Some(100));
        assert_eq!(shared.parked, 1);
        assert_eq!(shared.found(5, a, 7), Some(100));
        assert_eq!(shared.dropped(1, 7, 100, true), None);
        assert_eq!(shared.dropped(1, 7, 100, true), None);
        // No room in another title heap or host heap leaves them; in theirs
        // they go.
        assert!(!shared.unparked(Some((2, 7))));
        assert!(!shared.unparked(Some((1, 8))));
        assert!(shared.unparked(Some((1, 7))));
        assert_eq!(shared.parked, 0);
        shared.gone.sort_unstable();
        assert_eq!(std::mem::take(&mut shared.gone), [(1, 7, 100, 4), (1, 7, 200, 8)]);
        assert_eq!(shared.found(5, a, 7), None);
        // A run parked at the end of a frame goes back with the next.
        shared.added(5, a, 7, 300, 4);
        assert_eq!(shared.dropped(1, 7, 300, true), None);
        assert_eq!(shared.found(6, a, 7), None);
        assert_eq!(shared.gone, [(1, 7, 300, 4)]);
        assert_eq!(shared.parked, 0);
        // Of a frame gone by, nothing is parked.
        shared.gone.clear();
        shared.added(6, a, 7, 400, 4);
        assert_eq!(shared.found(7, b, 7), None);
        assert_eq!(shared.dropped(1, 7, 400, true), Some(4));
        assert_eq!(shared.parked, 0);
    }

    #[test]
    fn direct_mesh_grid_limits() {
        use super::direct_mesh_grid;
        assert_eq!(direct_mesh_grid([2047, 2049, 1]), Some(([2047, 2049, 1], 4_194_303)));
        assert_eq!(direct_mesh_grid([2048, 2048, 1]), None);
        assert_eq!(direct_mesh_grid([u32::MAX; 3]), None);
        assert_eq!(direct_mesh_grid([65_536, 1, 1]), Some(([65_535, 1, 1], 65_535)));
        assert_eq!(direct_mesh_grid([4, 0, 2]), Some(([4, 0, 2], 0)));
        assert_eq!(direct_mesh_grid([4, 3, 0]), Some(([4, 3, 0], 0)));
    }

    #[test]
    fn view_address_snapshot_resolves_each_descriptor_once() {
        use super::{RootType, USER_VIEW_ADDRESS, UserData, snapshot_view_addresses};
        let word = |index, slot, dword, kind| UserData { index, slot, dword, root: RootType::Other(kind) };
        let data = [
            word(0, 1, 4, USER_VIEW_ADDRESS + 1),
            word(1, 1, 8, USER_VIEW_ADDRESS),
            word(2, 1, 4, USER_VIEW_ADDRESS),
            word(3, 2, 4, USER_VIEW_ADDRESS + 1),
            word(4, 3, 4, USER_VIEW_ADDRESS + 4),
        ];
        let mut seen = Vec::new();
        let addresses = snapshot_view_addresses(&data, |slot, dword| {
            seen.push((slot, dword));
            (seen.len() as u64) << 32 | u64::from(dword)
        });
        assert_eq!(seen, [(1, 4), (1, 8), (2, 4)]);
        assert_eq!(&*addresses, &[(seen[0], 0x1_0000_0004), (seen[1], 0x2_0000_0008), (seen[2], 0x3_0000_0004)]);
    }

    #[test]
    fn a_frames_pass_runs_share_the_texspk_cap() {
        use super::pass_span_left;
        use std::time::Duration;
        let ms = Duration::from_millis;
        // The first run of a frame: the run's own time, or the cap if less.
        assert_eq!(pass_span_left(ms(16), 8, 0), ms(8));
        assert_eq!(pass_span_left(ms(4), 8, 0), ms(4));
        // Later runs: what the frame has left.
        assert_eq!(pass_span_left(ms(16), 8, 5_000_000), ms(3));
        // Spent: nothing (the run stops at its first slot).
        assert_eq!(pass_span_left(ms(16), 8, 9_000_000), Duration::ZERO);
    }

    #[test]
    fn texspk_cap_scales_with_vram_and_catchup() {
        use super::texspk_cap_ms;
        const GIB: u64 = 1 << 30;
        // 12 GiB baseline keeps 8 ms when calm and scales to 24 ms on catchup.
        assert_eq!(texspk_cap_ms(8, Some(12 * GIB), true, false, false), 8);
        assert_eq!(texspk_cap_ms(8, Some(12 * GIB), true, false, true), 24);
        // >12 GiB (e.g. 16 GiB RTX 5080) with room doubles calm cap to 16 ms, 24 ms on catchup.
        assert_eq!(texspk_cap_ms(8, Some(16 * GIB), true, false, false), 16);
        assert_eq!(texspk_cap_ms(8, Some(16 * GIB), true, false, true), 24);
        // Full card or host-RAM pressure never expands the cap.
        assert_eq!(texspk_cap_ms(8, Some(16 * GIB), false, false, true), 8);
        assert_eq!(texspk_cap_ms(8, Some(16 * GIB), true, true, true), 8);
        // Clamped at 1000 ms.
        assert_eq!(texspk_cap_ms(600, Some(16 * GIB), true, false, true), 1000);
    }

    #[test]
    fn staging_budget_scales_with_vram_budget() {
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;
        assert_eq!(staging_budget_per_frame(None), 192 * MIB);
        assert_eq!(staging_budget_per_frame(Some(4 * GIB)), 96 * MIB);
        assert_eq!(staging_budget_per_frame(Some(6 * GIB)), 96 * MIB);
        assert_eq!(staging_budget_per_frame(Some(8 * GIB)), 192 * MIB);
        assert_eq!(staging_budget_per_frame(Some(12 * GIB)), 192 * MIB);
        assert_eq!(staging_budget_per_frame(Some(13 * GIB)), 256 * MIB);
        assert_eq!(staging_budget_per_frame(Some(14 * GIB)), 256 * MIB);
        assert_eq!(staging_budget_per_frame(Some(16 * GIB)), 256 * MIB);
        assert_eq!(staging_budget_per_frame(Some(20 * GIB)), 384 * MIB);
        assert_eq!(staging_budget_per_frame(Some(24 * GIB)), 384 * MIB);
        assert_eq!(staging_budget_per_frame(Some(32 * GIB)), 384 * MIB);
    }

    /// The bake's decoration records: the range at byte 0x78 of its
    /// constants, only a plausible one.
    #[test]
    fn a_bakes_record_range_is_read_at_0x78() {
        use super::bake_record_range;
        let mut constants = vec![0u32; 0x80 / 4];
        assert_eq!(bake_record_range(&constants), None);
        constants[0x78 / 4] = 3;
        constants[0x7c / 4] = 7;
        assert_eq!(bake_record_range(&constants), Some((3, 7)));
        // Empty, reversed, implausibly long, or not there.
        constants[0x7c / 4] = 3;
        assert_eq!(bake_record_range(&constants), None);
        constants[0x7c / 4] = 2;
        assert_eq!(bake_record_range(&constants), None);
        constants[0x7c / 4] = 3 + 257;
        assert_eq!(bake_record_range(&constants), None);
        constants[0x7c / 4] = 3 + 256;
        assert_eq!(bake_record_range(&constants), Some((3, 259)));
        assert_eq!(bake_record_range(&constants[..0x78 / 4 + 1]), None);
    }

    /// Slot numbers among a bake's words: each once in the order they come,
    /// not 0, only those that hold a texture view, at most 1,024.
    #[test]
    fn bake_candidates_are_texture_slots_once() {
        use super::bake_candidates;
        let words = vec![12, 0, 9, 12, 0x3f80_0000, 5, 9, 7];
        assert_eq!(bake_candidates(words, |w| w < 1000 && w != 7), vec![12, 9, 5]);
        let many: Vec<u32> = (1..3000).rev().collect();
        let got = bake_candidates(many, |_| true);
        assert_eq!(got.len(), 1024);
        assert_eq!(got.first(), Some(&2999));
        assert!(bake_candidates(vec![0, 0], |_| true).is_empty());
    }

    /// `OMSetRenderTargets` records references to the bound render-target and
    /// depth-stencil host textures straight onto the command list. Even when no
    /// draw runs with them (dropped draws or later target switches) and the
    /// title releases the resources before submission, the list must keep both
    /// host textures alive until `reset` releases them cleanly.
    #[test]
    fn render_and_depth_targets_stay_alive_until_list_reset() {
        use super::State;
        use crate::object::{S_OK, This};
        use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
        use windows::core::Interface;

        type Release = extern "system" fn(This) -> u32;
        let _one = crate::watch::one_view_test();
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let _ = host.log_messages();

        let null = std::ptr::null();
        let res_iid = crate::object::guid(
            0x696442be,
            0xa72e,
            0x4059,
            [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
        );
        let make_target = |format: u32, flags: u32| -> This {
            let heap_props: [u32; 5] = [1, 0, 0, 0, 0];
            let desc: [u32; 14] = [
                3,
                0,
                0,
                0,
                16,
                0,
                16,
                1 | (1 << 16),
                format,
                1,
                0,
                0,
                flags,
                0,
            ];
            let mut out = null;
            assert_eq!(
                crate::resource::create_committed(
                    null,
                    heap_props.as_ptr().cast(),
                    0,
                    desc.as_ptr().cast(),
                    0,
                    null.cast(),
                    &res_iid,
                    &mut out,
                ),
                S_OK
            );
            out
        };
        let release = |o: This| crate::object::slot::<Release>(o, 0x10)(o);
        let com_refs = |r: &ID3D12Resource| -> u32 {
            // SAFETY: `r` is a live COM object; one reference is added and released.
            unsafe {
                let raw = r.as_raw();
                let unknown = &*(raw as *const *const windows::core::IUnknown_Vtbl);
                ((**unknown).AddRef)(raw);
                ((**unknown).Release)(raw)
            }
        };

        let mut rtv_slot = [0u64; 16];
        let mut dsv_slot = [0u64; 16];
        let rtv = rtv_slot.as_mut_ptr() as u64;
        let dsv = dsv_slot.as_mut_ptr() as u64;

        // Part 1: bind RTV + DSV, switch away, release both title resources
        // with no probe held, close, and submit — D3D12 debug layer flags a
        // deleted resource on `Close` if the command list did not retain them.
        let rt1 = make_target(28, 1); // DXGI_FORMAT_R8G8B8A8_UNORM, ALLOW_RENDER_TARGET
        let ds1 = make_target(40, 2); // DXGI_FORMAT_D32_FLOAT, ALLOW_DEPTH_STENCIL
        crate::descriptor::create_rtv(null, rt1, std::ptr::null(), rtv);
        crate::descriptor::create_dsv(null, ds1, std::ptr::null(), dsv);
        let list = host.new_list().unwrap();
        let mut state = State::default();
        state.set_targets(&list, &[rtv], dsv);
        state.set_targets(&list, &[], 0);
        assert_eq!(release(rt1), 0);
        assert_eq!(release(ds1), 0);
        list.close();
        assert_eq!(
            host.log_messages(),
            None,
            "releasing bound render/depth targets before submission must not trigger D3D12 errors"
        );
        host.execute(&[&list]);
        assert_eq!(
            host.log_messages(),
            None,
            "submitting a list whose bound render/depth targets were released must stay valid"
        );
        list.reset();

        // Part 2: verify exact COM reference retention on the list across
        // target switch + submission and clean release on `HostList::reset`.
        let rt2 = make_target(28, 1);
        let ds2 = make_target(40, 2);
        crate::descriptor::create_rtv(null, rt2, std::ptr::null(), rtv);
        crate::descriptor::create_dsv(null, ds2, std::ptr::null(), dsv);
        let probe_rt = crate::resource::host_resource(rt2).cloned().expect("host RT");
        let probe_ds = crate::resource::host_resource(ds2).cloned().expect("host DS");
        let rt_base = com_refs(&probe_rt);
        let ds_base = com_refs(&probe_ds);
        state.reset(null);
        state.set_targets(&list, &[rtv], dsv);
        state.set_targets(&list, &[], 0);
        assert_eq!(
            com_refs(&probe_rt),
            rt_base + 1,
            "command list must keep bound render target alive after switching targets"
        );
        assert_eq!(
            com_refs(&probe_ds),
            ds_base + 1,
            "command list must keep bound depth target alive after switching targets"
        );
        assert_eq!(release(rt2), 0);
        assert_eq!(release(ds2), 0);
        list.close();
        host.execute(&[&list]);
        assert_eq!(host.log_messages(), None);
        let rt_before_reset = com_refs(&probe_rt);
        let ds_before_reset = com_refs(&probe_ds);
        assert!(rt_before_reset > 1);
        assert!(ds_before_reset > 1);
        list.reset();
        assert_eq!(
            com_refs(&probe_rt),
            rt_before_reset - 1,
            "list reset must release its reference to the bound render target"
        );
        assert_eq!(
            com_refs(&probe_ds),
            ds_before_reset - 1,
            "list reset must release its reference to the bound depth target"
        );
        drop((probe_rt, probe_ds));
    }

    #[test]
    fn rectangle_vertex_bounds_widens_first_plus_count() {
        use super::{VertexView, rectangle_vertex_bounds};
        let view = VertexView {
            address: 0x1000_0000,
            size: 96,
            stride: 16,
        };
        assert_eq!(rectangle_vertex_bounds(view, 3, 1), Some((0x1000_0010, 48, 96)));
        assert_eq!(rectangle_vertex_bounds(view, 3, u32::MAX - 2), None);
        assert_eq!(rectangle_vertex_bounds(view, u32::MAX, 1), None);
        let wrap_addr = VertexView {
            address: u64::MAX - 16,
            ..view
        };
        assert_eq!(rectangle_vertex_bounds(wrap_addr, 3, 2), None);
        assert_eq!(rectangle_vertex_bounds(wrap_addr, 3, 0), None);
        let wide = VertexView {
            size: u32::MAX,
            stride: 0x4000_0000,
            ..view
        };
        assert_eq!(rectangle_vertex_bounds(wide, 3, 0), None);
    }

    /// The frontend's legacy-canvas viewport is looked for at the native
    /// output's size: 2560x1440 unless the runner names another.
    #[test]
    fn the_frontend_viewport_follows_the_native_output() {
        use super::native_output_size;
        assert_eq!(native_output_size(None), (2560.0, 1440.0));
        assert_eq!(native_output_size(Some("3440x1440")), (3440.0, 1440.0));
        assert_eq!(native_output_size(Some(" 5120X1440 ")), (5120.0, 1440.0));
        for bad in ["", "3440", "x1440", "0x1440", "3440x-1", "wide"] {
            assert_eq!(native_output_size(Some(bad)), (2560.0, 1440.0), "{bad:?}");
        }
    }

    #[cfg(windows)]
    fn test_title_list(kind: u32, pipeline: crate::object::This) -> (crate::object::This, crate::object::This) {
        use crate::object::{IUNKNOWN, S_OK};
        let null = std::ptr::null();
        let mut allocator = null;
        assert_eq!(
            crate::list::create_allocator(null, kind, &IUNKNOWN, &mut allocator),
            S_OK
        );
        let mut list = null;
        assert_eq!(
            crate::list::create_list(null, 0, kind, allocator, pipeline, &IUNKNOWN, &mut list),
            S_OK
        );
        (list, allocator)
    }

    #[cfg(windows)]
    fn test_release(object: crate::object::This) {
        use crate::object::{This, slot};
        assert_eq!(slot::<extern "system" fn(This) -> u32>(object, 0x10)(object), 0);
    }

    /// A Wave32 compute shader that stores a literal to the buffer UAV at table slot 0.
    #[cfg(windows)]
    fn test_store_pipeline(value: u32) -> crate::object::This {
        use crate::object::{IUNKNOWN, S_OK, This};
        let code = [
            0xBE85_0380, // s_mov_b32 s5, 0
            0xF408_0202, 0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0
            0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
            0x7E00_02FF, value, // v_mov_b32 v0, literal
            0xE070_0000, 0x8002_0000, // buffer_store_dword v0, off, s[8:11], 0
            0xBF81_0000, // s_endpgm
        ];
        let packet = [0u32, 0, 0, 0x0001_0001, 0x0010_0001, 0, 5 << 1];
        let meta = [
            0x403, 36, code.len() as u32, 0, 0, 0x0001_0440,
            // Resource record: a 4-dword UAV in the table passed in s4.
            0x41, 0x0303, 0, 0, 1, 0x0404, u32::MAX, 0,
        ];
        let code_offset = 64 + size_of_val(&packet) as u32;
        let meta_offset = code_offset + size_of_val(&code) as u32;
        let directory = [
            u32::from_le_bytes(*b"FSPX"), 1, 3, meta_offset + size_of_val(&meta) as u32,
            0, 64, size_of_val(&packet) as u32, 0,
            6, code_offset, size_of_val(&code) as u32, 0,
            7, meta_offset, size_of_val(&meta) as u32, 0,
        ];
        let part_size = directory[3];
        let header = [
            u32::from_le_bytes(*b"DXBC"), 0, 0, 0, 0, 1, 44 + part_size, 1, 36,
            u32::from_le_bytes(*b"ACCC"), part_size,
        ];
        let bytes: Vec<_> = header
            .into_iter()
            .chain(directory)
            .chain(packet)
            .chain(code)
            .chain(meta)
            .flat_map(u32::to_le_bytes)
            .collect();
        #[repr(C)]
        struct ComputeDesc {
            root: This,
            code: *const u8,
            size: usize,
        }
        let null = std::ptr::null();
        let desc = ComputeDesc {
            root: null,
            code: bytes.as_ptr(),
            size: bytes.len(),
        };
        let mut pipeline = null;
        assert_eq!(
            crate::pipeline::create_compute(
                null,
                std::ptr::from_ref(&desc).cast(),
                &IUNKNOWN,
                &mut pipeline
            ),
            S_OK
        );
        let started = std::time::Instant::now();
        while crate::pipeline::host_pipeline(pipeline).is_none() {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "the host did not make the compute pipeline"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        pipeline
    }

    #[cfg(windows)]
    #[test]
    fn clear_state_switches_compute_pipeline_without_losing_recorded_work() {
        use crate::object::{HRESULT, IUNKNOWN, S_OK, This, slot};
        let _one = crate::watch::one_view_test();
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let _ = host.log_messages();
        let expected = [0x1357_9bdfu32, 0x2468_ace0];
        let [a, b] = expected.map(test_store_pipeline);
        let (list, allocator) = test_title_list(2, a);

        let heap_desc: [u32; 8] = [0, 64, 1, 1, 0, 0, 0, 0];
        let mut heap = std::ptr::null();
        assert_eq!(
            crate::descriptor::create_heap(std::ptr::null(), heap_desc.as_ptr().cast(), &IUNKNOWN, &mut heap),
            S_OK
        );
        let start = crate::descriptor::heap(heap).start;
        let handles = [start, start + 32];
        let buffers = [crate::resource::test_buffer(64), crate::resource::test_buffer(64)];
        let ptrs = buffers.map(|buf| {
            let (ptr, _) = crate::resource::buffer_bytes(buf).expect("test buffer bytes");
            // SAFETY: 64 bytes of committed test buffer memory.
            unsafe { ptr.write_bytes(0, 64) };
            ptr
        });
        let uav = [39u32, 1, 0, 0, 1, 0, 0, 0, 1, 0];
        let heaps = slot::<extern "system" fn(This, u32, *const This)>(list, 0x100);
        let table = slot::<extern "system" fn(This, u32, u64)>(list, 0x118);
        let dispatch = slot::<extern "system" fn(This, u32, u32, u32)>(list, 0x70);
        let record = |buffer, handle| {
            let null = std::ptr::null();
            crate::descriptor::create_uav(null, buffer, null, &uav, handle);
            heaps(list, 1, &heap);
            table(list, 0, handle);
            dispatch(list, 1, 1, 1);
        };
        record(buffers[0], handles[0]);
        slot::<extern "system" fn(This, This)>(list, 0x58)(list, b);
        record(buffers[1], handles[1]);
        assert_eq!(slot::<extern "system" fn(This) -> HRESULT>(list, 0x48)(list), S_OK);
        test_release(a);
        test_release(b);
        host.execute(&[crate::list::host_list(list).expect("host list")]);
        assert_eq!(host.log_messages(), None);

        // SAFETY: both test buffers are mapped and the GPU has finished.
        let results = ptrs.map(|ptr| unsafe { ptr.cast::<u32>().read_volatile() });
        assert_eq!(results, expected);
        for object in [list, allocator, heap, buffers[0], buffers[1]] {
            test_release(object);
        }
    }

    #[cfg(windows)]
    #[test]
    fn clear_state_clears_graphics_bindings_retains_allocations_and_ignores_closed() {
        use super::FreshTable;
        use crate::object::{HRESULT, S_OK, This, slot};
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;

        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let _ = host.log_messages();
        let null = std::ptr::null();
        let (list, allocator) = test_title_list(0, null);
        crate::list::with_state(list, |host_list, state| {
            state.pipeline = 1;
            state.set_sample_mask(0x3);
            state.heaps = [0x100, 0x200];
            state.set_constants(false, 0, &[5], 0);
            state.set_view(true, 0, 7);
            state.vertex[0].address = 8;
            state.index.address = 16;
            state.targets.push(1);
            state.depth = 1;
            state.depth_state = 0x10;
            state.targets_synced = true;
            state.last_depth_state = 0x10;
            state.set_topology(host_list, 4);
            state.set_viewports(
                host_list,
                &[D3D12_VIEWPORT {
                    Width: 1.0,
                    Height: 1.0,
                    MaxDepth: 1.0,
                    ..Default::default()
                }],
            );
            state.set_scissors(
                host_list,
                &[RECT { right: 1, bottom: 1, ..Default::default() }],
            );
            state.set_blend_factor(host_list, Some(&[0.5; 4]));
            state.set_stencil_ref(host_list, 1);
            state.set_depth_bounds(host_list, 0.25, 0.75);
            state.host_pipeline = 1;
            state.host_roots = [1; 2];
            state.host_heaps = [1; 2];
            state.host_heaps_set = true;
            state.fresh_tables.insert(
                (1, 2, 3),
                FreshTable {
                    first: 4,
                    epoch: 5,
                    ready: Vec::new(),
                },
            );
            state.root_views.insert((0x1000, 1), (2, 3, 4, 5));
        });

        let clear = slot::<extern "system" fn(This, This)>(list, 0x58);
        clear(list, null);
        crate::list::with_state(list, |_, state| {
            assert_eq!(state.pipeline, 0);
            assert_eq!(state.sample_mask, None);
            assert_eq!(state.heaps, [0; 2]);
            assert!(state.graphics.is_empty() && state.compute.is_empty());
            assert!(state.vertex.iter().all(|v| v.address == 0));
            assert_eq!(state.index.address, 0);
            assert!(state.targets.is_empty());
            assert_eq!(state.depth, 0);
            assert_eq!(state.depth_state, 0);
            assert!(!state.targets_synced);
            assert_eq!(state.last_depth_state, 0);
            assert_eq!(state.topology, 0);
            assert!(!state.topology_set);
            assert!(state.host_targets.is_none());
            assert!(state.target_bounds.is_none());
            assert!(state.viewports.is_empty());
            assert!(state.scissors.is_empty() && state.host_scissors.is_empty());
            assert_eq!(state.blend, None);
            assert_eq!(state.stencil, None);
            assert_eq!(state.depth_bounds, None);
            assert_eq!(state.host_pipeline, 0);
            assert_eq!(state.host_roots, [0; 2]);
            assert_eq!(state.host_heaps, [0; 2]);
            assert!(!state.host_heaps_set);
            assert_eq!(state.fresh_tables.get(&(1, 2, 3)).map(|t| t.first), Some(4));
            assert_eq!(state.root_views.get(&(0x1000, 1)), Some(&(2, 3, 4, 5)));
        });

        // Calling ClearState after Close must be ignored cleanly.
        let pso = test_store_pipeline(0x1111_2222);
        assert_eq!(slot::<extern "system" fn(This) -> HRESULT>(list, 0x48)(list), S_OK);
        clear(list, pso);
        crate::list::with_state(list, |_, state| {
            assert_eq!(state.pipeline, 0);
        });
        assert_eq!(host.log_messages(), None);

        // Reset re-opens the list so ClearState applies again.
        assert_eq!(
            slot::<extern "system" fn(This, This, This) -> HRESULT>(list, 0x50)(list, allocator, null),
            S_OK
        );
        clear(list, pso);
        crate::list::with_state(list, |_, state| {
            assert_eq!(state.pipeline, pso as usize);
        });
        assert_eq!(slot::<extern "system" fn(This) -> HRESULT>(list, 0x48)(list), S_OK);
        assert_eq!(host.log_messages(), None);

        test_release(pso);
        test_release(list);
        test_release(allocator);
    }
}

#[cfg(test)]
mod scissor_clamp_tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_12_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
    use windows::core::s;

    #[test]
    fn scissors_clamp_to_smallest_target_and_preserve_unbounded_draws() {
        let full_1440p = RECT { left: 0, top: 0, right: 2560, bottom: 1440 };
        assert_eq!(clamp_scissor(full_1440p, None), full_1440p);
        assert_eq!(
            clamp_scissor(full_1440p, Some((1706, 960))),
            RECT { left: 0, top: 0, right: 1706, bottom: 960 }
        );
        let inside = RECT { left: 531, top: 0, right: 1200, bottom: 800 };
        assert_eq!(clamp_scissor(inside, Some((1706, 960))), inside);
        let straddling = RECT { left: 531, top: 0, right: 1789, bottom: 1337 };
        assert_eq!(
            clamp_scissor(straddling, Some((1706, 960))),
            RECT { left: 531, top: 0, right: 1706, bottom: 960 }
        );
        let negative = RECT { left: -16, top: -8, right: 2560, bottom: 1440 };
        assert_eq!(
            clamp_scissor(negative, Some((1706, 960))),
            RECT { left: 0, top: 0, right: 1706, bottom: 960 }
        );
        let outside = RECT { left: 1800, top: 1000, right: 2560, bottom: 1440 };
        assert_eq!(
            clamp_scissor(outside, Some((1706, 960))),
            RECT { left: 1706, top: 960, right: 1706, bottom: 960 }
        );
    }

    /// Reproduces the `#726` DLSS Quality scenario (`2560x1440` viewport and
    /// scissor over a `1706x960` render target, switching targets in both
    /// orders, mip-sliced RTVs, and `State::replay`) on the hardware GPU with
    /// the D3D12 debug layer enabled when installed, asserting zero `id=1378`
    /// (`DRAW_POTENTIALLY_OUTSIDE_OF_VALID_RENDER_AREA`) warnings or errors.
    #[test]
    fn oversized_2560x1440_viewport_and_scissor_on_1706x960_target_runs_cleanly() {
        // SAFETY: optional debug-layer enablement before creating devices.
        unsafe {
            let mut dbg: Option<ID3D12Debug> = None;
            // Only when asked: the layer turned on after the host device was made (an
            // earlier test in this process) removes that device, and every later GPU
            // test fails (DARNER_TEST_DEBUG_LAYER=1, the test alone).
            if std::env::var_os("DARNER_TEST_DEBUG_LAYER").is_some_and(|v| v == "1")
                && D3D12GetDebugInterface(&mut dbg).is_ok()
                && let Some(d) = &dbg
            {
                d.EnableDebugLayer();
            }
        }
        let Some(host) = crate::host::host() else {
            return;
        };

        // 1. Verify `State` target/scissor tracking across all bind orders, mip slices, and `replay`.
        let make_title_rt = |width: u64, height: u32, mips: u16| -> This {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                CreationNodeMask: 1,
                VisibleNodeMask: 1,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Alignment: 0,
                Width: width,
                Height: height,
                DepthOrArraySize: 1,
                MipLevels: mips,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            };
            let mut out: This = std::ptr::null();
            let hr = crate::resource::create_committed(
                std::ptr::null(),
                (&raw const heap).cast(),
                0,
                (&raw const desc).cast(),
                0x4,
                std::ptr::null(),
                &crate::resource::PAGEABLE_IIDS[0],
                &mut out,
            );
            assert_eq!(hr, crate::object::S_OK);
            out
        };
        let rt_960 = make_title_rt(1706, 960, 1);
        let rt_1440 = make_title_rt(2560, 1440, 1);
        let rt_mipped = make_title_rt(2048, 2048, 4);
        let mut rtv_slots = vec![[0u64; 16]; 3];
        let h_960 = rtv_slots[0].as_mut_ptr() as u64;
        let h_1440 = rtv_slots[1].as_mut_ptr() as u64;
        let h_mip2 = rtv_slots[2].as_mut_ptr() as u64;
        crate::descriptor::create_rtv(std::ptr::null(), rt_960, std::ptr::null(), h_960);
        crate::descriptor::create_rtv(std::ptr::null(), rt_1440, std::ptr::null(), h_1440);
        // R8G8B8A8_UNORM (28), TEXTURE2D (4), MipSlice = 2 (512x512), PlaneSlice = 0
        let mip2_desc = [28u32, 4, 2, 0, 0, 0];
        crate::descriptor::create_rtv(std::ptr::null(), rt_mipped, &mip2_desc, h_mip2);

        let vp_1440 = D3D12_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: 2560.0,
            Height: 1440.0,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let sc_1440 = RECT { left: 0, top: 0, right: 2560, bottom: 1440 };
        let sc_960 = RECT { left: 0, top: 0, right: 1706, bottom: 960 };

        let list1 = host.new_list().expect("host list");
        let mut state = State::default();
        // Order A: viewport & scissor set BEFORE binding the 1706x960 target.
        state.set_viewports(&list1, &[vp_1440]);
        state.set_scissors(&list1, &[sc_1440]);
        assert_eq!(state.host_scissors, vec![sc_1440]);
        state.set_targets(&list1, &[h_960], 0);
        assert_eq!(state.scissors, vec![sc_1440], "title scissor must remain untouched");
        assert_eq!(state.target_bounds, Some((1706, 960)));
        assert_eq!(state.host_scissors, vec![sc_960], "host scissor must clamp to 1706x960 target");

        // Switching to a 2560x1440 target without re-setting scissors widens back to 2560x1440.
        state.set_targets(&list1, &[h_1440], 0);
        assert_eq!(state.target_bounds, Some((2560, 1440)));
        assert_eq!(state.host_scissors, vec![sc_1440]);

        // Multiple targets (2560x1440 + 1706x960): clamps to the smallest (1706x960).
        state.set_targets(&list1, &[h_1440, h_960], 0);
        assert_eq!(state.target_bounds, Some((1706, 960)));
        assert_eq!(state.host_scissors, vec![sc_960]);

        // Mip-sliced RTV (MipSlice = 2 of 2048x2048 => 512x512).
        state.set_targets(&list1, &[h_mip2], 0);
        assert_eq!(state.target_bounds, Some((512, 512)));
        assert_eq!(state.host_scissors, vec![RECT { left: 0, top: 0, right: 512, bottom: 512 }]);

        // Order B + replay onto a second host list: 1706x960 target bound first, then 2560x1440 scissor.
        state.set_targets(&list1, &[h_960], 0);
        state.set_scissors(&list1, &[sc_1440]);
        assert_eq!(state.host_scissors, vec![sc_960]);
        list1.close();

        let list2 = host.new_list().expect("second host list");
        state.replay(&list2);
        assert_eq!(state.target_bounds, Some((1706, 960)));
        assert_eq!(state.host_scissors, vec![sc_960]);
        list2.close();

        // Command-list reuse via `State::reset` must clear `target_bounds` and `host_scissors`.
        state.reset(std::ptr::null());
        assert_eq!(state.target_bounds, None);
        assert!(state.host_scissors.is_empty());
        let list3 = host.new_list().expect("third host list");
        state.set_scissors(&list3, &[sc_1440]);
        assert_eq!(state.host_scissors, vec![sc_1440], "after reset, unbounded scissors must not stay clamped");
        list3.close();

        // 2. Execute the actual draw on a standalone hardware device + InfoQueue and read back corner texels.
        let Some((adapter, _, _)) = darner_shader::emit::host::hardware_adapter() else {
            return;
        };
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: plain hardware device creation.
        if unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device) }.is_err() {
            return;
        }
        let Some(device) = device else { return };
        let info = device.cast::<ID3D12InfoQueue>().ok();
        if let Some(q) = &info {
            // SAFETY: clears startup messages before recording.
            unsafe { q.ClearStoredMessages() };
        }

        const SHADER: &[u8] = br#"
#define RS "RootFlags(0)"
[RootSignature(RS)]
float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}
[RootSignature(RS)]
float4 ps() : SV_Target { return float4(0, 1, 0, 1); }
"#;
        // SAFETY: compiles a minimal fullscreen triangle PSO, draws with a 2560x1440 viewport
        // and clamped scissor onto 1706x960, and verifies InfoQueue + pixel readback.
        unsafe {
            let compile = |entry, target| -> ID3DBlob {
                let mut blob = None;
                D3DCompile(SHADER.as_ptr().cast(), SHADER.len(), s!("sc"), None, None, entry, target, 0, 0, &mut blob, None).unwrap();
                blob.unwrap()
            };
            let (vs, ps) = (compile(s!("vs"), s!("vs_5_1")), compile(s!("ps"), s!("ps_5_1")));
            let vs_bytes = std::slice::from_raw_parts(vs.GetBufferPointer().cast::<u8>(), vs.GetBufferSize());
            let root: ID3D12RootSignature = device.CreateRootSignature(0, vs_bytes).unwrap();
            let mut pso_desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                VS: D3D12_SHADER_BYTECODE { pShaderBytecode: vs.GetBufferPointer(), BytecodeLength: vs.GetBufferSize() },
                PS: D3D12_SHADER_BYTECODE { pShaderBytecode: ps.GetBufferPointer(), BytecodeLength: ps.GetBufferSize() },
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            pso_desc.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
            pso_desc.BlendState.RenderTarget[0].RenderTargetWriteMask = 0xf;
            let pso: ID3D12PipelineState = device.CreateGraphicsPipelineState(&pso_desc).unwrap();

            let clear = D3D12_CLEAR_VALUE {
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                Anonymous: D3D12_CLEAR_VALUE_0 { Color: [0.0; 4] },
            };
            let mut target: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                        Width: 1706,
                        Height: 960,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    Some(&clear),
                    &mut target,
                )
                .unwrap();
            let target = target.unwrap();
            let rtv_heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                    NumDescriptors: 1,
                    ..Default::default()
                })
                .unwrap();
            let rtv = rtv_heap.GetCPUDescriptorHandleForHeapStart();
            device.CreateRenderTargetView(&target, None, rtv);

            let mut readback: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: 256,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut readback,
                )
                .unwrap();
            let readback = readback.unwrap();

            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .unwrap();
            let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &pso).unwrap();

            let bounds = rtv_bounds(&target, None);
            assert_eq!(bounds, Some((1706, 960)));
            let clamped = clamp_scissor(sc_1440, bounds);
            assert_eq!(clamped, sc_960);

            list.ClearRenderTargetView(rtv, &[0.0; 4], None);
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.SetGraphicsRootSignature(&root);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.RSSetViewports(&[vp_1440]);
            list.RSSetScissorRects(&[clamped]);
            list.DrawInstanced(3, 1, 0, 0);

            if let Some(q) = &info {
                let mut bad = Vec::new();
                for i in 0..q.GetNumStoredMessages() {
                    let mut size = 0;
                    if q.GetMessage(i, None, &mut size).is_err() || size == 0 {
                        continue;
                    }
                    let mut buf = vec![0u64; size.div_ceil(8)];
                    let m = buf.as_mut_ptr().cast::<D3D12_MESSAGE>();
                    if q.GetMessage(i, Some(m), &mut size).is_ok()
                        && ((*m).Severity.0 <= D3D12_MESSAGE_SEVERITY_ERROR.0
                            || (*m).ID == D3D12_MESSAGE_ID_DRAW_POTENTIALLY_OUTSIDE_OF_VALID_RENDER_AREA)
                    {
                        let text = std::slice::from_raw_parts((*m).pDescription, (*m).DescriptionByteLength);
                        bad.push(format!("id={} sev={}: {}", (*m).ID.0, (*m).Severity.0, String::from_utf8_lossy(text).trim_end_matches('\0')));
                    }
                }
                q.ClearStoredMessages();
                assert!(bad.is_empty(), "unexpected D3D12 draw validation messages: {bad:?}");
            }

            // Copy bottom-right pixel (1705, 959) to verify rasterization reached the target edge.
            list.ResourceBarrier(&[crate::host::transition(
                &target,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            let src = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&target),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let dst = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&readback),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                            Width: 1,
                            Height: 1,
                            Depth: 1,
                            RowPitch: 256,
                        },
                    },
                },
            };
            let box_ = D3D12_BOX { left: 1705, top: 959, front: 0, right: 1706, bottom: 960, back: 1 };
            list.CopyTextureRegion(&dst, 0, 0, 0, &src, Some(&box_));
            list.Close().unwrap();

            let cmd: ID3D12CommandList = list.cast().unwrap();
            let _cq = crate::host::compute_queue::to_queue(&queue);
            queue.ExecuteCommandLists(&[Some(cmd)]);
            drop(_cq);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let event = CreateEventW(None, false, false, None).unwrap();
            queue.Signal(&fence, 1).unwrap();
            fence.SetEventOnCompletion(1, event).unwrap();
            WaitForSingleObject(event, INFINITE);

            assert!(device.GetDeviceRemovedReason().is_ok());
            let mut ptr = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut ptr)).unwrap();
            let pixel = ptr.cast::<[u8; 4]>().read();
            readback.Unmap(0, None);
            assert_eq!(pixel, [0, 255, 0, 255]);

            for r in [rt_960, rt_1440, rt_mipped] {
                crate::object::slot::<extern "system" fn(This) -> u32>(r, 0x10)(r);
            }
        }
    }
}

#[cfg(test)]
mod record_hash_tests {
    use super::{Few, RecordHash};

    #[test]
    fn a_few_things_are_kept_in_order_however_many() {
        for n in 0..10u32 {
            let mut few: Few<u32, 4> = Few::default();
            (0..n).for_each(|i| few.push(n - i));
            assert_eq!(few.to_vec(), (0..n).map(|i| n - i).collect::<Vec<_>>());
            few.sort_unstable();
            assert_eq!(few.to_vec(), (1..=n).collect::<Vec<_>>());
        }
    }

    #[test]
    fn records_that_differ_hash_apart() {
        let of = |records: &[[u32; 3]]| {
            let mut h = RecordHash::default();
            records.iter().for_each(|r| h.add(*r));
            h.0
        };
        let mut seen = std::collections::HashSet::new();
        // One record, one word or two of it different; runs of zeros; order.
        for a in 0..64u32 {
            for b in 0..64u32 {
                for c in [0, 1, 0x8000_0000, u32::MAX] {
                    assert!(seen.insert(of(&[[a, b, c]])));
                    assert!(seen.insert(of(&[[1, 2, 3], [a, b, c]])));
                    assert!(seen.insert(of(&[[a, b, c], [1, 2, 3], [0, 0, 0]])));
                }
            }
        }
        assert!(seen.insert(of(&[])));
        // (One record of zeros is among the above.)
        let zeros: Vec<u64> = (2..100).map(|n| of(&vec![[0; 3]; n])).collect();
        assert!(zeros.iter().all(|h| seen.insert(*h)));
    }

    #[test]
    fn table_records_between_binds_are_told_apart() {
        use super::{FillSeen, RecordsSeen, records_between};
        assert_eq!(records_between(None, (1, 2, 5)), (RecordsSeen::First, None));
        // Not described (version 0): no fill count.
        assert_eq!(records_between(Some((1, 2, 0)), (1, 2, 0)), (RecordsSeen::Same, None));
        assert_eq!(records_between(Some((1, 2, 0)), (9, 2, 3)), (RecordsSeen::Constants, None));
        assert_eq!(records_between(Some((1, 2, 3)), (1, 9, 0)), (RecordsSeen::Others, None));
        // Both differ: the other records count.
        assert_eq!(records_between(Some((1, 2, 0)), (9, 9, 0)), (RecordsSeen::Others, None));
        // Fill versions.
        assert_eq!(records_between(Some((1, 2, 5)), (1, 2, 5)), (RecordsSeen::Same, None));
        assert_eq!(
            records_between(Some((1, 2, 5)), (1, 9, 5)),
            (RecordsSeen::Others, Some(FillSeen::SameVersionOtherRecords))
        );
        assert_eq!(
            records_between(Some((1, 2, 5)), (9, 2, 5)),
            (RecordsSeen::Constants, Some(FillSeen::SameVersionOtherRecords))
        );
        assert_eq!(
            records_between(Some((1, 2, 5)), (1, 2, 6)),
            (RecordsSeen::Same, Some(FillSeen::OtherVersionSameRecords))
        );
        assert_eq!(records_between(Some((1, 2, 5)), (1, 9, 6)), (RecordsSeen::Others, None));
    }

    #[test]
    fn bake_pass_budget_skips_full_heap_when_sources_on() {
        assert_eq!(super::resolve_bake_ms(None, true), 0);
        assert_eq!(super::resolve_bake_ms(None, false), 1500);
        assert_eq!(super::resolve_bake_ms(Some(250), true), 250);
        assert_eq!(super::resolve_bake_ms(Some(0), false), 0);
    }
}

#[cfg(test)]
mod zero_alloc_tests {
    use super::{Few, FreshTable, ReadyReader, host_signature};

    #[test]
    fn fresh_table_fits_single_cache_line_bucket() {
        const { assert!(std::mem::size_of::<ReadyReader>() <= 24); }
        const { assert!(std::mem::size_of::<FreshTable>() <= 48); }
        const { assert!(std::mem::size_of::<((u64, u32, u64), FreshTable)>() <= 64); }
    }

    #[test]
    fn ready_reader_layout_and_fresh_table_matching_and_clearing() {
        const { assert!(std::mem::size_of::<ReadyReader>() <= 24); }

        let mut table = FreshTable { first: 10, epoch: 0, ready: Vec::new() };
        assert_eq!(table.ready.capacity(), 0);
        let r = |plan: usize, direct_len: u32, stores: bool, tested_depth: usize| ReadyReader {
            plan,
            tested_depth,
            direct_len,
            stores,
            depth: false,
        };

        let r0 = r(0x1000, 4, false, 0);
        let r1 = r(0x1000, 4, true, 0);
        let r2 = r(0x1000, 5, false, 0);
        let r3 = r(0x1000, 4, false, 0xdead);

        assert_eq!(table.find_ready(1, &r0), None);
        table.note_ready(1, r0, false);
        assert_eq!(table.find_ready(1, &r0), Some(false));
        assert_eq!(table.find_ready(1, &ReadyReader { depth: true, ..r0 }), Some(false));
        assert_eq!(table.find_ready(1, &r1), None);
        assert_eq!(table.find_ready(1, &r2), None);
        assert_eq!(table.find_ready(1, &r3), None);

        table.note_ready(1, r1, false);
        table.note_ready(1, r2, true);
        table.note_ready(1, r3, true);
        assert_eq!(table.ready.len(), 4);
        assert_eq!(table.find_ready(1, &r2), Some(true));
        assert_eq!(table.find_ready(1, &r3), Some(true));

        // 5th through 16th are retained; 17th+ are capped at 16.
        for i in 4..20usize {
            table.note_ready(1, r(0x2000 + i, 1, false, 0), i % 2 == 0);
        }
        assert_eq!(table.ready.len(), 16);
        assert_eq!(table.find_ready(1, &r(0x2000 + 15, 1, false, 0)), Some(false));
        assert_eq!(table.find_ready(1, &r(0x2000 + 16, 1, false, 0)), None);

        // Advancing epoch clears previous readers while preserving Vec capacity.
        let cap = table.ready.capacity();
        assert_eq!(table.find_ready(2, &r0), None);
        table.note_ready(2, r3, true);
        assert_eq!(table.epoch, 2);
        assert_eq!(table.ready.len(), 1);
        assert_eq!(table.ready.capacity(), cap);
        assert_eq!(table.find_ready(2, &r3), Some(true));
        assert_eq!(table.find_ready(2, &r0), None);
        assert_eq!(table.find_ready(1, &r3), None);
    }

    #[test]
    fn few_dedup_and_eq_preserve_inline_invariant() {
        // Empty and single-element inline dedup.
        let mut a: Few<u32, 4> = Few::default();
        a.dedup();
        assert!(a.is_empty() && a.many.is_empty());
        a.push(9);
        a.dedup();
        assert_eq!(&*a, &[9]);
        assert!(a.many.is_empty());

        // Inline duplicates and exact-boundary inline dedup.
        let mut b: Few<u32, 4> = Few::default();
        for x in [1, 1, 2, 2] {
            b.push(x);
        }
        assert!(b.many.is_empty());
        b.dedup();
        assert_eq!(&*b, &[1, 2]);
        assert!(b.many.is_empty());
        assert_eq!(format!("{b:?}"), "[1, 2]");

        let mut exact: Few<u32, 4> = Few::default();
        for x in [1, 2, 3, 4] {
            exact.push(x);
        }
        assert!(exact.many.is_empty());
        exact.dedup();
        assert_eq!(&*exact, &[1, 2, 3, 4]);
        assert!(exact.many.is_empty());

        // Spilled staying spilled.
        let mut spilled: Few<u32, 4> = Few::default();
        for x in [1, 1, 2, 3, 4, 4, 5] {
            spilled.push(x);
        }
        assert!(!spilled.many.is_empty());
        spilled.dedup();
        assert_eq!(&*spilled, &[1, 2, 3, 4, 5]);
        assert!(!spilled.many.is_empty());

        // Spilled shrinking to exact inline boundary (`len == N`) moves back inline.
        let mut shrink_exact: Few<u32, 4> = Few::default();
        for x in [1, 1, 2, 3, 4] {
            shrink_exact.push(x);
        }
        assert!(!shrink_exact.many.is_empty());
        shrink_exact.dedup();
        assert_eq!(&*shrink_exact, &[1, 2, 3, 4]);
        assert!(shrink_exact.many.is_empty());
        assert_eq!(shrink_exact, exact);
        assert_ne!(shrink_exact, b);
        shrink_exact.push(5);
        assert_eq!(&*shrink_exact, &[1, 2, 3, 4, 5]);
        assert!(!shrink_exact.many.is_empty());
        assert_eq!(shrink_exact, spilled);

        // Spilled all-equal shrinks back inline and stays inline on next push.
        let mut all_eq: Few<u32, 4> = Few::default();
        for _ in 0..7 {
            all_eq.push(7);
        }
        assert!(!all_eq.many.is_empty());
        all_eq.dedup();
        assert_eq!(&*all_eq, &[7]);
        assert!(all_eq.many.is_empty());
        all_eq.push(8);
        assert_eq!(&*all_eq, &[7, 8]);
        assert!(all_eq.many.is_empty());
        assert_ne!(all_eq, b);
    }

    #[test]
    fn host_signature_shares_static_com_pointer_across_threads() {
        use windows::core::Interface;

        if crate::host::host().is_none() {
            return; // no host GPU
        }
        const THREADS: usize = 4;
        const DRAW: u32 = 0;
        const DISPATCH: u32 = 2;

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(THREADS));
        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    let draw_first = host_signature(DRAW, 16).expect("draw signature");
                    let disp_first = host_signature(DISPATCH, 12).expect("dispatch signature");
                    let draw_raw = draw_first.as_raw() as usize;
                    let disp_raw = disp_first.as_raw() as usize;
                    for _ in 0..32 {
                        let d = host_signature(DRAW, 16).expect("cached draw signature");
                        let c = host_signature(DISPATCH, 12).expect("cached dispatch signature");
                        assert_eq!(d.as_raw() as usize, draw_raw);
                        assert_eq!(c.as_raw() as usize, disp_raw);
                    }
                    (draw_raw, disp_raw)
                })
            })
            .collect();

        let results: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().expect("worker thread should exit cleanly"))
            .collect();
        let expected = results[0];
        assert_ne!(expected.0, 0);
        assert_ne!(expected.1, 0);
        assert_ne!(expected.0, expected.1);
        for &r in &results[1..] {
            assert_eq!(r, expected);
        }

        // Verify zero COM refcount churn on repeated TLS cache hits.
        let sig = host_signature(DRAW, 16).expect("main thread draw signature");
        assert_eq!(sig.as_raw() as usize, expected.0);
        let refs_before = crate::host::references(sig);
        for _ in 0..64 {
            let hit = host_signature(DRAW, 16).expect("hot draw signature");
            assert_eq!(hit.as_raw() as usize, expected.0);
        }
        assert_eq!(crate::host::references(sig), refs_before);
    }

    /// Opt-in release microbenchmark comparing per-draw state paths:
    /// baseline (`Vec<u32>` + SipHash + `Arc::clone` + 40-byte tuple) vs
    /// optimized (`Few<u32, 16>` + `AddressHash` + borrowed `&Arc` + 24-byte `ReadyReader`).
    #[test]
    #[ignore]
    fn draw_zero_alloc_bench() {
        use std::collections::HashMap;
        use std::hash::BuildHasherDefault;
        use std::hint::black_box;
        use std::sync::Arc;
        use std::time::Instant;

        const DRAWS: usize = 250_000;
        let keys: [(usize, u64); 16] =
            std::array::from_fn(|i| (0x7fff_0000usize, 0x1_0000_0000u64 + (i as u64) * 0x1000));
        let shadows: [Arc<u64>; 16] = std::array::from_fn(|i| Arc::new(i as u64 + 1));

        let mut base_map: HashMap<(usize, u64), (u32, Option<Arc<u64>>)> = HashMap::new();
        let mut fast_map: HashMap<
            (usize, u64),
            (u32, Option<Arc<u64>>),
            BuildHasherDefault<crate::host::AddressHash>,
        > = HashMap::default();
        for (i, (&key, shadow)) in keys.iter().zip(&shadows).enumerate() {
            base_map.insert(key, (i as u32, Some(shadow.clone())));
            fast_map.insert(key, (i as u32, Some(shadow.clone())));
        }

        // Baseline loop
        let mut base_ready: Vec<((usize, usize, bool, usize), bool)> = Vec::new();
        let mut base_acc = 0u64;
        let t_base = Instant::now();
        for i in 0..DRAWS {
            // selected indices in tables
            let mut sel: Vec<u32> = vec![3, 1, 3];
            sel.sort_unstable();
            sel.dedup();
            base_acc = base_acc.wrapping_add(u64::from(*sel.last().unwrap_or(&0)));
            // FreshTable::ready epoch refresh (40-byte tuple)
            let reader = (0x8000usize + (i & 3), 6usize, false, 0x5000usize);
            if i & 7 == 0 {
                base_ready.clear();
            }
            if let Some((_, depth)) = base_ready.iter().find(|(r, _)| *r == reader) {
                base_acc = base_acc.wrapping_add(u64::from(*depth));
            } else if base_ready.len() < 16 {
                base_ready.push((reader, false));
            }
            // root_srv_slots SipHash + Arc::clone hit
            let lookup = black_box(keys[i & 15]);
            if let Some((slot, shadow)) = base_map.get(&lookup) {
                let cloned = shadow.clone();
                base_acc = base_acc
                    .wrapping_add(u64::from(*slot))
                    .wrapping_add(cloned.as_deref().copied().unwrap_or(0));
            }
        }
        black_box(base_acc);
        let base_ns = t_base.elapsed().as_nanos() as f64;

        // Optimized loop
        let mut fast_table = FreshTable { first: 0, epoch: 0, ready: Vec::new() };
        let mut fast_acc = 0u64;
        let t_fast = Instant::now();
        for i in 0..DRAWS {
            // selected indices in tables (zero heap alloc)
            let mut sel: Few<u32, 16> = Few::default();
            sel.push(3);
            sel.push(1);
            sel.push(3);
            if sel.len() > 1 {
                sel.sort_unstable();
                sel.dedup();
            }
            fast_acc = fast_acc.wrapping_add(u64::from(*sel.last().unwrap_or(&0)));
            // FreshTable::ready packed 24-byte ReadyReader in Vec<ReadyReader>
            let epoch = (i >> 3) as u64 + 1;
            let reader = ReadyReader {
                plan: 0x8000usize + (i & 3),
                tested_depth: 0x5000usize,
                direct_len: 6,
                stores: false,
                depth: false,
            };
            if let Some(depth) = fast_table.find_ready(epoch, &reader) {
                fast_acc = fast_acc.wrapping_add(u64::from(depth));
            } else {
                fast_table.note_ready(epoch, reader, false);
            }
            // root_srv_slots AddressHash + borrowed Arc hit (zero atomic)
            let lookup = black_box(keys[i & 15]);
            if let Some(&(slot, ref shadow)) = fast_map.get(&lookup) {
                fast_acc = fast_acc
                    .wrapping_add(u64::from(slot))
                    .wrapping_add(shadow.as_deref().copied().unwrap_or(0));
            }
        }
        black_box(fast_acc);
        assert_eq!(base_acc, fast_acc);
        let fast_ns = t_fast.elapsed().as_nanos() as f64;

        println!(
            "Per-draw state ({DRAWS} draws): baseline(Vec+SipHash+Arc::clone+40B)={:.1} ns/draw | zero_alloc(Few+AddressHash+borrow+24B)={:.1} ns/draw | speedup={:.2}x",
            base_ns / DRAWS as f64,
            fast_ns / DRAWS as f64,
            base_ns / fast_ns
        );
    }
}

#[cfg(test)]
mod root_cbv_tests {
    use super::root_view_len;
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_COMPUTE_PIPELINE_STATE_DESC, D3D12_SHADER_BYTECODE, ID3D12PipelineState,
        ID3D12RootSignature,
    };
    use windows::core::s;
    use crate::memcalls::sys::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc,
        VirtualFree,
    };

    /// End-to-end D3D12 verification for `root_view_len` on root CBVs:
    /// - unaligned loose root CBVs (both inside a cell abutting an uncommitted
    ///   page and near a 4 MiB cell boundary, including `DARNER_WINDOW_REACH_KB=0`)
    ///   allocate no `shadow::LOOSE` window for their address, return a 256-byte
    ///   aligned scratch GPU VA, copy exact committed bytes, and zero-fill past
    ///   uncommitted boundaries;
    /// - small (`< 64 KiB`) registered `BUFFERS` entries still hit `BUFFERS`
    ///   for both aligned and unaligned offsets without touching `LOOSE`;
    /// - aligned loose root CBV near a 4 MiB cell boundary binds directly through
    ///   the shared `shadow::find(_, 0)` loose window with exact bytes.
    #[test]
    fn root_cbv_scratch_small_registered_and_aligned_loose_read_exact_bytes() {
        let _one = crate::watch::one_view_test();
        let Some(host) = crate::host::host() else {
            return; // no host GPU
        };

        // Reserve 12 MiB of exclusive virtual address space so `[cell0, cell0 + 8 MiB)`
        // contains two complete 4 MiB cells owned exclusively by this test (isolated
        // from any unrelated concurrent test's `LOOSE` allocations).
        let window = crate::shadow::TEST_WINDOW as usize;
        let reserve_len = 3 * window;
        const PAGE: usize = 4096;
        // SAFETY: reserving fresh virtual address space for synthetic testing.
        let base = unsafe { VirtualAlloc(std::ptr::null(), reserve_len, MEM_RESERVE, PAGE_NOACCESS) } as usize;
        assert_ne!(base, 0);
        let cell0 = (base + window - 1) & !(window - 1);
        let cell1 = cell0 + window;
        assert!(cell1 + window <= base + reserve_len);

        // Commit ONLY:
        // - the first 4 KiB page of `cell0` (`cell0 + PAGE` stays uncommitted)
        // - the last 4 KiB page of `cell0` right before the 4 MiB boundary (`cell1` stays uncommitted!)
        // - a 4 KiB page at `cell0 + 0x1_0000` for the small registered buffer test
        for page in [cell0, cell1 - PAGE, cell0 + 0x1_0000] {
            // SAFETY: each page lies inside our reserved 12 MiB region.
            let p = unsafe { VirtualAlloc(page as *mut _, PAGE, MEM_COMMIT, PAGE_READWRITE) } as usize;
            assert_eq!(p, page);
        }

        const UNALIGNED_OFF: usize = 0x10;
        let unaligned = cell0 + UNALIGNED_OFF;
        let near_end_unaligned = cell1 - PAGE + UNALIGNED_OFF;
        const COMMITTED_WORDS: usize = (PAGE - UNALIGNED_OFF) / 4; // 1020 u32s = 4080 B
        const READ_WORDS: usize = 1040; // 4160 B -> crosses 80 B into the uncommitted page
        let expected_word = |i: usize| -> u32 { 0x5a00_0001u32.wrapping_add((i as u32).wrapping_mul(0x0101_0003)) };
        let expected_near_end = |i: usize| -> u32 { 0x7c00_0001u32.wrapping_add((i as u32).wrapping_mul(0x0001_0007)) };
        // SAFETY: both pages are committed read-write memory of `PAGE` bytes.
        unsafe {
            let s0 = std::slice::from_raw_parts_mut(unaligned as *mut u32, COMMITTED_WORDS);
            for (i, slot) in s0.iter_mut().enumerate() {
                *slot = expected_word(i);
            }
            let s1 = std::slice::from_raw_parts_mut(near_end_unaligned as *mut u32, COMMITTED_WORDS);
            for (i, slot) in s1.iter_mut().enumerate() {
                *slot = expected_near_end(i);
            }
            let reg_words = std::slice::from_raw_parts_mut((cell0 + 0x1_0000) as *mut u32, PAGE / 4);
            for (i, slot) in reg_words.iter_mut().enumerate() {
                *slot = 0xa300_0000u32.wrapping_add(i as u32);
            }
        }

        // Compile a tiny compute shader that copies `dword_count` (<= 1040) u32s
        // from root CBV b0 into root UAV u0, bounding GPU loads strictly to the
        // bytes available in the bound CBV for each test case.
        const SHADER: &[u8] = br#"
#define RS "RootConstants(num32BitConstants=1, b1), CBV(b0), UAV(u0)"
cbuffer Params : register(b1) { uint dword_count; };
cbuffer Cb : register(b0) { uint4 cb_data[260]; };
RWStructuredBuffer<uint> out_buf : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void cs(uint3 tid : SV_DispatchThreadID) {
    uint i = tid.x;
    if (i < dword_count) {
        uint4 v = cb_data[i >> 2];
        uint lane = i & 3;
        out_buf[i] = lane == 0 ? v.x : (lane == 1 ? v.y : (lane == 2 ? v.z : v.w));
    }
}
"#;
        // SAFETY: compiles a valid CS_5_1 shader and creates its root signature and PSO on `host.device`.
        let (root_sig, pso) = unsafe {
            let mut blob: Option<ID3DBlob> = None;
            D3DCompile(
                SHADER.as_ptr().cast(),
                SHADER.len(),
                s!("root_cbv"),
                None,
                None,
                s!("cs"),
                s!("cs_5_1"),
                0,
                0,
                &mut blob,
                None,
            )
            .expect("compile compute shader");
            let cs = blob.unwrap();
            let cs_bytes = std::slice::from_raw_parts(cs.GetBufferPointer().cast::<u8>(), cs.GetBufferSize());
            let root_sig: ID3D12RootSignature = host.device.CreateRootSignature(0, cs_bytes).expect("root signature");
            let pso_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root_sig),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: cs.GetBufferPointer(),
                    BytecodeLength: cs.GetBufferSize(),
                },
                ..Default::default()
            };
            let pso: ID3D12PipelineState = host.device.CreateComputePipelineState(&pso_desc).expect("compute PSO");
            (root_sig, pso)
        };

        let run_readback = |list: &crate::host::HostList, cbv_gpu: u64, dword_count: usize| -> Vec<u32> {
            assert!(dword_count > 0 && dword_count <= READ_WORDS);
            let (out_buf, out_ptr) = host.shared_buffer((dword_count * 4) as u64).expect("shared UAV");
            // SAFETY: open command list, valid root signature/PSO, 256-byte aligned CBV VA, and UAV buffer.
            unsafe {
                list.list.SetComputeRootSignature(&root_sig);
                list.list.SetPipelineState(&pso);
                list.list.SetComputeRoot32BitConstant(0, dword_count as u32, 0);
                list.list.SetComputeRootConstantBufferView(1, cbv_gpu);
                list.list.SetComputeRootUnorderedAccessView(2, out_buf.GetGPUVirtualAddress());
                list.list.Dispatch(dword_count.div_ceil(64) as u32, 1, 1);
            }
            list.close();
            host.execute(&[list]);
            assert_eq!(host.log_messages(), None);
            // SAFETY: `out_ptr` is mapped for `dword_count * 4` bytes and GPU execution has finished.
            unsafe { std::slice::from_raw_parts(out_ptr.cast::<u32>(), dword_count).to_vec() }
        };

        let is_grow = crate::shadow::is_grow_for_test();

        // 1. Unaligned loose root CBV near an uncommitted 4 KiB page boundary:
        //    when `!grow()`, must allocate no LOOSE window covering `unaligned`,
        //    return aligned scratch GPU VA, and read exact bytes + zero tail.
        assert_eq!(crate::shadow::loose_covering(unaligned as u64), None);
        let list = host.new_list().expect("host list");
        let (gpu, refreshed) = root_view_len(&list, unaligned as u64, false).expect("unaligned loose root CBV");
        assert_eq!(refreshed, None, "unaligned loose root CBV must go through scratch");
        assert_eq!(gpu % 256, 0, "scratch root CBV GPU VA must be 256-byte aligned");
        if !is_grow {
            assert_eq!(
                crate::shadow::loose_covering(unaligned as u64),
                None,
                "unaligned loose root CBV must not allocate any LOOSE window"
            );
        }
        let avail1 = crate::shadow::expected_root_cbv_scratch_len(unaligned as u64);
        let words1 = READ_WORDS.min((avail1 / 4) as usize);
        let got = run_readback(&list, gpu, words1);
        for (i, &w) in got[..COMMITTED_WORDS].iter().enumerate() {
            assert_eq!(w, expected_word(i), "committed word mismatch at index {i}");
        }
        assert!(
            got[COMMITTED_WORDS..].iter().all(|&w| w == 0),
            "bytes past uncommitted page boundary must be zero-filled"
        );

        // 2. Unaligned loose root CBV near the 4 MiB cell boundary (`cell1 - 4096 + 0x10`):
        //    preserves exact pre-patch scratch length (4080 B under DARNER_WINDOW_REACH_KB=0,
        //    64 KiB under default 2 MiB reach), allocates no LOOSE window when `!grow()`,
        //    and bounds GPU loads strictly to the available bytes.
        if !is_grow {
            assert_eq!(crate::shadow::loose_covering(near_end_unaligned as u64), None);
        }
        let list_near = host.new_list().expect("host list near cell end");
        let (gpu_near, refreshed_near) =
            root_view_len(&list_near, near_end_unaligned as u64, false).expect("near-end unaligned loose root CBV");
        assert_eq!(refreshed_near, None);
        assert_eq!(gpu_near % 256, 0);
        if !is_grow {
            assert_eq!(crate::shadow::loose_covering(near_end_unaligned as u64), None);
        }
        let avail_near = crate::shadow::expected_root_cbv_scratch_len(near_end_unaligned as u64);
        let words_near = READ_WORDS.min((avail_near / 4) as usize);
        let got_near = run_readback(&list_near, gpu_near, words_near);
        for (i, &w) in got_near[..COMMITTED_WORDS].iter().enumerate() {
            assert_eq!(w, expected_near_end(i), "near-end committed word mismatch at index {i}");
        }
        assert!(
            got_near[COMMITTED_WORDS..].iter().all(|&w| w == 0),
            "bytes past uncommitted cell boundary must be zero-filled"
        );

        // 3. Small (< 64 KiB) registered title buffer: aligned and unaligned offsets
        //    must both hit BUFFERS (clamped to remaining length) without touching LOOSE.
        let reg_start = (cell0 + 0x1_0000) as u64;
        let reg_len = PAGE as u64;
        crate::shadow::register(0x2024_d001, reg_start, reg_len);

        let list2 = host.new_list().expect("host list 2");
        let (gpu_reg_aligned, len_reg_aligned) =
            root_view_len(&list2, reg_start, false).expect("aligned registered root CBV");
        assert_eq!(gpu_reg_aligned % 256, 0);
        assert_eq!(len_reg_aligned, Some(reg_len));
        if !is_grow {
            assert_eq!(crate::shadow::loose_covering(reg_start), None);
        }
        let got_reg = run_readback(&list2, gpu_reg_aligned, (reg_len / 4) as usize);
        assert_eq!(got_reg[0], 0xa300_0000);
        assert_eq!(got_reg[1023], 0xa300_0000 + 1023);

        let list3 = host.new_list().expect("host list 3");
        let (gpu_reg_unaligned, len_reg_unaligned) =
            root_view_len(&list3, reg_start + 0x20, false).expect("unaligned registered root CBV");
        assert_eq!(gpu_reg_unaligned % 256, 0);
        assert_eq!(len_reg_unaligned, None);
        if !is_grow {
            assert_eq!(crate::shadow::loose_covering(reg_start + 0x20), None);
        }
        let got_reg_unaligned = run_readback(&list3, gpu_reg_unaligned, ((reg_len - 0x20) / 4) as usize);
        assert_eq!(got_reg_unaligned[0], 0xa300_0000 + 8);
        assert_eq!(got_reg_unaligned[1015], 0xa300_0000 + 1023);

        crate::shadow::unregister(0x2024_d001, reg_start);

        // 4. Aligned loose root CBV starting 256 bytes before the 4 MiB cell boundary:
        //    binds directly through the shared `shadow::find(_, 0)` loose window,
        //    and bounds GPU loads strictly to the bytes left in that window
        //    (e.g. 64 dwords = 256 B under `DARNER_WINDOW_REACH_KB=0`).
        let aligned_loose = (cell1 - 256) as u64;
        let uav_shadow = crate::shadow::find(aligned_loose, 0).expect("shared loose window");
        let expected_aligned_len = uav_shadow.left(aligned_loose).min(crate::shadow::ROOT_CBV_LEN);
        let list4 = host.new_list().expect("host list 4");
        let (gpu_aligned_loose, len_aligned_loose) =
            root_view_len(&list4, aligned_loose, false).expect("aligned loose root CBV");
        assert_eq!(gpu_aligned_loose, uav_shadow.gpu(aligned_loose));
        assert_eq!(gpu_aligned_loose % 256, 0);
        assert_eq!(len_aligned_loose, Some(expected_aligned_len));
        let words_aligned = READ_WORDS.min((expected_aligned_len / 4) as usize);
        let got_aligned_loose = run_readback(&list4, gpu_aligned_loose, words_aligned);
        // `aligned_loose = cell1 - 256` starts at word index `(PAGE - 256 - UNALIGNED_OFF) / 4` of `s1`.
        let word_start = (PAGE - 256 - UNALIGNED_OFF) / 4;
        for i in 0..64 {
            assert_eq!(
                got_aligned_loose[i],
                expected_near_end(word_start + i),
                "aligned boundary CBV mismatch at word {i}"
            );
        }
        assert!(
            got_aligned_loose[64..].iter().all(|&w| w == 0),
            "bytes past uncommitted cell1 boundary must be zero-filled"
        );

        // Clean up the test's own LOOSE window(s) and free virtual memory.
        let (win_start, win_len) = uav_shadow.span();
        drop(uav_shadow);
        crate::shadow::remove_loose_for_test(win_start, win_len);
        if let Some((s, l)) = crate::shadow::loose_covering(unaligned as u64) {
            crate::shadow::remove_loose_for_test(s, l);
        }
        // SAFETY: `base` came from `VirtualAlloc` and all GPU work has completed.
        unsafe {
            VirtualFree(base as *mut _, 0, MEM_RELEASE);
        }
    }
}
