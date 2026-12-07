//! Descriptor tables the title says it filled (`DARNER_TABLEFILL=1`; off
//! unless set). Ported from the port source's `tablefill.rs` (*-gpu), the transient
//! half only.
//!
//! The title fills a transient table whole in one call
//! (`descriptor_table_fill`, `cctx_descriptor_table_fill_impl`: binding
//! block, layout, table) and binds it right after, on the same thread.
//! Nothing writes the table after the fill, and a table bound again with no
//! fill before it is the same table: the title forgets its cached tables at
//! every list begin and kick. The front end hooks both entries
//! (`darner_hle::tablefill`); each fill leaves a note for its thread
//! ([`filled`]) that the bind of that very address takes ([`tag`],
//! [`untag`]).
//!
//! What it buys: each table a list binds carries a version
//! ([`ListTables`]): new at a bind just filled, the same at a bind of the
//! same address with no fill. A draw whose table entries were all brought up
//! to date for the same version, by the same program's plan, with nothing
//! recorded in the host list since, skips them as a group
//! (`crate::draw`'s `tables`), where each entry would otherwise read its
//! record and look itself up again (`DARNER_TABLE_SAME`'s cache, which this
//! needs on). Tables nothing described (the persistent tables of the
//! title's global blocks, anything bound with no fill seen) go the way they
//! went before.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

/// The bind's slot word carries this bit when the bind's table was just
/// filled on the title's thread (the lists whose calls are only written
/// down, `crate::list::thin`, run the bind on a thread of ours).
const FILLED: u32 = 1 << 31;

/// Hooks placed: the switch was on and both fill entries matched.
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Whether the switch asks for it (`DARNER_TABLEFILL=1`).
pub fn wanted() -> bool {
    std::env::var_os("DARNER_TABLEFILL").is_some_and(|v| v == "1")
}

/// The front end placed the hooks of both fill functions.
pub fn placed() {
    ACTIVE.store(true, Relaxed);
}

/// Whether binds are described (the hooks are placed).
#[inline]
pub(crate) fn active() -> bool {
    ACTIVE.load(Relaxed)
}

thread_local! {
    /// The thread's last fill no bind has taken: the table's address (0:
    /// none).
    static NOTE: Cell<u64> = const { Cell::new(0) };
}

/// The title is filling the table at `table` whole (called at the fill's
/// entry, on the thread that fills; the bind follows the fill's return on
/// that thread). A fill with no bind after it leaves a note the next fill
/// replaces.
pub fn filled(table: u64) {
    FILLS.fetch_add(1, Relaxed);
    NOTE.set(table);
}

/// Whether the calling thread's last fill was of `table`; the note is taken.
fn take_note(table: u64) -> bool {
    let at = NOTE.get();
    at != 0 && at == table && {
        NOTE.set(0);
        true
    }
}

/// The slot word of a table bind made by the title now: [`FILLED`] set if
/// the table was just filled on this thread.
#[inline]
pub(crate) fn tag(slot: u32, table: u64) -> u32 {
    if active() && take_note(table) { slot | FILLED } else { slot }
}

/// The slot of a bind's slot word, and whether its table was just filled
/// (the tag, or a note of this thread's when the bind runs at the title's
/// call).
#[inline]
pub(crate) fn untag(slot: u32, table: u64) -> (u32, bool) {
    if slot & FILLED != 0 {
        (slot & !FILLED, true)
    } else {
        (slot, take_note(table))
    }
}

/// A group of a plan's direct table entries brought up to date: the plan,
/// the group, graphics or compute, the table's version, the title heap, the
/// depth target the draw only tests.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct GroupKey {
    pub plan: usize,
    pub group: usize,
    pub compute: bool,
    pub version: u64,
    pub heap: usize,
    pub depth: usize,
}

impl GroupKey {
    fn at(&self) -> usize {
        let h = (self.plan as u64 ^ (self.group as u64).rotate_left(29) ^ self.version.rotate_left(13))
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
        (h >> (64 - 6)) as usize
    }
}

