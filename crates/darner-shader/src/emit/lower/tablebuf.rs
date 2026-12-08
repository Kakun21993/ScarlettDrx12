//! Table buffers ([`crate::emit::shader::table_buffers`], the host's
//! `DARNER_TABLE_BUFFERS=shader`): a buffer shader view read through a
//! descriptor table at an entry the code names (a constant offset from the
//! table) is resolved at program entry from the host's card tables of the
//! title's views (`docs/table-buffers.md`), and each load through it reads the
//! piece view that holds its bytes when they say so; else the host's view at
//! the table's slot, as without the setting.
//!
//! Written against the layout `"tbr2"` (a 96-byte entry rows header with four
//! ReBAR pool places; piece views and pool views, 115 fixed host slots).
//!
//! At entry, once per table parameter: its title index (a user-data dword the
//! host computes, [`USER_TABLE_INDEX`]; `u32::MAX` not known) and the entry
//! rows' header words 2-23 (the pieces' first address, the heap twin's start
//! and length, the pools' places). Once per parameter and entry `k`: the
//! record of entry `k` read from the heap twin (bounds-checked against the
//! header), then its entry row (kind entry: DIRECT and of the record's
//! generation; its view slot a piece's, a pool's or the heap twin's, 112) or
//! its shape row (kind placed: DIRECT, and the address in a pool by
//! arithmetic first, else in the heap twin, else in the pieces' first 64
//! slots): view slot,
//! first byte, length, stride, form. Three loads,
//! each on the one before (header, record, row); all uniform. Anything not
//! known reads the null slot `N`, which gives zeros, never a fixed slot.
//!
//! Per load: a uniform branch. Resolved: one bounds compare against the
//! length and one raw load from the piece view (out of bounds reads zero,
//! as D3D12's do). Else today's load through the host's view.
//!
//! Typed views, unordered access, narrow loads and entries the code computes
//! keep the host path (counted in [`TableBufferSites`]).

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use super::{Attr, Bin, Cast, Lower, RootType, Site, Source, Tag, Term, V, pred};
use crate::emit::bitcode::Module;
use crate::emit::shader::{TABLE_BUFFER_SLOTS, USER_TABLE_INDEX, VIEW_START_OUTSIDE, table_buffers_null};
use crate::native::{ResourceType, UsedResource};

/// A view record's tag (`darner-gpu`'s `descriptor::VIEW_TAG`).
const VIEW_TAG: u32 = u32::from_le_bytes(*b"vVIE");
/// Rows of the entry rows buffer (an index past them has none), and the
/// bytes of its header ("tbr2").
const ENTRY_ROWS: u32 = 1 << 21;
const HEADER: u32 = 96;
/// Slots of the pieces' range with a piece view (view slots 0-63, host slot
/// `N - 67 + s`); pool views after them (view slots 64-111, host slot
/// `N - 115 + v - 64`), of [`POOLS`] pool places; the heap twin's view
/// (view slot 112, host slot `N - 3`, as the records' twin).
const PIECE_VIEWS: u32 = 64;
const TWIN: u32 = 112;
const POOLS: usize = 4;
/// Bytes of a pool's window, and the most one view reaches.
const WINDOW: u32 = 1 << 28;
const VIEW_MOST: u32 = 1 << 29;
/// Bits of a row's generation (below its mode).
const GENERATION: u32 = (1 << 30) - 1;
/// Format codes of a row: raw and structured; anything else is typed.
const FORMAT_RAW: u32 = 0;
const FORMAT_STRUCTURED: u32 = 0xfff;