/// What one title list knows of its tables' versions.
#[derive(Default)]
pub(crate) struct ListTables {
    /// Table address → version, for the binds of the list.
    at: std::collections::HashMap<u64, u64, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    /// The version bound at each root slot (0: nothing described), graphics
    /// and compute.
    slots: [Vec<u64>; 2],
    next: u64,
    /// Groups brought up to date: key, the host list's epoch after, whether
    /// an entry read the tested depth target. Direct-mapped, 64.
    done: Vec<(GroupKey, u64, bool)>,
    /// Counts not yet in the totals: filled binds, described rebinds, groups
    /// skipped, entries skipped.
    counts: [u64; 4],
}

impl ListTables {
    /// The list is reset: nothing it knew holds.
    pub(crate) fn reset(&mut self) {
        for (total, mine) in TOTALS.iter().zip(&mut self.counts) {
            if *mine != 0 {
                total.fetch_add(std::mem::take(mine), Relaxed);
            }
        }
        self.at.clear();
        self.slots[0].clear();
        self.slots[1].clear();
        self.done.clear();
        period_line();
    }

    /// The title bound the table at `table` at root `slot`.
    pub(crate) fn bound(&mut self, compute: bool, slot: u32, table: u64, filled: bool) {
        let version = if filled {
            self.next += 1;
            self.at.insert(table, self.next);
            self.counts[0] += 1;
            self.next
        } else {
            match self.at.get(&table) {
                Some(&v) => {
                    self.counts[1] += 1;
                    v
                }
                None => 0,
            }
        };
        let s = &mut self.slots[usize::from(compute)];
        let i = slot as usize;
        if s.len() <= i {
            if version == 0 {
                return;
            }
            s.resize(i + 1, 0);
        }
        s[i] = version;
    }

    /// The version of the table bound at root `slot` (0: not described).
    pub(crate) fn version(&self, compute: bool, slot: u8) -> u64 {
        self.slots[usize::from(compute)].get(usize::from(slot)).copied().unwrap_or(0)
    }

    /// Whether the group `key` was brought up to date at `epoch`, and if so
    /// whether it read the tested depth target.
    pub(crate) fn done(&self, key: &GroupKey, epoch: u64) -> Option<bool> {
        let (k, e, depth) = self.done.get(key.at())?;
        (k == key && *e == epoch && k.version != 0).then_some(*depth)
    }

    /// The group `key` is up to date at `epoch`.
    pub(crate) fn note_done(&mut self, key: GroupKey, epoch: u64, depth: bool) {
        if self.done.is_empty() {
            self.done.resize(64, (GroupKey::default(), u64::MAX, false));
        }
        let at = key.at();
        self.done[at] = (key, epoch, depth);
    }

    /// A group of `entries` direct entries was skipped.
    pub(crate) fn skipped(&mut self, entries: u64) {
        self.counts[2] += 1;
        self.counts[3] += entries;
    }
}

static FILLS: AtomicU64 = AtomicU64::new(0);
static TOTALS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static LAST_LINE: AtomicU64 = AtomicU64::new(0);

/// Every 600 frames: what was described and skipped since.
fn period_line() {
    let frame = crate::frame::current();
    let last = LAST_LINE.load(Relaxed);
    if frame < last + 600 || LAST_LINE.compare_exchange(last, frame, Relaxed, Relaxed).is_err() {
        return;
    }
    let frames = (frame - last).max(1) as f64;
    let fills = FILLS.swap(0, Relaxed) as f64 / frames;
    let [a, b, c, d] = std::array::from_fn(|i| TOTALS[i].swap(0, Relaxed) as f64 / frames);
    tracing::info!(
        "descriptor tables from the title's fills (DARNER_TABLEFILL) per frame: {fills:.0} fills, {a:.0} binds just \
         filled, {b:.0} rebinds of a filled table, {c:.0} groups of entries skipped ({d:.0} entries)"
    );
}

// ---------------------------------------------------------------------------
// Ported from the port source (*-gpu `tablefill.rs`): tables as the title describes
// them. A fill's layout is noted ([`filled_layout`], the port source's `filled`) and
// taken by the bind of that address ([`noted`]); the persistent tables of the
// title's global blocks are read from the title's table objects
// ([`persistent_tables`], [`unfilled`], [`entries`]) and their writes counted
// through `CopyDescriptorsSimple` ([`written`], [`writes`]). The counts
// ([`N`], [`add`]) report with the card's time ([`report`]) and in
// diagnostics builds ([`line`]).
//
// The port source's descriptor-table lists (`State::table_lists` in the port source's draw.rs) are
// the consumer; Darner's draw path keeps its own [`ListTables`] versions.
// ---------------------------------------------------------------------------

/// What describes a table bound by address.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Described {
    /// Nothing: not the table of the thread's last fill, not a persistent
    /// table.
    #[default]
    None,
    /// The table of a fill, with the layout the fill was given (title data,
    /// `rage_desc_table_layout`).
    Transient(u64),
    /// Persistent table `i` of the title's array.
    Persistent(u32),
}

/// An entry's class in a layout: its run of words (shader resource views,
/// unordered access views, constant buffer views), in the order the title
/// lays them out. An entry of [`entries`] is its index in the table with
/// the class at [`CLASS_SHIFT`].
pub(crate) const SRV: u32 = 0;
pub(crate) const UAV: u32 = 1;
pub(crate) const CBV: u32 = 2;
pub(crate) const CLASS_SHIFT: u32 = 16;
/// The entry's index in the table.
pub(crate) const INDEX: u32 = 0xFFFF;

thread_local! {
    /// The thread's last fill no bind has taken: the table's address and
    /// its layout (0: none). The port source's note, beside Darner's [`NOTE`].
    static LAYOUT_NOTE: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
}

/// The title has filled the table at `table` (its CPU address, which is the
/// address its bind passes: the layer's heaps have one address for the CPU
/// and the GPU) whole, as `layout` lays it out. Called by the front end's
/// detour of each fill function after the function returned, on the thread
/// that filled; a fill with no bind after it (a table of no slots on a
/// compute flush) leaves a note the next fill replaces.
///
/// The transient fill reads the shader resource views' words by the count
/// at +11 and the unordered access views' by +13; the persistent tables'
/// writer adds +10 and +12 to those runs. A transient layout with either
/// set would be read in the wrong words by the title's own fill: counted,
/// and the first said.
pub fn filled_layout(table: u64, layout: u64) {
    add(N::Fills, 1);
    if layout != 0 {
        // SAFETY: the layout the title's fill has just read, title data.
        let [a, b] = unsafe { [((layout + 10) as *const u8).read(), ((layout + 12) as *const u8).read()] };
        if a | b != 0 {
            add(N::OddLayouts, 1);
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                tracing::warn!(
                    layout = format_args!("{layout:#x}"),
                    "descriptor tables: a transient table's layout has bytes +10 or +12 set, which its fill does not read \
                     (said once; counted)"
                )
            });
        }
    }
    LAYOUT_NOTE.set((table, layout));
}

/// The layout of the calling thread's last fill, if it filled the table at
/// `table`, which the thread binds now: the note is taken. A table with a
/// note is a table just filled, whatever was bound at its address before.
pub(crate) fn noted(table: u64) -> Option<u64> {
    let (at, layout) = LAYOUT_NOTE.get();
    (at == table && layout != 0).then(|| {
        LAYOUT_NOTE.set((0, 0));
        layout
    })
}

/// What describes `table`, bound with no fill of the calling thread's
/// before it: the persistent table at that address, else nothing.
pub(crate) fn unfilled(table: u64) -> Described {
    persistent().and_then(|p| p.at(table)).map_or(Described::None, Described::Persistent)
}