/// A program's buffer accesses, by how they went with table buffers on (all
/// zero with them off).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TableBufferSites {
    /// Loads through a table at an entry the code names: resolved at entry,
    /// read from a piece view when the tables say so.
    pub resolved: u32,
    /// Left on the host path: through a table at an entry the code computes
    /// (per lane, or chosen at run time).
    pub lane_index: u32,
    /// A typed view (a format conversion).
    pub typed: u32,
    /// Unordered access: a store, an atomic, or a load through a UAV.
    pub unordered: u32,
    /// Not through a descriptor table (root views, views picked from the
    /// heap, descriptors built in the code).
    pub not_table: u32,
    /// Anything else: byte and 16-bit loads, constant buffers, a structured
    /// buffer of a stride the program does not tell, an entry not on 32 bytes.
    pub other: u32,
}

thread_local! {
    static LAST: Cell<TableBufferSites> = const { Cell::new(TableBufferSites {
        resolved: 0, lane_index: 0, typed: 0, unordered: 0, not_table: 0, other: 0,
    }) };
}

/// Every program's [`TableBufferSites`] since the start, field by field.
static TOTALS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

impl TableBufferSites {
    fn fields(self) -> [u32; 6] {
        [self.resolved, self.lane_index, self.typed, self.unordered, self.not_table, self.other]
    }
}

/// The sites of the program lowered last on this thread.
pub fn last_table_buffer_sites() -> TableBufferSites {
    LAST.get()
}

/// The sites of every program lowered since the start, in the order of
/// [`TableBufferSites`]' fields.
pub fn table_buffer_totals() -> [u64; 6] {
    TOTALS.each_ref().map(|n| n.load(Relaxed))
}

/// Notes a lowered program's sites.
pub(super) fn note(sites: TableBufferSites) {
    LAST.set(sites);
    if sites != TableBufferSites::default() {
        for (total, n) in TOTALS.iter().zip(sites.fields()) {
            total.fetch_add(u64::from(n), Relaxed);
        }
    }
}

/// How one table's entries are read, as lowering goes ([`super::super::TableReads`]):
/// the entries read resolved, those read through the host's view, and
/// whether one is read at an entry the code computes.
#[derive(Default)]
pub(super) struct Reads {
    resolved: BTreeSet<u32>,
    host: BTreeSet<u32>,
    computed: bool,
}

/// What a table parameter's records are read against (at entry).
#[derive(Clone, Copy)]
pub(super) struct Head {
    /// The title index of the table's first record (`u32::MAX`: not known).
    index: V,
    /// The entry rows' header words 2 to 6: the pieces' first address (low,
    /// high), the twin's start (low, high) and its bytes.
    words: [V; 5],
    /// Per pool place: its first title address (low, high), its bytes (0:
    /// none) and its first view slot (header words 8 + 4p to 11 + 4p).
    pools: [[V; 4]; POOLS],
}

/// What an entry of a table resolves to (at entry).
#[derive(Clone, Copy)]
pub(super) struct Direct {
    /// Whether it reads a piece view.
    direct: V,
    /// Whether the view is structured, and its bytes per element.
    structured: V,
    stride: V,
    /// The piece view's host slot, the view's first byte in it, its bytes.
    slot: V,
    base: V,
    len: V,
}

/// `a - b` of two 64-bit values as (low, high) halves, in block `e`.
fn sub64(m: &mut Module, e: usize, (a, a_high): (V, V), (b, b_high): (V, V)) -> (V, V) {
    let (zero, one) = (m.i32(0), m.i32(1));
    let low = m.bin(e, Bin::Sub, a, b);
    let borrow = m.cmp(e, pred::IULT, a, b);
    let borrow = m.select(e, borrow, one, zero);
    let high = m.bin(e, Bin::Sub, a_high, b_high);
    (low, m.bin(e, Bin::Sub, high, borrow))
}