/// The size in slots of the table `described` describes, with its entries
/// put into `out` (each its index in the table, its class at
/// [`CLASS_SHIFT`]), read from its layout now. None for no description or
/// no layout. An entry at or past the table's size is left out (said once).
pub(crate) fn entries(described: Described, out: &mut Vec<u32>) -> Option<u32> {
    let (layout, persistent) = match described {
        Described::None => return None,
        Described::Transient(layout) => (layout, false),
        Described::Persistent(i) => (*persistent()?.layouts.get(i as usize)?, true),
    };
    if layout == 0 {
        return None;
    }
    let byte = |at: u64| -> u32 {
        // SAFETY: a layout the title's fill or table object names, title
        // data that lives as long as the program or the object using it.
        u32::from(unsafe { ((layout + at) as *const u8).read() })
    };
    // SAFETY: as above, its slot count.
    let count = u32::from(unsafe { ((layout + 8) as *const u16).read_unaligned() });
    // The runs as the title's code that fills such a table reads them.
    let runs = if persistent {
        [(SRV, byte(10) + byte(11)), (UAV, byte(12) + byte(13)), (CBV, byte(15))]
    } else {
        [(SRV, byte(11)), (UAV, byte(13)), (CBV, byte(15))]
    };
    let mut at = layout + 24;
    out.reserve(runs.iter().map(|r| r.1 as usize).sum());
    for (class, n) in runs {
        for _ in 0..n {
            // SAFETY: as above, the layout's words.
            let word = unsafe { (at as *const u32).read_unaligned() };
            at += 4;
            let k = word >> 16 & 0x3FF;
            if k >= count {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| {
                    tracing::warn!(
                        layout = format_args!("{layout:#x}"),
                        k,
                        count,
                        "descriptor tables: a layout names an entry past the table's size; left out (said once)"
                    )
                });
                continue;
            }
            out.push(k | class << CLASS_SHIFT);
        }
    }
    Some(count)
}

/// The front end's place of the title's array of persistent table objects
/// ([`persistent_tables`]): the array's address, its count, the address of
/// the byte that says they are made, and in an object the offsets of the
/// layout pointer and of the table's address.
static OBJECTS: [AtomicUsize; 5] = [const { AtomicUsize::new(0) }; 5];

/// Where the title keeps its persistent tables: `count` pointers from
/// `array` to table objects, each with its layout pointer at `layout_at`
/// (the low two bits the table's root index) and its table's address at
/// `table_at`; an object is null for a block that has no layout. The title
/// makes them all in one call at its init and then sets the byte at `made`:
/// the array is read once that byte is set. Called by the front end before
/// the title runs.
pub fn persistent_tables(array: usize, count: usize, made: usize, layout_at: usize, table_at: usize) {
    for (slot, value) in OBJECTS.iter().zip([array, count, made, layout_at, table_at]) {
        slot.store(value, Relaxed);
    }
}

/// One persistent table.
struct Table {
    start: u64,
    end: u64,
    index: u32,
}

/// The persistent tables, by address, and by its index in the title's
/// array each one's layout (0: no table there) and count of writes.
struct Persistent {
    tables: Vec<Table>,
    layouts: Box<[u64]>,
    writes: Box<[AtomicU64]>,
    /// The first table's start and the last one's end.
    low: u64,
    high: u64,
}

impl Persistent {
    /// The index of the table that begins at `table`.
    fn at(&self, table: u64) -> Option<u32> {
        let i = self.tables.partition_point(|t| t.start < table);
        self.tables.get(i).filter(|t| t.start == table).map(|t| t.index)
    }
}

static PERSISTENT: OnceLock<Persistent> = OnceLock::new();

/// The persistent tables, read from the title's array once the title has
/// made its objects; none before (or without the front end's place of it).
fn persistent() -> Option<&'static Persistent> {
    if let Some(p) = PERSISTENT.get() {
        return Some(p);
    }
    let [array, count, made, layout_at, table_at] = OBJECTS.each_ref().map(|a| a.load(Relaxed));
    // SAFETY: a byte of the title's image, which the front end placed.
    if array == 0 || count == 0 || made == 0 || unsafe { (made as *const u8).read_volatile() } == 0 {
        return None;
    }
    let mut tables = Vec::with_capacity(count);
    let mut layouts = vec![0u64; count].into_boxed_slice();
    for i in 0..count {
        // SAFETY: the title's array of `count` pointers, in its image.
        let object = unsafe { ((array + 8 * i) as *const usize).read_volatile() };
        if object == 0 {
            continue;
        }
        // SAFETY: a table object the title made, which lives until its
        // shutdown.
        let (layout, start) = unsafe {
            (((object + layout_at) as *const u64).read() & !3, ((object + table_at) as *const u64).read())
        };
        if layout == 0 || start == 0 {
            continue;
        }
        // SAFETY: the object's layout, title data.
        let slots = u64::from(unsafe { ((layout + 8) as *const u16).read_unaligned() });
        layouts[i] = layout;
        tables.push(Table { start, end: start + 32 * slots, index: i as u32 });
    }
    tables.sort_by_key(|t| t.start);
    let (low, high) = (tables.first().map_or(0, |t| t.start), tables.iter().map(|t| t.end).max().unwrap_or(0));
    let writes = (0..count).map(|_| AtomicU64::new(0)).collect();
    let p = PERSISTENT.get_or_init(|| Persistent { tables, layouts, writes, low, high });
    tracing::debug!(
        tables = p.tables.len(),
        "descriptor tables: the persistent ones read from the title's table objects, {:#x} to {:#x}",
        p.low,
        p.high
    );
    Some(p)
}

/// The count of writes into persistent table `i` so far.
pub(crate) fn writes(i: u32) -> u64 {
    PERSISTENT.get().and_then(|p| p.writes.get(i as usize)).map_or(0, |w| w.load(Relaxed))
}

/// The device wrote the view descriptors `[dst, dst + len)` (bytes): each
/// persistent table it meets has its count of writes moved.
pub(crate) fn written(dst: u64, len: u64) {
    let Some(p) = PERSISTENT.get() else {
        return;
    };
    let end = dst + len;
    if end <= p.low || dst >= p.high {
        return;
    }
    // Tables are disjoint: from the last that begins at or before `dst`.
    let from = p.tables.partition_point(|t| t.start <= dst).saturating_sub(1);
    for t in p.tables[from..].iter().take_while(|t| t.start < end) {
        if t.end > dst {
            p.writes[t.index as usize].fetch_add(1, Relaxed);
        }
    }
}

/// What is counted of tables' lists, since the start.
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum N {
    /// Fills noted ([`filled_layout`]).
    Fills,
    /// Lists built, of transient and of persistent tables, and the entries
    /// in them.
    BuiltTransient,
    BuiltPersistent,
    Entries,
    /// Of those entries, the ones named by their bytes' place in the heap
    /// view (`crate::draw`'s `bytes_word`); and the views made of such
    /// bytes at a bind, for a stage whose program takes the entry's word as
    /// a slot alone, and those of them for a program that takes every entry
    /// of the table so (a replacement shader, a table reached at a place
    /// the code computes).
    Bytes,
    ByteViews,
    ByteViewsEvery,
    /// Binds that found their table's list standing with nothing owed by
    /// the entries their stage reads, and of them those with no entry of
    /// the list owed (no entry read).
    Found,
    Skipped,
    /// Binds that made entries their stage reads readable, and those
    /// entries.
    Worked,
    WorkedEntries,
    /// Standing lists whose entries were taken again (a record's staged
    /// slot may have moved), whose entries' work became owed again (the
    /// host list's bits of buffer views or of texture views emptied), and
    /// whose entries of buffer objects' copies' work did (a write lock on
    /// an object opened).
    Retaken,
    Emptied,
    Opened,
    /// Lists copied forward into the scratch chunk a bind reads.
    Copied,
    /// Transient lists built from the list of the fill before at their
    /// root slot (`crate::draw`'s `State::stand`): those lists, the entries
    /// they carried from it, and the lists that kept its place (no word
    /// changed).
    Carries,
    Carried,
    CarriesInPlace,
    /// Diagnostics builds' check: carried entries
    /// whose word was found again as a build finds it, and those found
    /// another.
    #[cfg(feature = "diagnostics")]
    CarryCompared,
    #[cfg(feature = "diagnostics")]
    CarryDifferent,
    /// Of the carried words a build finds another for, not counted
    /// different: a slot of a set of views of per-frame memory that ended
    /// (the list's word shows the same view until the list ends).
    #[cfg(feature = "diagnostics")]
    CarrySetEnded,
    /// Root arguments at a bind (`crate::draw`'s `Sent`): tables, views and
    /// blocks of constants sent to the host list, and those not sent as the
    /// list had them.
    RootTables,
    RootTablesSame,
    RootViews,
    RootViewsSame,
    RootConstants,
    RootConstantsSame,
    /// Draws and dispatches dropped for a table nothing described.
    Dropped,
    /// Fills whose layout has +10 or +12 set.
    OddLayouts,
}