impl Lower<'_> {
    /// For a buffer access through `src`: what the card tables resolve it to
    /// when it is a load that can be read from them (and its count in the
    /// program's sites); `None` without the setting, and for anything else.
    /// `typed`, `written`, `narrow`: a typed, unordered or byte or 16-bit
    /// access; `odd_index`: an element index left that is no byte.
    pub(super) fn table_buffer_site(
        &mut self,
        src: &Source,
        used: Option<&UsedResource>,
        typed: bool,
        written: bool,
        narrow: bool,
        odd_index: bool,
    ) -> Option<Direct> {
        let null = table_buffers_null()?;
        let table = |l: &Self, leaf: &Source| {
            let (Source::Loaded { load, .. } | Source::Fetched { load, .. }) = leaf else {
                return false;
            };
            l.scalar
                .get(load)
                .and_then(|a| l.x.native.layout.get(a.param))
                .is_some_and(|p| p.root == RootType::Table)
        };
        let Source::Loaded { load, first } = *src else {
            if src.leaves().iter().any(|leaf| table(self, leaf)) {
                self.table_sites.lane_index += 1;
            } else {
                self.table_sites.not_table += 1;
            }
            return None;
        };
        if !table(self, src) {
            self.table_sites.not_table += 1;
            return None;
        }
        let a = self.scalar[&load];
        let slot = self.x.native.layout[a.param].slot;
        let own = self.own_lane.loads.contains(&load);
        let sites = &mut self.table_sites;
        if a.dynamic.is_some() || a.dynamic2.is_some() || self.x.res.waterfall.loads.contains(&load) || own {
            sites.lane_index += 1;
            return None;
        }
        if typed {
            sites.typed += 1;
            return None;
        }
        if written || used.is_some_and(|u| u.kind == ResourceType::Uav) {
            sites.unordered += 1;
            return None;
        }
        let byte = a.offset.wrapping_add(4 * u32::from(first));
        let k = byte / 32;
        if narrow || odd_index || used.is_some_and(|u| u.kind == ResourceType::Cbv) || byte % 32 != 0 || k >= 1 << 16 {
            sites.other += 1;
            return None;
        }
        sites.resolved += 1;
        self.table_reads.entry(slot).or_default().resolved.insert(k);
        Some(self.table_entry_resolved(a.param, slot, k, null))
    }

    /// With table buffers on: a host view of the table of parameter `param`
    /// is read at entry `k` (`None`: at an entry the code computes), unless
    /// it is the fallback of a resolved load ([`Self::table_buffer_load`]).
    /// Parameters other than tables are not noted.
    pub(super) fn note_table_host_read(&mut self, param: usize, k: Option<u32>) {
        if self.table_fallback || table_buffers_null().is_none() {
            return;
        }
        let Some(p) = self.x.native.layout.get(param).filter(|p| p.root == RootType::Table) else {
            return;
        };
        let reads = self.table_reads.entry(p.slot).or_default();
        match k {
            Some(k) => {
                reads.host.insert(k);
            }
            None => reads.computed = true,
        }
    }

    /// The program's [`super::super::TableReads`] by slot: an entry also read
    /// through the host's view is not resolved only. The lifted ray queries'
    /// structures (`tlas_srvs`: root slot, table slot, dword) are found by
    /// the host from their table entries: kept on the host's path.
    pub(super) fn table_reads(&mut self, tlas_srvs: &[(u8, u8, u32)]) -> Vec<super::super::TableReads> {
        if table_buffers_null().is_none() {
            return Vec::new();
        }
        for &(_, slot, dword) in tlas_srvs {
            self.table_reads.entry(slot).or_default().host.insert(dword / 8);
        }
        std::mem::take(&mut self.table_reads)
            .into_iter()
            .map(|(slot, r)| super::super::TableReads {
                slot,
                resolved: r.resolved.difference(&r.host).copied().collect(),
                host: r.host.into_iter().collect(),
                computed: r.computed,
            })
            .collect()
    }

    /// The table parameter's [`Head`], made at entry once.
    fn table_head(&mut self, param: usize, slot: u8, null: u32) -> Head {
        if let Some(&head) = self.table_heads.get(&param) {
            return head;
        }
        let index = self.host_word(RootType::Other(USER_TABLE_INDEX), slot, 0);
        let e = self.s.entry;
        let unknown = self.s.m.i32(u32::MAX);
        let known = self.s.m.cmp(e, pred::NE, index, unknown);
        let (rows, none) = (self.s.m.i32(null - 2), self.s.m.i32(null));
        let rows = self.s.m.select(e, known, rows, none);
        let (eight, twenty_four) = (self.s.m.i32(8), self.s.m.i32(24));
        let [w2, w3, w4, w5] = self.entry_words(rows, eight, 4)[..] else { unreachable!() };
        let w6 = self.entry_words(rows, twenty_four, 1)[0];
        let pools = std::array::from_fn(|p| {
            let at = self.s.m.i32(32 + 16 * p as u32);
            let [base, high, bytes, first] = self.entry_words(rows, at, 4)[..] else { unreachable!() };
            [base, high, bytes, first]
        });
        let head = Head { index, words: [w2, w3, w4, w5, w6], pools };
        self.table_heads.insert(param, head);
        head
    }

    /// `n` dwords (at most 4) at byte `byte` of the raw view at host slot
    /// `slot`, read at entry.
    fn entry_words(&mut self, slot: V, byte: V, n: u32) -> Vec<V> {
        let e = self.s.entry;
        let h = self.s.heap_handle_at(e, slot, false, false, (11, 0), false);
        let (u, mask, align) = (self.s.m.undef(self.s.t.i32), self.s.m.i8((1u8 << n) - 1), self.s.m.i32(4));
        let r = self.s.op(e, "rawBufferLoad.f32", Attr::ReadOnly, self.s.t.res_ret, 139, &[h, byte, u, mask, align]);
        // (The host writes the rows between submissions; shaders do not.)
        self.s.m.tag(r, Tag::ViewMetadata);
        (0..n)
            .map(|k| {
                let f = self.s.m.extract(e, r, k);
                self.s.m.cast(e, Cast::Bitcast, f, self.s.t.i32)
            })
            .collect()
    }

    /// What entry `k` of the table of parameter `param` (root parameter
    /// `slot`) resolves to, made at entry once.
    fn table_entry_resolved(&mut self, param: usize, slot: u8, k: u32, null: u32) -> Direct {
        if let Some(&d) = self.table_direct.get(&(param, k)) {
            return d;
        }
        let head = self.table_head(param, slot, null);
        let [w2, w3, w4, w5, w6] = head.words;
        let e = self.s.entry;
        let m = &mut self.s.m;
        let (zero, one) = (m.i32(0), m.i32(1));
        // The record: its title address, and where it lies in the twin.
        let kv = m.i32(k);
        let record = m.bin(e, Bin::Add, head.index, kv);
        let below = m.i32((1 << 27) - k);
        let known = m.cmp(e, pred::IULT, head.index, below);
        let five = m.i32(5);
        let address = m.bin(e, Bin::Shl, record, five);
        let at = m.bin(e, Bin::Sub, address, w4);
        let low = m.cmp(e, pred::EQ, w5, zero);
        let inside = m.cmp(e, pred::IULT, at, w6);
        let in_twin = m.bin(e, Bin::And, known, low);
        let in_twin = m.bin(e, Bin::And, in_twin, inside);
        let (twin, none) = (m.i32(null - 3), m.i32(null));
        let twin = m.select(e, in_twin, twin, none);
        let at = m.select(e, in_twin, at, zero);
        let [tag, r1, r2] = self.entry_words(twin, at, 3)[..] else { unreachable!() };
        // Its kind: an entry of the table of views, or a view of placed memory.
        let m = &mut self.s.m;
        let tag_k = m.i32(VIEW_TAG);
        let view = m.cmp(e, pred::EQ, tag, tag_k);
        let view = m.bin(e, Bin::And, in_twin, view);
        let thirty = m.i32(30);
        let kind = m.bin(e, Bin::LShr, r2, thirty);
        let is_entry = m.cmp(e, pred::EQ, kind, zero);
        let rows_k = m.i32(ENTRY_ROWS);
        let has_row = m.cmp(e, pred::IULT, r1, rows_k);
        let is_entry = m.bin(e, Bin::And, is_entry, has_row);
        let is_entry = m.bin(e, Bin::And, view, is_entry);
        let two = m.i32(2);
        let is_placed = m.cmp(e, pred::EQ, kind, two);
        let is_placed = m.bin(e, Bin::And, view, is_placed);
        // Its row: entry row `r1`, or the row of the placed record's shape.
        let (eight, shapes, four, header) = (m.i32(8), m.i32((1 << 22) - 1), m.i32(4), m.i32(HEADER));
        let shape = m.bin(e, Bin::LShr, r2, eight);
        let shape = m.bin(e, Bin::And, shape, shapes);
        let shape_byte = m.bin(e, Bin::Shl, shape, four);
        let entry_byte = m.bin(e, Bin::Shl, r1, four);
        let entry_byte = m.bin(e, Bin::Add, entry_byte, header);
        let (entry_rows, shape_rows) = (m.i32(null - 2), m.i32(null - 1));
        let rows = m.select(e, is_placed, shape_rows, none);
        let rows = m.select(e, is_entry, entry_rows, rows);
        let row_byte = m.select(e, is_entry, entry_byte, shape_byte);
        let [q0, q1, q2, q3] = self.entry_words(rows, row_byte, 4)[..] else { unreachable!() };
        let m = &mut self.s.m;
        let mode = m.bin(e, Bin::LShr, q0, thirty);
        let direct = m.cmp(e, pred::EQ, mode, one);
        let generations = m.i32(GENERATION);
        let row_generation = m.bin(e, Bin::And, q0, generations);
        let generation = m.bin(e, Bin::And, r2, generations);
        let same = m.cmp(e, pred::EQ, row_generation, generation);
        let twenty = m.i32(20);
        let format = m.bin(e, Bin::LShr, q1, twenty);
        let (raw_k, structured_k) = (m.i32(FORMAT_RAW), m.i32(FORMAT_STRUCTURED));
        let structured = m.cmp(e, pred::EQ, format, structured_k);
        let raw = m.cmp(e, pred::EQ, format, raw_k);
        let form = m.bin(e, Bin::Or, raw, structured);
        let strides = m.i32(0xfff);
        let stride = m.bin(e, Bin::LShr, q1, eight);
        let stride = m.bin(e, Bin::And, stride, strides);
        // A placed record: `t`, its address (bits 0-39 of the payload) plus
        // the row's bytes, in 64-bit halves; less the pieces' first address.
        let bytes = m.i32(0xff);
        let high = m.bin(e, Bin::And, r2, bytes);
        let t = m.bin(e, Bin::Add, r1, q2);
        let carry = m.cmp(e, pred::IULT, t, r1);
        let carry = m.select(e, carry, one, zero);
        let t_high = m.bin(e, Bin::Add, high, carry);
        let (low, high) = sub64(m, e, (t, t_high), (w2, w3));
        let base = m.bin(e, Bin::Or, w2, w3);
        let has_base = m.cmp(e, pred::NE, base, zero);
        let near = m.cmp(e, pred::IULT, high, four);
        let mut placed = m.bin(e, Bin::And, has_base, near);
        let (twenty_eight, within) = (m.i32(28), m.i32(WINDOW - 1));
        let placed_slot = m.bin(e, Bin::Shl, high, four);
        let upper = m.bin(e, Bin::LShr, low, twenty_eight);
        let mut placed_slot = m.bin(e, Bin::Or, placed_slot, upper);
        let mut placed_base = m.bin(e, Bin::And, low, within);
        // The heap twin before the pieces (the pools, below, before it): `t`
        // in `[w4, w4 + R)`, `R = min(w6, 2^29)` the bytes its view shows,
        // reads view slot `TWIN` at `t - w4` if `L` fits before `R`.
        let most = m.i32(VIEW_MOST);
        let short = m.cmp(e, pred::IULT, w6, most);
        let reach = m.select(e, short, w6, most);
        let d = m.bin(e, Bin::Sub, t, w4);
        let low_twin = m.cmp(e, pred::EQ, w5, zero);
        let low_t = m.cmp(e, pred::EQ, t_high, zero);
        let after = m.cmp(e, pred::IUGE, t, w4);
        let below = m.cmp(e, pred::IULT, d, reach);
        let in_twin = m.bin(e, Bin::And, low_twin, low_t);
        let in_twin = m.bin(e, Bin::And, in_twin, after);
        let in_twin = m.bin(e, Bin::And, in_twin, below);
        let room = m.bin(e, Bin::Sub, reach, d);
        let fits = m.cmp(e, pred::IULE, q3, room);
        let twin_slot = m.i32(TWIN);
        placed = m.select(e, in_twin, fits, placed);
        placed_slot = m.select(e, in_twin, twin_slot, placed_slot);
        placed_base = m.select(e, in_twin, d, placed_base);
        // The pools first, by arithmetic alone: `t` in pool `p` (`d = t - P`
        // below its bytes `B`) reads view `first_p + (d >> 28)` at
        // `d & (2^28 - 1)`, if `L` (the row's length) fits the pool and that
        // view; else the host path.
        for [pool_low, pool_high, pool_bytes, pool_first] in head.pools {
            let (d, d_high) = sub64(m, e, (t, t_high), (pool_low, pool_high));
            let same_high = m.cmp(e, pred::EQ, d_high, zero);
            let below = m.cmp(e, pred::IULT, d, pool_bytes);
            let in_pool = m.bin(e, Bin::And, same_high, below);
            let window = m.bin(e, Bin::LShr, d, twenty_eight);
            let offset = m.bin(e, Bin::And, d, within);
            let left = m.bin(e, Bin::Sub, pool_bytes, d);
            let fits = m.cmp(e, pred::IULE, q3, left);
            let start = m.bin(e, Bin::Shl, window, twenty_eight);
            let reach = m.bin(e, Bin::Sub, pool_bytes, start);
            let short = m.cmp(e, pred::IULT, reach, most);
            let reach = m.select(e, short, reach, most);
            let room = m.bin(e, Bin::Sub, reach, offset);
            let fits_view = m.cmp(e, pred::IULE, q3, room);
            let ok = m.bin(e, Bin::And, fits, fits_view);
            let view_slot = m.bin(e, Bin::Add, pool_first, window);
            placed = m.select(e, in_pool, ok, placed);
            placed_slot = m.select(e, in_pool, view_slot, placed_slot);
            placed_base = m.select(e, in_pool, offset, placed_base);
        }
        // Either kind's view slot, first byte, and whether it matches.
        let entry_slot = m.bin(e, Bin::And, q1, bytes);
        let view_slot = m.select(e, is_entry, entry_slot, placed_slot);
        let base = m.select(e, is_entry, q2, placed_base);
        let matches = m.select(e, is_entry, same, placed);
        let views = m.i32(TWIN);
        let viewed = m.cmp(e, pred::IULE, view_slot, views);
        let direct = m.bin(e, Bin::And, direct, form);
        let direct = m.bin(e, Bin::And, direct, matches);
        let direct = m.bin(e, Bin::And, direct, viewed);
        // Its host slot: a piece view `s` at `N - 67 + s`, a pool view
        // `64 + v` at `N - 115 + v`, the twin's (`TWIN`) at `N - 3`.
        let pieces = m.i32(PIECE_VIEWS);
        let piece = m.cmp(e, pred::IULT, view_slot, pieces);
        let (piece_first, pool_first) = (m.i32(null - 67), m.i32((null - TABLE_BUFFER_SLOTS).wrapping_sub(PIECE_VIEWS)));
        let first = m.select(e, piece, piece_first, pool_first);
        let slot = m.bin(e, Bin::Add, view_slot, first);
        let is_twin = m.cmp(e, pred::EQ, view_slot, views);
        let twin_host = m.i32(null - 3);
        let slot = m.select(e, is_twin, twin_host, slot);
        let d = Direct { direct, structured, stride, slot, base, len: q3 };
        self.table_direct.insert((param, k), d);
        d
    }

    /// A load of `count` dwords through `src` (at `site`) resolved to `d`:
    /// from the piece view when `d` says so (and, for an element of a
    /// structured buffer, `structured` the element and the offset before it,
    /// the view is structured: its own stride), else at `byte` of the host's
    /// view as without table buffers. `u`: the handle's UAV bits (none).
    pub(super) fn table_buffer_load(
        &mut self,
        site: Site,
        src: &Source,
        d: Direct,
        byte: V,
        structured: Option<(V, V)>,
        count: u32,
        u: u32,
    ) -> Result<Vec<V>, &'static str> {
        let head = self.cur;
        let take = match structured {
            Some(_) => self.s.m.bin(head, Bin::And, d.direct, d.structured),
            None => d.direct,
        };
        let (piece, host, join) = (self.s.m.new_block(), self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(head, Term::CondBr(take, piece, host));
        let (iu, mask, align) = (self.s.m.undef(self.s.t.i32), self.s.m.i8((1u8 << count) - 1), self.s.m.i32(4));
        // From the piece view: inside the view's bytes, or past every view.
        self.cur = piece;
        let at = match structured {
            Some((element, offset)) => {
                let at = self.s.m.bin(piece, Bin::Mul, element, d.stride);
                let at = self.s.m.bin(piece, Bin::Add, at, offset);
                if super::vmem_align4() { self.align4(at) } else { at }
            }
            None => byte,
        };
        let m = &mut self.s.m;
        let width = m.i32(4 * count);
        let long_enough = m.cmp(piece, pred::IUGE, d.len, width);
        let last = m.bin(piece, Bin::Sub, d.len, width);
        let inside = m.cmp(piece, pred::IULE, at, last);
        let valid = m.bin(piece, Bin::And, long_enough, inside);
        let shifted = m.bin(piece, Bin::Add, at, d.base);
        let outside = m.i32(VIEW_START_OUTSIDE);
        let at = m.select(piece, valid, shifted, outside);
        let h = self.s.heap_handle_at(piece, d.slot, false, false, (11 | u, 0), false);
        let r = self.s.op(piece, "rawBufferLoad.f32", Attr::ReadOnly, self.s.t.res_ret, 139, &[h, at, iu, mask, align]);
        let from_piece = self.dwords_of(r, count);
        let piece_end = self.cur;
        self.s.m.terminate(piece_end, Term::Br(join));
        // From the host's view, as without the setting (only when the rows
        // say HOST: not a host read of the entry, `note_table_host_read`).
        self.cur = host;
        self.table_fallback = true;
        let h = self.handle(site, src, false, (11 | u, 0));
        let at = h.map(|h| (h, self.buffer_byte(h, src, byte, 4 * count)));
        self.table_fallback = false;
        let (h, at) = at?;
        let r = self.s.op(self.cur, "rawBufferLoad.f32", Attr::ReadOnly, self.s.t.res_ret, 139, &[h, at, iu, mask, align]);
        let from_host = self.dwords_of(r, count);
        let host_end = self.cur;
        self.s.m.terminate(host_end, Term::Br(join));
        self.cur = join;
        Ok(from_piece
            .into_iter()
            .zip(from_host)
            .map(|(a, b)| {
                let phi = self.s.m.phi(join, self.s.t.i32);
                self.s.m.set_phi(phi, vec![(a, piece_end), (b, host_end)]);
                phi
            })
            .collect())
    }

    /// The first `count` channels of a raw load's result, as integers.
    fn dwords_of(&mut self, r: V, count: u32) -> Vec<V> {
        (0..count)
            .map(|k| {
                let f = self.s.m.extract(self.cur, r, k);
                self.as_int(f)
            })
            .collect()
    }
}