const COUNTS: usize = N::OddLayouts as usize + 1;

static TOTAL: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

/// A thread's counts not yet in [`TOTAL`], and how many were added since
/// they last went there.
struct Local {
    counts: [Cell<u64>; COUNTS],
    adds: Cell<u32>,
}

thread_local! {
    static LOCAL: Local = const { Local { counts: [const { Cell::new(0) }; COUNTS], adds: Cell::new(0) } };
}

/// A thread's counts go to the total after this many additions.
const TOGETHER: u32 = 256;

/// Counts `by` of `n`. The recording threads count at every bind of every
/// table, so each counts for itself and adds to the total [`TOGETHER`] at a
/// time (a report is short of what its threads still hold: under that many
/// additions each); and only where a report is printed (a diagnostics
/// build, or with the card's time). What is rare and says a premise is
/// wrong is counted at once, always.
pub(crate) fn add(n: N, by: u64) {
    if matches!(n, N::Dropped | N::OddLayouts) {
        TOTAL[n as usize].fetch_add(by, Relaxed);
        return;
    }
    if !(cfg!(feature = "diagnostics") || crate::cardzones::times()) {
        return;
    }
    LOCAL.with(|l| {
        let c = &l.counts[n as usize];
        c.set(c.get() + by);
        l.adds.set(l.adds.get() + 1);
        if l.adds.get() == TOGETHER {
            l.adds.set(0);
            for (total, mine) in TOTAL.iter().zip(&l.counts) {
                match mine.replace(0) {
                    0 => {}
                    v => {
                        total.fetch_add(v, Relaxed);
                    }
                }
            }
        }
    });
}

/// The counts since the last call with `seen`, per frame.
fn since(seen: &Mutex<[u64; COUNTS]>, frames: f64) -> [f64; COUNTS] {
    let mut seen = seen.lock().unwrap_or_else(|e| e.into_inner());
    std::array::from_fn(|i| {
        let now = TOTAL[i].load(Relaxed);
        let n = now.wrapping_sub(seen[i]);
        seen[i] = now;
        n as f64 / frames
    })
}

/// The counts as a report's text.
fn text(v: &[f64; COUNTS]) -> String {
    let at = |n: N| v[n as usize];
    format!(
        "{:.0} fills noted; lists built {:.0} of transient tables, {:.0} of persistent ones ({:.0} entries, {:.0} of \
         them views named by their bytes' place in the heap view; {:.1} views made of such bytes for a stage whose program \
         takes the entry as a slot alone, {:.1} of them for a program that takes every entry of the table so); binds of a standing list: {:.0} with nothing owed by the entries their stage reads ({:.0} of them with no entry of the \
         list owed: none read), {:.0} that made {:.0} entries readable; {:.0} standing lists taken again (a staged slot \
         may have moved), {:.0} with their entries' work owed again (bits emptied), {:.0} with their buffer objects' \
         entries' work owed again (a write lock on an object opened); {:.1} lists copied forward into a bind's scratch \
         chunk; {:.1} draws or dispatches dropped for a table nothing described; {:.1} fills whose layout has +10 or +12 \
         set; {:.0} transient lists built from the list of the fill before at their root slot, {:.0} entries carried \
         from it, {:.0} of those lists in its place (no word changed); root arguments at a bind, sent and not sent as \
         the host list had them: tables {:.0} and {:.0}, views {:.0} and {:.0}, blocks of constants {:.0} and {:.0}{}",
        at(N::Fills),
        at(N::BuiltTransient),
        at(N::BuiltPersistent),
        at(N::Entries),
        at(N::Bytes),
        at(N::ByteViews),
        at(N::ByteViewsEvery),
        at(N::Found),
        at(N::Skipped),
        at(N::Worked),
        at(N::WorkedEntries),
        at(N::Retaken),
        at(N::Emptied),
        at(N::Opened),
        at(N::Copied),
        at(N::Dropped),
        at(N::OddLayouts),
        at(N::Carries),
        at(N::Carried),
        at(N::CarriesInPlace),
        at(N::RootTables),
        at(N::RootTablesSame),
        at(N::RootViews),
        at(N::RootViewsSame),
        at(N::RootConstants),
        at(N::RootConstantsSame),
        carry_check_text(v),
    )
}

/// The check's counts, for [`text`].
fn carry_check_text(_v: &[f64; COUNTS]) -> String {
    #[cfg(feature = "diagnostics")]
    return format!(
        "; check: {:.0} carried words compared with the word a build finds, {:.3} different, {:.3} more a slot of \
         an ended set of views of per-frame memory",
        _v[N::CarryCompared as usize],
        _v[N::CarryDifferent as usize],
        _v[N::CarrySetEnded as usize],
    );
    #[cfg(not(feature = "diagnostics"))]
    String::new()
}

/// The diagnostics report's line (`crate::descriptor::host::drawstat`).
#[cfg(feature = "diagnostics")]
pub(crate) fn line(frames: f64) {
    static SEEN: Mutex<[u64; COUNTS]> = Mutex::new([0; COUNTS]);
    tracing::debug!("  descriptor tables from the title's fills per frame: {}", text(&since(&SEEN, frames)));
}

/// Behind the report of the card's time (`DARNER_CARD_TIMES`): the counts
/// since the last report, `frames` being the frames of that time.
pub(crate) fn report(frames: f64) {
    static SEEN: Mutex<[u64; COUNTS]> = Mutex::new([0; COUNTS]);
    tracing::info!(
        "descriptor tables from the title's fills (DARNER_CARD_TIMES), per frame over {frames:.0} frames: {}",
        text(&since(&SEEN, frames))
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fill_tags_its_own_bind_only() {
        ACTIVE.store(true, Relaxed);
        filled(0x1000);
        assert_eq!(tag(3, 0x2000), 3);
        assert_eq!(tag(3, 0x1000), 3 | FILLED);
        // Taken: a second bind is not just filled.
        assert_eq!(tag(3, 0x1000), 3);
        assert_eq!(untag(3 | FILLED, 0x1000), (3, true));
        filled(0x3000);
        assert_eq!(untag(4, 0x3000), (4, true));
        assert_eq!(untag(4, 0x3000), (4, false));
    }

    #[test]
    fn versions_follow_fills_and_rebinds() {
        let mut t = ListTables::default();
        t.bound(false, 2, 0x1000, false);
        assert_eq!(t.version(false, 2), 0);
        t.bound(false, 2, 0x1000, true);
        let v = t.version(false, 2);
        assert_ne!(v, 0);
        t.bound(true, 1, 0x1000, false);
        assert_eq!(t.version(true, 1), v);
        t.bound(false, 2, 0x1000, true);
        assert_ne!(t.version(false, 2), v);
        let key = GroupKey { plan: 1, group: 0, compute: false, version: t.version(false, 2), heap: 9, depth: 0 };
        assert_eq!(t.done(&key, 5), None);
        t.note_done(key, 5, true);
        assert_eq!(t.done(&key, 5), Some(true));
        assert_eq!(t.done(&key, 6), None);
        t.reset();
        assert_eq!(t.version(false, 2), 0);
        assert_eq!(t.done(&key, 5), None);
    }
}
