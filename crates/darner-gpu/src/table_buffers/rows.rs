//! `DARNER_TABLE_BUFFERS=rows` (off by default; read once): tables on the
//! card from which a translated shader is to resolve a buffer shader view of
//! a descriptor table without a host view, by the record the title's slot
//! holds. This slice makes and keeps them and checks them on the CPU
//! (`DARNER_TABLE_BUFFERS_CHECK`); with `rows` nothing reads them for
//! drawing and no shader changes; with `shader` translated shaders read them
//! (`docs/table-buffers.md`, "Shader"). Off, nothing here is allocated and
//! no host slot moves.
//!
//! **Why.** The census (`DARNER_TABLE_BUFFERS=census`) counts the buffer
//! entries of the title's tables; most of the shader views among them are
//! raw or structured views of pieces (`crate::pieces`), whose bytes are
//! final for their life and lie in a few large card buffers whose slot is
//! told by arithmetic. A shader that reads the record and then the bytes
//! through one view per large buffer needs no host view for them.
//!
//! **Layouts** (also in `docs/table-buffers.md`; the translator slice is
//! written against them). Words are little-endian `u32`.
//!
//! - *Entry rows*: one buffer, a 96-byte header, then one 16-byte row per
//!   index `i` of the table of views (`crate::descriptor`'s `Views`), at
//!   byte `96 + 16 i`, for `i` below [`ENTRY_ROWS`] (2^21; an index past
//!   them has no row: HOST). Header: w0 `"tbr2"`, w1 [`ENTRY_ROWS`], w2-w3
//!   the first address of the pieces' range (0: no range), w4-w5 the title
//!   address the heap twin starts at, w6 the twin's bytes (0: no twin), w7
//!   [`PIECE_VIEWS`]; then for each of [`POOLS`] pool places `p`, at w`8 +
//!   4p`: the pool's first title address (low, high), its bytes (0: no pool
//!   there), its first view slot (`64 + 12p`); 24 words in all.
//! - *Shape rows*: one buffer, one 16-byte row per shape number `n` of a
//!   placed record, at byte `16 n`, for every `n` (2^22, [`SHAPE_ROWS`]).
//! - *A row*: w0 bits 0-29 the generation (entry rows; 0 in shape rows and
//!   in rows never written), bits 30-31 the mode ([`HOST`] 0, [`DIRECT`] 1).
//!   w1 bits 0-7 the view slot (DIRECT entry rows: a piece view below 64, a
//!   pool view from 64, the heap twin's view 112, [`TWIN_SLOT`]; 0 in shape
//!   rows) or
//!   the reason (HOST rows, [`Reason`]), bits 8-19 the stride (structured;
//!   0 otherwise), bits 20-31 the format code ([`FORMAT_RAW`] 0,
//!   [`FORMAT_STRUCTURED`] 0xfff, else the host's typed DXGI format
//!   number). w2: DIRECT entry rows the first byte's offset in the slot's
//!   piece view; DIRECT shape rows the bytes added to the record's address
//!   (first element times element size). w3: the length in bytes. HOST rows
//!   have w2 = w3 = 0.
//! - *Resolving*: an entry record `[tag, i, generation]` (kind 0) is DIRECT
//!   when its row's mode is DIRECT and its generation equals the record's;
//!   the bytes are `[w2, w2 + w3)` of view `w1 & 0xff`. A placed record
//!   (kind 2: shape `n` = bits 40-61 of the payload, address `a` = bits
//!   0-39) is DIRECT when shape row `n` is DIRECT and its bytes `[t, t + w3)`,
//!   `t = a + w2`, are found by arithmetic alone, the pools first: if a
//!   header pool `p` (bytes `B` > 0, base `P`) has `P <= t < P + B`, then
//!   with `d = t - P` it is DIRECT only if `d + w3 <= B` and `(d & (2^28 -
//!   1)) + w3 <= min(2^29, B - (d >> 28) 2^28)`: slot `first_p + (d >> 28)`,
//!   offset `d & (2^28 - 1)`; else HOST. Outside every pool, if the twin
//!   (`T = w4-w5`, `R = min(w6, 2^29)` bytes, w5 = 0) has `T <= t < T + R`:
//!   DIRECT only if `t - T + w3 <= R`, slot 112, offset `t - T`; else HOST.
//!   Outside the twin, `t - base`
//!   (base from the header) below `PIECE_VIEWS * 2^28`: slot `(t - base) >>
//!   28`, offset `(t - base) & (2^28 - 1)`, `w3` bytes. Anything else takes
//!   the host path.
//! - *Fixed host view slots*, as offsets from the null slot `N` every view
//!   index is clamped to (`darner_shader::emit::view_heap_limit`), in every
//!   host view heap: pool view `v` (view slot `64 + v`, `v` < 48) at `N - 115
//!   + v`, piece view `s` at `N - 67 + s` (`s` < 64), the heap twin at `N -
//!   3`, the entry rows at `N - 2`, the shape rows at `N - 1` ([`FIXED`] =
//!   115 slots, taken from the room the title's and the dynamic slots have:
//!   `crate::descriptor::host`'s heap making sizes both against `N - 115`
//!   with the switch on). All are raw views (`R32_TYPELESS`). Piece view `s`
//!   is the large buffer of slot `s` whole (2^28 bytes), or for a buffer of
//!   its own over slots `f..` the buffer from byte `(s - f) 2^28` to its end
//!   (at most 2^29 bytes); a slot with no buffer is a null view. Pool view
//!   `12p + k` is pool `p`'s whole buffer from byte `k 2^28` to its end, at
//!   most 2^29 bytes (a raw view reaches no further: one view per pool would
//!   not cover a pool of 2.2 GB); a view of no pool is a null view.
//!
//! **Pools** (`crate::rebar_pool`, `DARNER_REBAR_POOLS=1`): the title's own
//! bytes in card memory the CPU maps, never moved while the pool lives. A
//! raw or structured buffer view whose bytes lie wholly in one live pool is
//! DIRECT through the pool's view, whatever object or window it names. A
//! pool made is given a place (its views and header entry) when the events
//! are next applied; one freed has its views nulled, its header entry
//! cleared and the entry rows naming it turned HOST before the next
//! submission.
//!
//! **Keeping them.** Rows change only at events, never per draw: an entry
//! made or freed (`crate::descriptor`, under its table's lock), a shape
//! made, a buffer of pieces made or ended and a piece released
//! (`crate::pieces`, under its lock), a host view heap made. Each event is
//! queued ([`EVENTS`], a lock nothing is taken under) and applied in order
//! when the rows are next sent or checked ([`take`], [`check`]); a row is
//! DIRECT only if, when applied, the view is a raw or structured buffer
//! shader view whose bytes lie wholly in one live piece with a piece view,
//! wholly in one live pool within one of its views, or wholly in the heap
//! twin's view (`crate::heap_twin`: the title's graphics heap, constants of
//! the transient pool read as buffers; the twin lives as long as the
//! process, and its chunks are marked read by the card when the row is
//! decided, so that the sync before each submission keeps them).
//!
//! **The twin's bytes are the host path's.** A buffer the host path makes
//! for a view of the twin is placed in the twin itself
//! (`crate::heap_twin::place`) and never refreshed at a bind
//! (`crate::shadow`'s refresh returns for it): both read the twin as the
//! sync before the submission left it. A draw recorded earlier in a
//! submission reads what the title wrote up to that sync on either path
//! (the twin's first assumption: the title does not rewrite bytes a list it
//! submitted still reads). Only a placement the twin refused (counted in
//! the port's line) gives the host path a copy refreshed at the bind; the
//! self-check counts views whose title buffer object's copy is not in the
//! twin. A pool made or freed
//! (`crate::rebar_pool`, under its registry's lock) is an event too.
//! Changed rows go up ahead of the next submission's lists, behind the
//! pieces' copies, on the same queue (`crate::host`'s `table_rows_send`),
//! batched per submission from upload memory kept until it has finished.
//!
//! **Reuse of an index.** The table of views bumps an entry's generation when
//! it frees it, so a row is rewritten with the new generation (HOST,
//! released) and any later view at that index carries it too: a record made
//! before the release names the old generation and no longer matches its
//! row, whatever the row says now, as it no longer finds a view on the CPU.
//! No reuse is deferred. A piece's release turns the rows naming it HOST
//! before the next submission; lists already sent may still read the piece,
//! whose space rests until the submissions started before its release have
//! finished (`crate::pieces`), as the host path's copies do.
//!
//! **The self-check** (`DARNER_TABLE_BUFFERS_CHECK=<N>`, default 256, 0
//! off): at the place the census looks, one entry of every `N` of the bound
//! tables' entries is looked at, and if it is a buffer shader view, what a
//! shader would resolve from its record through the rows is compared with
//! the card bytes the host path's copy gives (`crate::shadow`'s copy of the
//! buffer of pieces, its card address and length), or for a pool view the
//! pool's own whole buffer at those bytes (`crate::rebar_pool::source`);
//! pool views whose title buffer object's host copy is not placed in the
//! pool are counted apart (the host path reads another copy there).

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS;

use super::{DIM_BUFFER, Form, form};
use crate::descriptor::View;
use crate::pieces::{CopyUp, LARGE};

/// Whether translated shaders read the rows (`DARNER_TABLE_BUFFERS=shader`,
/// or a roll-out value `shader:compute`, `shader:transient`, which change
/// only what the bind passes, `super::bind`; it keeps them as `rows` does;
/// read once: translations are made by it).
pub(crate) fn shader() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| super::bind::parse_scope(std::env::var("DARNER_TABLE_BUFFERS").ok().as_deref()).is_some())
}

/// Whether the rows are kept (`DARNER_TABLE_BUFFERS=rows` or `shader`, read
/// once: the host heaps' slots are laid out by it).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = shader() || std::env::var("DARNER_TABLE_BUFFERS").is_ok_and(|v| v.trim() == "rows");
        if on {
            tracing::info!(
                check_every = check_every(),
                shaders = shader(),
                "table buffers rows: card tables of the title's buffer views are kept and checked; read by translated shaders when shaders is true (DARNER_TABLE_BUFFERS=rows or shader)"
            );
        }
        on
    })
}

/// One entry of every this many of the bound tables is checked
/// (`DARNER_TABLE_BUFFERS_CHECK`, default 256; 0: no check).
fn check_every() -> u32 {
    static EVERY: OnceLock<u32> = OnceLock::new();
    *EVERY.get_or_init(|| {
        std::env::var("DARNER_TABLE_BUFFERS_CHECK").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(256)
    })
}

/// Whether the self-check runs.
pub(crate) fn checking() -> bool {
    on() && check_every() != 0
}

/// Piece views: one per slot of the pieces' range from its first.
pub(crate) const PIECE_VIEWS: u32 = 64;
/// ReBAR pools with views (`crate::rebar_pool`, which keeps 4 at most), and
/// views per pool: one per 2^28 bytes of it (a raw view reaches 2^29 bytes at
/// most, a pool up to 3 GiB).
pub(crate) const POOLS: u32 = 4;
pub(crate) const POOL_WINDOWS: u32 = 12;
/// Pool views: view slots `POOL_SLOT0 + POOL_WINDOWS p + k` (pool `p`, its
/// bytes from `k 2^28`).
pub(crate) const POOL_VIEWS: u32 = POOLS * POOL_WINDOWS;
pub(crate) const POOL_SLOT0: u32 = PIECE_VIEWS;
/// The view slot code of the heap twin's view (host slot `N - 3`): a view
/// whose bytes lie wholly in the twin as a shader reads it ([`twin_reach`]).
pub(crate) const TWIN_SLOT: u32 = POOL_SLOT0 + POOL_VIEWS;
/// Host view slots reserved below the null slot: the pool views, the piece
/// views, then the heap twin, the entry rows and the shape rows.
pub(crate) const PIECES_FROM_NULL: u32 = PIECE_VIEWS + 3;
pub(crate) const FIXED: u32 = PIECES_FROM_NULL + POOL_VIEWS;
pub(crate) const TWIN_FROM_NULL: u32 = 3;
pub(crate) const ENTRY_ROWS_FROM_NULL: u32 = 2;
pub(crate) const SHAPE_ROWS_FROM_NULL: u32 = 1;
/// Rows of the entry and shape buffers, and the bytes of a row and of the
/// entry buffer's header.
pub(crate) const ENTRY_ROWS: u32 = 1 << 21;
pub(crate) const SHAPE_ROWS: u32 = 1 << 22;
pub(crate) const ROW_BYTES: u64 = 16;
pub(crate) const HEADER_BYTES: u64 = 96;
const HEADER_WORDS: usize = (HEADER_BYTES / 4) as usize;
/// The header's word of pool `p`'s entry (four words: base low and high,
/// bytes, first view slot).
const HEADER_POOLS: usize = 8;
const MAGIC: u32 = u32::from_le_bytes(*b"tbr2");
/// A row's mode, in w0's top two bits.
pub(crate) const HOST: u32 = 0;
pub(crate) const DIRECT: u32 = 1;
const MODE_SHIFT: u32 = 30;
const GENERATION_MASK: u32 = (1 << MODE_SHIFT) - 1;
/// Format codes (12 bits): raw, structured; anything else is typed.
pub(crate) const FORMAT_RAW: u32 = 0;
pub(crate) const FORMAT_STRUCTURED: u32 = 0xfff;
/// The most a raw view reaches: 2^27 elements of 4 bytes.
const VIEW_MOST: u64 = 1 << 29;

/// The host view slots counted from the null slot [`FIXED`] down, with the
/// switch on; none with it off.
pub(crate) fn fixed_slots() -> u32 {
    if on() { FIXED } else { 0 }
}

/// The host view slot of view slot `slot` (a piece view below
/// [`POOL_SLOT0`], a pool view from it) in a heap whose null slot is `null`.
pub(crate) fn piece_view_slot(null: u32, slot: u32) -> u32 {
    if slot < POOL_SLOT0 { null - PIECES_FROM_NULL + slot } else { null - FIXED + (slot - POOL_SLOT0) }
}

/// A live ReBAR pool as the rows see it: its first title address, its
/// bytes, its first view slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct PoolAt {
    pub(crate) base: u64,
    pub(crate) bytes: u64,
    pub(crate) first: u32,
}

/// The bytes pool view `k` of a pool of `bytes` reaches from its first
/// byte `k 2^28` (0: none).
pub(crate) fn pool_view_bytes(bytes: u64, k: u32) -> u64 {
    if k >= POOL_WINDOWS {
        return 0;
    }
    bytes.saturating_sub(u64::from(k) * LARGE).min(VIEW_MOST) & !3
}

/// The view slot and offset in it of `[at, at + len)` wholly in `pool`;
/// none if the bytes leave the pool or the view their first byte falls in.
pub(crate) fn pool_slot_of(at: u64, len: u64, pool: &PoolAt) -> Option<(u32, u64)> {
    let from = at.checked_sub(pool.base)?;
    if from.checked_add(len)? > pool.bytes {
        return None;
    }
    let k = u32::try_from(from / LARGE).ok()?;
    let offset = from % LARGE;
    (offset + len <= pool_view_bytes(pool.bytes, k)).then_some((pool.first + k, offset))
}

/// The pool of `pools` whose range holds `at`.
fn pool_holding(pools: &[Option<PoolAt>], at: u64) -> Option<PoolAt> {
    pools.iter().flatten().find(|p| at >= p.base && at - p.base < p.bytes).copied()
}

/// Why a row is HOST (w1's low byte).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum Reason {
    /// Never written.
    Unwritten = 0,
    /// Not a buffer shader view.
    NotSrv = 1,
    /// A typed view, or one of the resource's own description.
    Typed = 2,
    /// In the pieces' range, its bytes not wholly in one live piece.
    NotOnePiece = 3,
    /// Its bytes outside the pieces' range and every live ReBAR pool: a
    /// title buffer object or a loose window of title memory.
    Window = 4,
    /// Its entry or resource or piece is gone.
    Released = 5,
    /// No piece or pool view covers it (a slot past [`PIECE_VIEWS`], a piece
    /// past its buffer's view, bytes past their pool view's reach, a stride
    /// or offset past the row's fields).
    NoView = 6,
    /// Its first byte in a live ReBAR pool, its last past the pool's end.
    NotInOnePool = 7,
}
const REASONS: usize = 8;
const REASON_NAMES: [&str; REASONS] =
    ["unwritten", "not SRV", "typed", "not in one piece", "window-backed", "released", "no view", "across a pool's end"];

impl Reason {
    pub(super) fn from_code(code: u32) -> Reason {
        match code {
            1 => Reason::NotSrv,
            2 => Reason::Typed,
            3 => Reason::NotOnePiece,
            4 => Reason::Window,
            5 => Reason::Released,
            6 => Reason::NoView,
            7 => Reason::NotInOnePool,
            _ => Reason::Unwritten,
        }
    }
}

/// A row, decoded.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Row {
    Host { generation: u32, reason: Reason, stride: u32, format: u32 },
    Direct { generation: u32, slot: u32, offset: u32, length: u32, stride: u32, format: u32 },
}

impl Row {
    pub(crate) fn encode(self) -> [u32; 4] {
        let codes = |stride: u32, format: u32| (stride & 0xfff) << 8 | (format & 0xfff) << 20;
        match self {
            Row::Host { generation, reason, stride, format } => {
                [generation & GENERATION_MASK | HOST << MODE_SHIFT, reason as u32 | codes(stride, format), 0, 0]
            }
            Row::Direct { generation, slot, offset, length, stride, format } => {
                [generation & GENERATION_MASK | DIRECT << MODE_SHIFT, slot & 0xff | codes(stride, format), offset, length]
            }
        }
    }

    pub(crate) fn decode(w: [u32; 4]) -> Row {
        let (generation, stride, format) = (w[0] & GENERATION_MASK, w[1] >> 8 & 0xfff, w[1] >> 20);
        if w[0] >> MODE_SHIFT == DIRECT {
            Row::Direct { generation, slot: w[1] & 0xff, offset: w[2], length: w[3], stride, format }
        } else {
            Row::Host { generation, reason: Reason::from_code(w[1] & 0xff), stride, format }
        }
    }

    fn generation(self) -> u32 {
        match self {
            Row::Host { generation, .. } | Row::Direct { generation, .. } => generation,
        }
    }
}

/// A form's stride and format code (a typed form's format as the host has it).
fn codes(form: Form) -> (u32, u32) {
    match form {
        Form::Raw | Form::Whole => (0, FORMAT_RAW),
        Form::Structured(stride) => (stride, FORMAT_STRUCTURED),
        Form::Typed(format) => (0, format),
    }
}

/// Piece view slot and offset in it of `address`, in a range from `base`.
pub(crate) fn slot_of(address: u64, base: u64) -> Option<(u32, u64)> {
    let from = address.checked_sub(base)?;
    let slot = from / LARGE;
    (slot < u64::from(PIECE_VIEWS)).then_some((slot as u32, from % LARGE))
}

/// What an entry row is decided from.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Facts {
    /// A buffer shader view, its form, and the bytes it reads.
    pub(crate) srv: bool,
    pub(crate) form: Form,
    pub(crate) range: Option<(u64, u64)>,
    /// The pieces' range: its first address, and whether the range holds
    /// the view's first byte.
    pub(crate) base: Option<u64>,
    pub(crate) in_pieces: bool,
    /// The live piece holding the first byte: its first address and bytes.
    pub(crate) piece: Option<(u64, u64)>,
    /// The bytes the piece view of the first byte's slot reaches from the
    /// slot's first byte (0: none).
    pub(crate) view_bytes: u64,
    /// Outside the pieces: the live ReBAR pool holding the first byte.
    pub(crate) pool: Option<PoolAt>,
    /// The title addresses the heap twin's view shows (`[start, end)`,
    /// [`twin_reach`]), when the rows have the twin.
    pub(crate) twin: Option<(u64, u64)>,
}

/// The twin's view slot and the offset in it of `[at, at + len)` wholly in
/// `twin` (`[start, end)` as the view shows it); none outside it.
pub(crate) fn twin_slot_of(at: u64, len: u64, twin: Option<(u64, u64)>) -> Option<(u32, u64)> {
    let (start, end) = twin?;
    (at >= start && at.checked_add(len)? <= end).then(|| (TWIN_SLOT, at - start))
}

/// The entry row of a view at `generation` from `f`.
pub(crate) fn decide(generation: u32, f: &Facts) -> Row {
    let (stride, format) = codes(f.form);
    let host = |reason| Row::Host { generation, reason, stride, format };
    if !f.srv {
        return host(Reason::NotSrv);
    }
    if matches!(f.form, Form::Typed(_) | Form::Whole) {
        return host(Reason::Typed);
    }
    let Some((at, len)) = f.range else { return host(Reason::Released) };
    if !f.in_pieces
        && let Some(pool) = f.pool
    {
        // The title's bytes where the card reads them: the pool is never moved while it lives.
        if at.saturating_add(len) > pool.base + pool.bytes {
            return host(Reason::NotInOnePool);
        }
        return match pool_slot_of(at, len, &pool) {
            Some((slot, offset)) if stride <= 0xfff && len <= u64::from(u32::MAX) => {
                Row::Direct { generation, slot, offset: offset as u32, length: len as u32, stride, format }
            }
            _ => host(Reason::NoView),
        };
    }
    // The title's graphics heap (its constants read as buffers): the twin the
    // card reads, brought up to date before each submission as the host
    // path's buffers placed there are.
    if !f.in_pieces
        && let Some((slot, offset)) = twin_slot_of(at, len, f.twin)
    {
        if stride > 0xfff || len > u64::from(u32::MAX) {
            return host(Reason::NoView);
        }
        return Row::Direct { generation, slot, offset: offset as u32, length: len as u32, stride, format };
    }
    let (Some(base), true) = (f.base, f.in_pieces) else { return host(Reason::Window) };
    let Some((start, bytes)) = f.piece else { return host(Reason::Released) };
    if at < start || at.saturating_add(len) > start + bytes {
        return host(Reason::NotOnePiece);
    }
    let Some((slot, offset)) = slot_of(at, base) else { return host(Reason::NoView) };
    if stride > 0xfff || len > u64::from(u32::MAX) || offset + len > f.view_bytes {
        return host(Reason::NoView);
    }
    Row::Direct { generation, slot, offset: offset as u32, length: len as u32, stride, format }
}

/// The shape row of a placed view's shape: `srv`, `form`, and the bytes
/// its view at address 0 reads (what a record's address is added to).
pub(crate) fn decide_shape(srv: bool, form: Form, range: Option<(u64, u64)>) -> Row {
    let (stride, format) = codes(form);
    let host = |reason| Row::Host { generation: 0, reason, stride, format };
    if !srv {
        return host(Reason::NotSrv);
    }
    if matches!(form, Form::Typed(_) | Form::Whole) {
        return host(Reason::Typed);
    }
    match range {
        Some((add, len)) if add <= u64::from(u32::MAX) && len <= u64::from(u32::MAX) && stride <= 0xfff => {
            Row::Direct { generation: 0, slot: 0, offset: add as u32, length: len as u32, stride, format }
        }
        _ => host(Reason::NoView),
    }
}

/// What a shader resolves an entry record of `generation` to through its
/// row: piece view slot, offset in it, length; or why it takes the host path.
pub(crate) fn resolve_entry(row: Row, generation: u32) -> Result<(u32, u64, u32), Reason> {
    if row.generation() != generation & GENERATION_MASK {
        return Err(Reason::Released);
    }
    match row {
        Row::Host { reason, .. } => Err(reason),
        Row::Direct { slot, offset, length, .. } => Ok((slot, u64::from(offset), length)),
    }
}

/// What a shader resolves a placed record holding `address` to through its
/// shape row, with the pieces' range from `base`, the live pools and the
/// twin's reach (`twin`, [`twin_reach`]) as the header gives them: the pools
/// first (their ranges are exact), then the twin's, then the pieces'
/// arithmetic.
pub(crate) fn resolve_placed(
    row: Row,
    address: u64,
    base: Option<u64>,
    pools: &[Option<PoolAt>],
    twin: Option<(u64, u64)>,
) -> Result<(u32, u64, u32), Reason> {
    match row {
        Row::Host { reason, .. } => Err(reason),
        Row::Direct { offset, length, .. } => {
            let at = address + u64::from(offset);
            if let Some(pool) = pool_holding(pools, at) {
                let (slot, offset) = pool_slot_of(at, u64::from(length), &pool).ok_or(Reason::NotInOnePool)?;
                return Ok((slot, offset, length));
            }
            if twin.is_some_and(|(start, end)| (start..end).contains(&at)) {
                let (slot, offset) = twin_slot_of(at, u64::from(length), twin).ok_or(Reason::NoView)?;
                return Ok((slot, offset, length));
            }
            let (slot, offset) = base.and_then(|base| slot_of(at, base)).ok_or(Reason::Window)?;
            Ok((slot, offset, length))
        }
    }
}

/// The facts of a view, as the host finds them now, with the pools and the
/// twin's reach as the rows have them.
fn facts_of(view: &View, slots: &[Option<SlotView>], pools: &[Option<PoolAt>], twin: Option<(u64, u64)>) -> Facts {
    let pc = |f: Form| match f {
        Form::Typed(format) => Form::Typed(crate::resource::pc_format(format)),
        f => f,
    };
    let (srv, form, range) = match view {
        View::Shader(_, Some(d)) if d[1] == DIM_BUFFER => (true, pc(form(d, false)), crate::descriptor::host::buffer_range(view)),
        View::Shader(r, None) => match crate::resource::buffer_bytes(*r as crate::object::This) {
            Some((at, len)) => (true, Form::Whole, Some((at as u64, len))),
            None => (false, Form::Whole, None),
        },
        View::Placed(false, resource, d) if resource[0] == DIM_BUFFER => {
            let words: Option<[u32; 10]> = d[..10].try_into().ok();
            (true, words.map_or(Form::Whole, |w| pc(form(&w, false))), crate::descriptor::host::buffer_range(view))
        }
        _ => (false, Form::Whole, None),
    };
    let base = crate::pieces::base();
    let (in_pieces, piece, view_bytes) = match (range, base) {
        (Some((at, len)), Some(base)) if crate::pieces::holds(at, len) => {
            let view_bytes = slot_of(at, base)
                .and_then(|(s, _)| slots.get(s as usize)?.as_ref().map(|v| v.bytes))
                .unwrap_or(0);
            (true, crate::pieces::piece_span(at), view_bytes)
        }
        _ => (false, None, 0),
    };
    let pool = match range {
        Some((at, _)) if !in_pieces && at != 0 => pool_holding(pools, at),
        _ => None,
    };
    Facts { srv, form, range, base, in_pieces, piece, view_bytes, pool, twin }
}

/// What happened, in order, for the rows ([`EVENTS`]).
enum Event {
    /// Entry `i` was made at a generation for a view.
    Made(u32, u32, View),
    /// Entry `i` was freed; its new generation.
    Freed(u32, u32),
    /// Shape `n` was made; its view at address 0.
    Shape(u32, View),
    /// A buffer of pieces over slots `[first, first + slots)` of so many bytes.
    BufferMade(u32, u32, u64, ID3D12Resource),
    /// A buffer of its own over slots `[first, first + slots)` ended.
    BufferEnded(u32, u32),
    /// The piece at this address was released.
    PieceLeft(u64),
    /// A ReBAR pool at a title address, of so many bytes, its whole buffer.
    PoolMade(u64, u64, ID3D12Resource),
    /// The ReBAR pool at this title address was freed.
    PoolFreed(u64),
    /// A host view heap: its CPU start, step and null slot.
    Heap(ID3D12DescriptorHeap, usize, u32, u32),
}

/// Events not applied yet. Pushed under the descriptor table's and the
/// pieces' locks; nothing is taken while it is held.
static EVENTS: Mutex<Vec<Event>> = Mutex::new(Vec::new());

fn push(event: Event) {
    EVENTS.lock().unwrap_or_else(PoisonError::into_inner).push(event);
}

/// Entry `i` of the table of views was made for `view` at `generation`.
pub(crate) fn entry_made(i: u32, generation: u32, view: &View) {
    if on() {
        push(Event::Made(i, generation, view.clone()));
    }
}

/// Entry `i` was freed; `generation` is its new one.
pub(crate) fn entry_freed(i: u32, generation: u32) {
    if on() {
        push(Event::Freed(i, generation));
    }
}

/// Shape `n` was made; `view` is its view at address 0.
pub(crate) fn shape_made(n: u32, view: &View) {
    if on() {
        push(Event::Shape(n, view.clone()));
    }
}

/// A buffer of pieces over `slots` slots from `first`, of `size` bytes.
pub(crate) fn buffer_made(first: u32, slots: u32, size: u64, resource: &ID3D12Resource) {
    if on() {
        push(Event::BufferMade(first, slots, size, resource.clone()));
    }
}

/// A buffer of its own over `slots` slots from `first` ended.
pub(crate) fn buffer_ended(first: u32, slots: u32) {
    if on() {
        push(Event::BufferEnded(first, slots));
    }
}

/// The piece at `address` was released.
pub(crate) fn piece_left(address: u64) {
    if on() {
        push(Event::PieceLeft(address));
    }
}

/// A ReBAR pool of `bytes` at title address `base` was made; `buffer` is
/// its whole buffer (`crate::rebar_pool`, under its registry's lock).
pub(crate) fn pool_made(base: u64, bytes: u64, buffer: &ID3D12Resource) {
    if on() {
        push(Event::PoolMade(base, bytes, buffer.clone()));
    }
}

/// The ReBAR pool at `base` was freed: its rows turn HOST and its views
/// null before the next submission.
pub(crate) fn pool_freed(base: u64) {
    if on() {
        push(Event::PoolFreed(base));
    }
}

/// A host view heap was made: its fixed slots are written at the next send.
pub(crate) fn heap_made(heap: &ID3D12DescriptorHeap, cpu: usize, step: u32, null: u32) {
    if on() && null >= FIXED {
        push(Event::Heap(heap.clone(), cpu, step, null));
    }
}

/// A piece view: the buffer, its first byte for the slot, the bytes from
/// there, the card address of that byte.
struct SlotView {
    resource: ID3D12Resource,
    first: u64,
    bytes: u64,
    gpu: u64,
}

/// A live pool's views: where it is, its whole buffer, the card address of
/// its first byte.
struct PoolView {
    at: PoolAt,
    resource: ID3D12Resource,
    gpu: u64,
}

/// A host view heap's fixed slots.
struct HeapAt {
    /// Kept: its slots are written for the run.
    _heap: ID3D12DescriptorHeap,
    cpu: usize,
    step: u32,
    null: u32,
}

/// Upload memory of a batch, free again once its submission has finished.
struct Staging {
    number: u64,
    buffer: ID3D12Resource,
    data: *mut u8,
    bytes: u64,
}

/// The card's entry and shape row buffers.
struct Card {
    entries: ID3D12Resource,
    shapes: ID3D12Resource,
}

struct Rows {
    entries: Vec<[u32; 4]>,
    /// What each DIRECT entry row names, by its first address: a piece or a
    /// pool (0: none); and the entries by it (some may name another by now:
    /// checked when it leaves). Pieces and pools never share an address.
    entry_piece: Vec<u64>,
    by_piece: HashMap<u64, Vec<u32>>,
    shapes: Vec<[u32; 4]>,
    dirty_entries: Vec<u32>,
    dirty_shapes: Vec<u32>,
    slots: Vec<Option<SlotView>>,
    /// The live pools, by their place in the header and view slots.
    pools: [Option<PoolView>; POOLS as usize],
    heaps: Vec<HeapAt>,
    card: Option<Card>,
    /// The card buffers could not be made (said once).
    no_card: bool,
    header: [u32; HEADER_WORDS],
    header_sent: Option<[u32; HEADER_WORDS]>,
    twin: Option<(ID3D12Resource, u64, u64)>,
    staging: Vec<Staging>,
    /// Entry rows written, DIRECT and HOST, DIRECT on a pool among the
    /// first; shape rows written, DIRECT; entries and shapes past the rows;
    /// pools made with no room among [`POOLS`].
    live_direct: u64,
    live_host: u64,
    live_pool: u64,
    live_twin: u64,
    pools_unseen: u64,
    shape_rows: u64,
    shape_direct: u64,
    past: u64,
    /// Row writes and bytes sent this frame, and the period's per-frame sums.
    frame: u64,
    frame_writes: u64,
    frame_bytes: u64,
    frames: u64,
    writes_sum: u64,
    writes_most: u64,
    bytes_sum: u64,
    since: Option<Instant>,
    /// With `DARNER_TABLE_BUFFERS_VERIFY=1`: the entries a bind found DIRECT
    /// by their row, with the number of sends so far then ([`resolve_bound`]);
    /// those of the last two sends are looked for when their holder leaves
    /// ([`Rows::holder_left`], [`LEFT_UNDER_BIND`]).
    bound: HashMap<u32, u64>,
    sends: u64,
}
// SAFETY: D3D12 objects are free-threaded; the staging mappings are written
// only under [`ROWS`].
unsafe impl Send for Rows {}

static ROWS: Mutex<Option<Rows>> = Mutex::new(None);

impl Rows {
    fn new() -> Rows {
        Rows {
            entries: Vec::new(),
            entry_piece: Vec::new(),
            by_piece: HashMap::new(),
            shapes: Vec::new(),
            dirty_entries: Vec::new(),
            dirty_shapes: Vec::new(),
            slots: (0..PIECE_VIEWS).map(|_| None).collect(),
            pools: [const { None }; POOLS as usize],
            heaps: Vec::new(),
            card: None,
            no_card: false,
            header: [0; HEADER_WORDS],
            header_sent: None,
            twin: None,
            staging: Vec::new(),
            live_direct: 0,
            live_host: 0,
            live_pool: 0,
            live_twin: 0,
            pools_unseen: 0,
            shape_rows: 0,
            shape_direct: 0,
            past: 0,
            frame: u64::MAX,
            frame_writes: 0,
            frame_bytes: 0,
            frames: 0,
            writes_sum: 0,
            writes_most: 0,
            bytes_sum: 0,
            since: None,
            bound: HashMap::new(),
            sends: 0,
        }
    }

    /// The events queued so far, applied in order.
    fn apply(&mut self) {
        let events = std::mem::take(&mut *EVENTS.lock().unwrap_or_else(PoisonError::into_inner));
        if !events.is_empty() {
            // (Views of the twin are decided against it from the first event on.)
            self.take_twin();
        }
        let twin = self.twin_reach();
        for event in events {
            match event {
                Event::Made(i, generation, view) => {
                    let pools = self.pool_ats();
                    let f = facts_of(&view, &self.slots, &pools, twin);
                    let row = decide(generation, &f);
                    let holder = match (row, f.piece, f.pool) {
                        // (The twin lives as long as the process: no holder leaves.)
                        (Row::Direct { slot: TWIN_SLOT, offset, length, .. }, _, _) => {
                            if let Some((start, _)) = twin {
                                // The card reads it from now on: the twin keeps it up to date.
                                crate::heap_twin::note_used(start + u64::from(offset), u64::from(length));
                            }
                            0
                        }
                        (Row::Direct { slot, .. }, _, Some(pool)) if slot >= POOL_SLOT0 => pool.base,
                        (Row::Direct { .. }, Some((start, _)), _) => start,
                        _ => 0,
                    };
                    self.set_entry(i, row, holder);
                }
                Event::Freed(i, generation) => {
                    self.set_entry(i, Row::Host { generation, reason: Reason::Released, stride: 0, format: 0 }, 0);
                }
                Event::Shape(n, view) => {
                    let f = facts_of(&view, &[], &[], None);
                    self.set_shape(n, decide_shape(f.srv, f.form, f.range));
                }
                Event::BufferMade(first, slots, size, resource) => {
                    // SAFETY: a live buffer.
                    let gpu = unsafe { resource.GetGPUVirtualAddress() };
                    for j in 0..slots {
                        let Some(s) = first.checked_add(j).filter(|&s| s < PIECE_VIEWS) else { break };
                        let from = u64::from(j) * LARGE;
                        let bytes = size.saturating_sub(from).min(VIEW_MOST) & !3;
                        self.slots[s as usize] = Some(SlotView { resource: resource.clone(), first: from, bytes, gpu: gpu + from });
                        for h in &self.heaps {
                            write_view(h, piece_view_slot(h.null, s), Some((&resource, from, bytes)));
                        }
                    }
                }
                Event::BufferEnded(first, slots) => {
                    for s in first..first.saturating_add(slots).min(PIECE_VIEWS) {
                        self.slots[s as usize] = None;
                        for h in &self.heaps {
                            write_view(h, piece_view_slot(h.null, s), None);
                        }
                    }
                }
                Event::PieceLeft(start) => self.holder_left(start),
                Event::PoolMade(base, bytes, resource) => {
                    let Some(p) = self.pools.iter().position(Option::is_none) else {
                        self.pools_unseen += 1;
                        continue;
                    };
                    // SAFETY: a live buffer.
                    let gpu = unsafe { resource.GetGPUVirtualAddress() };
                    let at = PoolAt { base, bytes, first: POOL_SLOT0 + p as u32 * POOL_WINDOWS };
                    for h in &self.heaps {
                        write_pool(h, &at, Some(&resource));
                    }
                    self.pools[p] = Some(PoolView { at, resource, gpu });
                }
                Event::PoolFreed(base) => {
                    let Some(p) = self.pools.iter().position(|v| v.as_ref().is_some_and(|v| v.at.base == base)) else {
                        continue;
                    };
                    if let Some(v) = self.pools[p].take() {
                        for h in &self.heaps {
                            write_pool(h, &v.at, None);
                        }
                    }
                    self.holder_left(base);
                }
                Event::Heap(heap, cpu, step, null) => {
                    let h = HeapAt { _heap: heap, cpu, step, null };
                    self.write_fixed(&h);
                    self.heaps.push(h);
                }
            }
        }
    }

    /// The piece or pool at `start` left: the entry rows naming it turn HOST.
    fn holder_left(&mut self, start: u64) {
        for i in self.by_piece.remove(&start).unwrap_or_default() {
            if self.entry_piece.get(i as usize) != Some(&start) {
                continue;
            }
            if self.bound.get(&i).is_some_and(|&at| at + 1 >= self.sends) {
                crate::tally::add(&LEFT_UNDER_BIND, 1);
            }
            let generation = self.entries[i as usize][0] & GENERATION_MASK;
            self.set_entry(i, Row::Host { generation, reason: Reason::Released, stride: 0, format: 0 }, 0);
        }
    }

    /// What a shader resolves the record `[tag, w1, w2]` to through the rows
    /// as they stand ([`resolve_entry`], [`resolve_placed`]); none for a
    /// record kind with no row (a constant view named whole).
    fn resolve(&self, record: [u32; 3]) -> Option<Result<(u32, u64, u32), Reason>> {
        let kind = crate::descriptor::record_kind(record);
        if kind == 0 {
            let row = self.entries.get(record[1] as usize).copied().unwrap_or([0; 4]);
            return Some(resolve_entry(Row::decode(row), record[2]));
        }
        if kind != crate::descriptor::RECORD_PLACED {
            return None;
        }
        let (n, address) = crate::descriptor::placed_parts(record)?;
        let row = self.shapes.get(n as usize).copied().unwrap_or([0; 4]);
        Some(resolve_placed(Row::decode(row), address, crate::pieces::base(), &self.pool_ats(), self.twin_reach()))
    }

    /// The row a record resolves through, decoded ([`Self::resolve`]'s).
    fn row_of(&self, record: [u32; 3]) -> Row {
        let words = if crate::descriptor::record_kind(record) == 0 {
            self.entries.get(record[1] as usize)
        } else {
            crate::descriptor::placed_parts(record).and_then(|(n, _)| self.shapes.get(n as usize))
        };
        Row::decode(words.copied().unwrap_or([0; 4]))
    }

    /// The buffer view slot `slot` shows (a piece view's, a pool view's or
    /// the twin's).
    fn view_buffer(&self, slot: u32) -> Option<&ID3D12Resource> {
        if slot < POOL_SLOT0 {
            return self.slots.get(slot as usize)?.as_ref().map(|v| &v.resource);
        }
        if slot == TWIN_SLOT {
            return self.twin.as_ref().map(|t| &t.0);
        }
        let p = (slot - POOL_SLOT0) / POOL_WINDOWS;
        self.pools.get(p as usize)?.as_ref().map(|v| &v.resource)
    }

    /// The live pools' places, by their place in the header.
    fn pool_ats(&self) -> [Option<PoolAt>; POOLS as usize] {
        std::array::from_fn(|p| self.pools[p].as_ref().map(|v| v.at))
    }

    /// The card address of view slot `slot`'s first byte (a piece view or a
    /// pool view), if it shows something.
    fn view_gpu(&self, slot: u32) -> Option<u64> {
        if slot < POOL_SLOT0 {
            return self.slots.get(slot as usize)?.as_ref().map(|v| v.gpu);
        }
        if slot == TWIN_SLOT {
            // SAFETY: a live buffer.
            return self.twin.as_ref().map(|t| unsafe { t.0.GetGPUVirtualAddress() });
        }
        let (p, k) = ((slot - POOL_SLOT0) / POOL_WINDOWS, (slot - POOL_SLOT0) % POOL_WINDOWS);
        let v = self.pools.get(p as usize)?.as_ref()?;
        (pool_view_bytes(v.at.bytes, k) != 0).then_some(v.gpu + u64::from(k) * LARGE)
    }

    fn set_entry(&mut self, i: u32, row: Row, piece: u64) {
        if i >= ENTRY_ROWS {
            self.past += 1;
            return;
        }
        let at = i as usize;
        if self.entries.len() <= at {
            self.entries.resize(at + 1, [0; 4]);
            self.entry_piece.resize(at + 1, 0);
        }
        let words = row.encode();
        if self.entries[at] == words && self.entry_piece[at] == piece {
            return;
        }
        match Row::decode(self.entries[at]) {
            Row::Direct { slot, .. } => {
                self.live_direct -= 1;
                self.live_pool -= u64::from((POOL_SLOT0..TWIN_SLOT).contains(&slot));
                self.live_twin -= u64::from(slot == TWIN_SLOT);
            }
            Row::Host { generation: 0, reason: Reason::Unwritten, .. } => {}
            Row::Host { .. } => self.live_host -= 1,
        }
        match row {
            Row::Direct { slot, .. } => {
                self.live_direct += 1;
                self.live_pool += u64::from((POOL_SLOT0..TWIN_SLOT).contains(&slot));
                self.live_twin += u64::from(slot == TWIN_SLOT);
            }
            Row::Host { .. } => self.live_host += 1,
        }
        if piece != 0 && self.entry_piece[at] != piece {
            self.by_piece.entry(piece).or_default().push(i);
        }
        self.entries[at] = words;
        self.entry_piece[at] = piece;
        self.dirty_entries.push(i);
        self.frame_writes += 1;
    }

    fn set_shape(&mut self, n: u32, row: Row) {
        if n >= SHAPE_ROWS {
            self.past += 1;
            return;
        }
        let at = n as usize;
        if self.shapes.len() <= at {
            self.shapes.resize(at + 1, [0; 4]);
        }
        self.shape_rows += 1;
        self.shape_direct += u64::from(matches!(row, Row::Direct { .. }));
        self.shapes[at] = row.encode();
        self.dirty_shapes.push(n);
        self.frame_writes += 1;
    }

    /// Every fixed slot of `h` that has something to show.
    fn write_fixed(&self, h: &HeapAt) {
        for (s, v) in self.slots.iter().enumerate() {
            if let Some(v) = v {
                write_view(h, piece_view_slot(h.null, s as u32), Some((&v.resource, v.first, v.bytes)));
            }
        }
        for v in self.pools.iter().flatten() {
            write_pool(h, &v.at, Some(&v.resource));
        }
        if let Some((twin, _, bytes)) = &self.twin {
            write_view(h, h.null - TWIN_FROM_NULL, Some((twin, 0, (*bytes).min(VIEW_MOST))));
        }
        if let Some(card) = &self.card {
            write_view(h, h.null - ENTRY_ROWS_FROM_NULL, Some((&card.entries, 0, entry_bytes())));
            write_view(h, h.null - SHAPE_ROWS_FROM_NULL, Some((&card.shapes, 0, shape_bytes())));
        }
    }

    /// The heap twin, once it is there: its view written in every heap.
    fn take_twin(&mut self) {
        if self.twin.is_none()
            && let Some(twin) = crate::heap_twin::buffer()
        {
            self.twin = Some(twin);
            for h in &self.heaps {
                self.write_fixed(h);
            }
        }
    }

    /// The title addresses the twin's view shows ([`twin_reach`]).
    fn twin_reach(&self) -> Option<(u64, u64)> {
        self.twin.as_ref().and_then(|t| twin_reach(t.1, t.2))
    }

    /// The card buffers, the twin's view and the header, as far as they
    /// can be had now.
    fn ready(&mut self) {
        if self.card.is_none() && !self.no_card {
            let made = crate::host::host().and_then(|host| Some((host.uav_buffer_now(entry_bytes())?, host.uav_buffer_now(shape_bytes())?)));
            match made {
                Some((entries, shapes)) => {
                    crate::host::name(&entries, || "table buffers: entry rows".to_owned());
                    crate::host::name(&shapes, || "table buffers: shape rows".to_owned());
                    self.card = Some(Card { entries, shapes });
                    for h in &self.heaps {
                        self.write_fixed(h);
                    }
                }
                None => {
                    self.no_card = true;
                    tracing::warn!("table buffers rows: no card buffers for the rows; nothing is sent (DARNER_TABLE_BUFFERS=rows)");
                }
            }
        }
        self.take_twin();
        let base = crate::pieces::base().unwrap_or(0);
        let (twin_start, twin_bytes) = self.twin.as_ref().map_or((0, 0), |t| (t.1, t.2));
        self.header = header_words(base, twin_start, twin_bytes, &self.pool_ats());
    }

    /// Copies of the rows changed since the last batch, for submission
    /// `number`, from upload memory of its own.
    fn batch(&mut self, number: u64) -> Vec<CopyUp> {
        let Some(card) = &self.card else { return Vec::new() };
        let (entries_to, shapes_to) = (card.entries.clone(), card.shapes.clone());
        self.dirty_entries.sort_unstable();
        self.dirty_entries.dedup();
        self.dirty_shapes.sort_unstable();
        self.dirty_shapes.dedup();
        let header = (self.header_sent != Some(self.header)).then_some(self.header);
        let rows = (self.dirty_entries.len() + self.dirty_shapes.len()) as u64;
        let bytes = rows * ROW_BYTES + if header.is_some() { HEADER_BYTES } else { 0 };
        if bytes == 0 {
            return Vec::new();
        }
        let Some(k) = self.staging_for(bytes, number) else { return Vec::new() };
        let (from, data) = (self.staging[k].buffer.clone(), self.staging[k].data);
        let mut copies = Vec::new();
        let mut used = 0u64;
        let mut put = |to: &ID3D12Resource, at: u64, words: &[u32]| {
            let len = (words.len() * 4) as u64;
            // SAFETY: inside the staging buffer's mapping (`bytes` were asked for).
            unsafe { std::ptr::copy_nonoverlapping(words.as_ptr().cast::<u8>(), data.add(used as usize), len as usize) };
            copies.push(CopyUp { from: from.clone(), offset: used, to: to.clone(), at, len });
            used += len;
        };
        if let Some(h) = header {
            put(&entries_to, 0, &h);
            self.header_sent = Some(h);
        }
        for (indices, rows, to, skip) in [
            (&self.dirty_entries, &self.entries, &entries_to, HEADER_BYTES),
            (&self.dirty_shapes, &self.shapes, &shapes_to, 0),
        ] {
            // Runs of neighbouring rows go as one copy.
            let mut k = 0;
            while k < indices.len() {
                let first = indices[k] as usize;
                let mut end = first + 1;
                while k + 1 < indices.len() && indices[k + 1] as usize == end {
                    k += 1;
                    end += 1;
                }
                let words: Vec<u32> = rows[first..end].iter().flatten().copied().collect();
                put(to, skip + first as u64 * ROW_BYTES, &words);
                k += 1;
            }
        }
        self.dirty_entries.clear();
        self.dirty_shapes.clear();
        self.frame_bytes += bytes;
        copies
    }

    /// Upload memory of at least `bytes` free for submission `number`: a
    /// staging buffer whose submission has finished, or a new one.
    fn staging_for(&mut self, bytes: u64, number: u64) -> Option<usize> {
        let finished = crate::host::submissions().1;
        if let Some(k) = self.staging.iter().position(|s| s.number <= finished && s.bytes >= bytes) {
            self.staging[k].number = number;
            return Some(k);
        }
        // (Free ones too small make room for the new one.)
        self.staging.retain(|s| s.number > finished);
        let size = bytes.next_power_of_two().max(64 << 10);
        let (buffer, data) = crate::host::host()?.upload_buffer_own(size)?;
        crate::host::name(&buffer, || "table buffers: rows going up".to_owned());
        self.staging.push(Staging { number, buffer, data, bytes: size });
        Some(self.staging.len() - 1)
    }

    /// The frame ends when the title has presented another; the line every
    /// [`LINE_EVERY`].
    fn tick(&mut self) {
        let frame = crate::queue::presented();
        if self.frame == u64::MAX {
            self.frame = frame;
        }
        if frame <= self.frame {
            return;
        }
        self.frame = frame;
        self.frames += 1;
        self.writes_sum += self.frame_writes;
        self.writes_most = self.writes_most.max(self.frame_writes);
        self.bytes_sum += self.frame_bytes;
        self.frame_writes = 0;
        self.frame_bytes = 0;
        let now = Instant::now();
        let since = *self.since.get_or_insert(now);
        if now.duration_since(since) >= LINE_EVERY {
            self.line();
            self.since = Some(now);
            self.frames = 0;
            self.writes_sum = 0;
            self.writes_most = 0;
            self.bytes_sum = 0;
        }
    }

    fn line(&self) {
        let frames = self.frames.max(1) as f64;
        let take = |a: &AtomicU64| a.swap(0, Relaxed);
        let [checks, by_piece, by_pool, mismatches, elsewhere, by_twin, twin_elsewhere] = CHECKS.each_ref().map(take);
        let reasons: Vec<String> =
            REASON_NAMES.iter().zip(&CHECK_HOST).map(|(name, n)| format!("{name} {}", take(n))).collect();
        let views = self.slots.iter().filter(|s| s.is_some()).count();
        let pools = self.pools.iter().flatten().count();
        tracing::info!(
            "table buffers rows (DARNER_TABLE_BUFFERS=rows): entry rows live {} (DIRECT {} of which on a ReBAR pool {}, on the heap twin {}, HOST {}), \
             shape rows {} (DIRECT {}), piece views {views}, ReBAR pools with views {pools} (made with no room {}), host heaps {}, \
             row writes per frame (mean {:.1}, max {}), bytes uploaded per frame {:.0}, rows past the buffers {}; checks {checks}: \
             direct by piece {by_piece}, direct by pool {by_pool} (the host path reading another copy {elsewhere}), direct by twin \
             {by_twin} (the host path reading another copy {twin_elsewhere}), host {} by reason ({}), mismatches {mismatches}",
            self.live_direct + self.live_host,
            self.live_direct,
            self.live_pool,
            self.live_twin,
            self.live_host,
            self.shape_rows,
            self.shape_direct,
            self.pools_unseen,
            self.heaps.len(),
            self.writes_sum as f64 / frames,
            self.writes_most,
            self.bytes_sum as f64 / frames,
            self.past,
            checks - by_piece - by_pool - by_twin,
            reasons.join(", "),
        );
    }
}

const LINE_EVERY: Duration = Duration::from_secs(5);

/// The entry buffer's header: the pieces' first address, the heap twin's
/// start and bytes, and per pool place its base, bytes (0: none) and first
/// view slot.
fn header_words(base: u64, twin_start: u64, twin_bytes: u64, pools: &[Option<PoolAt>]) -> [u32; HEADER_WORDS] {
    let mut w = [0u32; HEADER_WORDS];
    w[..8].copy_from_slice(&[
        MAGIC,
        ENTRY_ROWS,
        base as u32,
        (base >> 32) as u32,
        twin_start as u32,
        (twin_start >> 32) as u32,
        twin_bytes as u32,
        PIECE_VIEWS,
    ]);
    for (p, pool) in pools.iter().enumerate().take(POOLS as usize) {
        if let Some(pool) = pool {
            let at = HEADER_POOLS + 4 * p;
            w[at..at + 4].copy_from_slice(&[pool.base as u32, (pool.base >> 32) as u32, pool.bytes as u32, pool.first]);
        }
    }
    w
}

/// The views of pool `at` in every view slot it has, of `resource` (none:
/// null views).
fn write_pool(h: &HeapAt, at: &PoolAt, resource: Option<&ID3D12Resource>) {
    for k in 0..POOL_WINDOWS {
        let bytes = pool_view_bytes(at.bytes, k);
        if bytes == 0 {
            break;
        }
        let target = resource.map(|r| (r, u64::from(k) * LARGE, bytes));
        write_view(h, piece_view_slot(h.null, at.first + k), target);
    }
}

fn entry_bytes() -> u64 {
    HEADER_BYTES + u64::from(ENTRY_ROWS) * ROW_BYTES
}

fn shape_bytes() -> u64 {
    u64::from(SHAPE_ROWS) * ROW_BYTES
}

/// A raw view of `bytes` of a buffer from byte `first` (a multiple of 4) in
/// host view slot `index` of `h`; none: a null view.
fn write_view(h: &HeapAt, index: u32, target: Option<(&ID3D12Resource, u64, u64)>) {
    let Some(host) = crate::host::host() else { return };
    let (resource, first, bytes) = match target {
        Some((r, first, bytes)) if bytes >= 4 => (Some(r), first, bytes),
        _ => (None, 0, 4),
    };
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                FirstElement: first / 4,
                NumElements: (bytes / 4) as u32,
                StructureByteStride: 0,
                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
            },
        },
    };
    let at = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: h.cpu + index as usize * h.step as usize };
    // SAFETY: a slot of a live host view heap (kept by `h`); a live buffer
    // the view lies in, or none with a description.
    unsafe { host.device.CreateShaderResourceView(resource, Some(&desc), at) };
}

/// The rows changed since the last submission, as copies ahead of
/// submission `number`'s lists (`crate::host`'s `table_rows_send`).
pub(crate) fn take(number: u64) -> Vec<CopyUp> {
    let mut g = ROWS.lock().unwrap_or_else(PoisonError::into_inner);
    let rows = g.get_or_insert_with(Rows::new);
    rows.apply();
    rows.ready();
    let copies = rows.batch(number);
    rows.tick();
    rows.sends += 1;
    if !rows.bound.is_empty() {
        let sends = rows.sends;
        rows.bound.retain(|_, at| *at + 1 >= sends);
    }
    copies
}

/// With `DARNER_TABLE_BUFFERS_VERIFY=1`: entry rows a bind of the last two
/// sends found DIRECT whose piece or pool left before the next send (the
/// window of `super::bind`'s note on holders leaving). Taken by the bind line.
pub(crate) static LEFT_UNDER_BIND: AtomicU64 = AtomicU64::new(0);

/// The bind (`DARNER_TABLE_BUFFERS=shader`, `super::bind`): what a shader
/// resolves each of a table's entries to through the rows as they stand now
/// (the events queued so far applied), under one hold of the rows' lock.
/// Each entry is its record's title address, its record, and whether the
/// shader's loads of it are of structured elements (they then read the piece
/// or pool view only through a structured row). `out` gets per entry the
/// buffer the view slot shows (kept with the list, as a refresh keeps a
/// piece's) and the view slot (a piece's below [`POOL_SLOT0`], the twin's
/// [`TWIN_SLOT`], else a pool's), or why the shader takes the host path.
/// False, with `out` untouched: the rows are not ready (no card buffers, no
/// twin or no host heap with fixed slots yet): every shader then reads its
/// host views.
pub(crate) fn resolve_bound(
    entries: &[(u64, [u32; 3], bool)],
    out: &mut Vec<Result<(ID3D12Resource, u32), super::bind::HostWhy>>,
) -> bool {
    use super::bind::HostWhy;
    let mut g = ROWS.lock().unwrap_or_else(PoisonError::into_inner);
    let rows = g.get_or_insert_with(Rows::new);
    rows.apply();
    // (The twin the header names at the next send: `ready` takes it then if not yet.)
    let Some((_, start, bytes)) = rows.twin.as_ref().filter(|_| rows.card.is_some() && !rows.heaps.is_empty()) else {
        return false;
    };
    let reach = twin_reach(*start, *bytes);
    let watch = super::bind::verify();
    for &(at, record, structured) in entries {
        // (Its index, the address over 32, below 2^27 as the shader asks.)
        out.push(if !reach.is_some_and(|(from, to)| at >= from && at + 12 <= to && at >> 32 == 0) {
            Err(HostWhy::OutsideTwin)
        } else {
            match rows.resolve(record) {
                None => Err(HostWhy::Row(Reason::NotSrv)),
                Some(Err(reason)) => Err(HostWhy::Row(reason)),
                Some(Ok((slot, offset, length))) => {
                    let entry = crate::descriptor::record_kind(record) == 0;
                    if watch && entry {
                        let sends = rows.sends;
                        rows.bound.insert(record[1], sends);
                    }
                    // (A placed record's bytes in the twin: kept up to date from now
                    // on, as an entry row's are when it is decided, `Rows::apply`.)
                    if slot == TWIN_SLOT
                        && !entry
                        && let Some((start, _)) = rows.twin_reach()
                    {
                        crate::heap_twin::note_used(start + offset, u64::from(length));
                    }
                    let row_structured = matches!(rows.row_of(record), Row::Direct { format: FORMAT_STRUCTURED, .. });
                    match rows.view_buffer(slot) {
                        _ if structured && !row_structured => Err(HostWhy::NotStructured),
                        Some(buffer) => Ok((buffer.clone(), slot)),
                        None => Err(HostWhy::Row(Reason::NoView)),
                    }
                }
            }
        });
    }
    true
}

/// The title addresses whose records a shader reads from the twin: from the
/// twin's start to its end or the most its view reaches, and only below 4
/// GiB (the header's start is one word there, `docs/table-buffers.md`).
fn twin_reach(start: u64, bytes: u64) -> Option<(u64, u64)> {
    (bytes > 0 && start >> 32 == 0).then(|| (start, start + bytes.min(VIEW_MOST)))
}

/// Checks; DIRECT by piece view, by pool view; mismatches; DIRECT by pool
/// whose title buffer object's host copy is not in the pool; DIRECT by the
/// twin's view, of them whose title buffer object's host copy is not placed
/// in the twin. HOST by reason.
static CHECKS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
const C_ALL: usize = 0;
const C_PIECE: usize = 1;
const C_POOL: usize = 2;
const C_MISMATCH: usize = 3;
const C_POOL_ELSEWHERE: usize = 4;
const C_TWIN: usize = 5;
const C_TWIN_ELSEWHERE: usize = 6;
static CHECK_HOST: [AtomicU64; REASONS] = [const { AtomicU64::new(0) }; REASONS];
/// Mismatches logged.
static SAID: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// Entries of bound tables until the next check.
    static LEFT: Cell<u32> = const { Cell::new(0) };
}

/// A bound table has `n` entries: the one of them to check, if one is due.
pub(crate) fn check_due(n: usize) -> Option<usize> {
    LEFT.with(|left| {
        let l = match left.get() {
            0 => check_every(),
            l => l,
        };
        if (n as u64) < u64::from(l) {
            left.set(l - n as u32);
            None
        } else {
            left.set(check_every());
            Some(l as usize - 1)
        }
    })
}

/// The card bytes the host path's copy gives `view`: the card address of
/// its first byte and its length; none outside the pieces or with no copy.
fn host_bytes(view: &View) -> Option<(u64, u64)> {
    let (at, len) = match view {
        View::Shader(r, None) => {
            crate::resource::buffer_bytes(*r as crate::object::This).map(|(at, len)| (at as u64, len))?
        }
        _ => crate::descriptor::host::buffer_range(view)?,
    };
    if !crate::pieces::holds(at, len) {
        return None;
    }
    let (start, gpu) = crate::shadow::piece_copy_seen(at)?;
    Some((gpu + (at - start), len))
}

/// One table entry, its record and the view it names: if it is a buffer
/// shader view, what a shader resolves from the record through the rows
/// against what the host path's copy gives.
pub(crate) fn check(record: Option<[u32; 3]>, view: Option<&View>) {
    let (Some(record), Some(view)) = (record, view) else { return };
    let srv = match view {
        View::Shader(_, Some(d)) => d[1] == DIM_BUFFER,
        View::Shader(r, None) => crate::resource::buffer_bytes(*r as crate::object::This).is_some(),
        View::Placed(false, resource, _) => resource[0] == DIM_BUFFER,
        _ => false,
    };
    if !srv {
        return;
    }
    let kind = crate::descriptor::record_kind(record);
    let (resolved, twin) = {
        let mut g = ROWS.lock().unwrap_or_else(PoisonError::into_inner);
        let rows = g.get_or_insert_with(Rows::new);
        rows.apply();
        let Some(resolved) = rows.resolve(record) else { return };
        let twin = rows.twin.as_ref().map(|t| {
            // SAFETY: a live buffer.
            (t.1, unsafe { t.0.GetGPUVirtualAddress() })
        });
        (resolved.map(|(slot, offset, length)| (slot, rows.view_gpu(slot).map(|gpu| gpu + offset), length)), twin)
    };
    CHECKS[C_ALL].fetch_add(1, Relaxed);
    let (slot, card, length) = match resolved {
        Err(reason) => {
            CHECK_HOST[reason as usize].fetch_add(1, Relaxed);
            return;
        }
        Ok(found) => found,
    };
    let by_twin = slot == TWIN_SLOT;
    let by_pool = slot >= POOL_SLOT0 && !by_twin;
    CHECKS[if by_twin {
        C_TWIN
    } else if by_pool {
        C_POOL
    } else {
        C_PIECE
    }]
    .fetch_add(1, Relaxed);
    let range = match view {
        View::Shader(r, None) => crate::resource::buffer_bytes(*r as crate::object::This).map(|(at, len)| (at as u64, len)),
        _ => crate::descriptor::host::buffer_range(view),
    };
    let (host, live) = if by_twin {
        // The twin at the view's bytes: what a buffer the host path places in the twin reads
        // (`crate::heap_twin::place`). A title buffer object whose copy is not placed there is
        // counted: there the host path reads another copy.
        if let Some((at, len)) = range
            && crate::shadow::title_buffer_seen(at, len).is_some_and(|o| o.side != crate::shadow::ObjectSide::Twin)
        {
            CHECKS[C_TWIN_ELSEWHERE].fetch_add(1, Relaxed);
        }
        let host = range.zip(twin).and_then(|((at, len), (start, gpu))| Some((gpu + at.checked_sub(start)?, len)));
        (host, range.is_some_and(|(at, len)| crate::heap_twin::contains(at, len)))
    } else if by_pool {
        // The pool's own whole buffer at the view's bytes: what a copy placed in the pool reads
        // too. A title buffer object whose copy is not in the pool is counted: there the host
        // path reads another copy.
        if let Some((at, len)) = range
            && crate::shadow::title_buffer_seen(at, len).is_some_and(|o| o.side != crate::shadow::ObjectSide::Pool)
        {
            CHECKS[C_POOL_ELSEWHERE].fetch_add(1, Relaxed);
        }
        let host = range.and_then(|(at, len)| Some((crate::rebar_pool::source(at as usize, len as usize)?.gpu, len)));
        (host, range.is_some_and(|(at, len)| crate::rebar_pool::contains(at, len)))
    } else {
        // A DIRECT entry row names a live piece's bytes (a placed record's
        // address is the title's, as on the host path).
        let live = kind != 0
            || range.is_some_and(|(at, len)| {
                crate::pieces::piece_span(at).is_some_and(|(start, bytes)| at >= start && at + len <= start + bytes)
            });
        (host_bytes(view), live)
    };
    let same = matches!((card, host), (Some(c), Some((h, len))) if c == h && u64::from(length) == len);
    if same && live {
        return;
    }
    CHECKS[C_MISMATCH].fetch_add(1, Relaxed);
    if SAID.fetch_add(1, Relaxed) < 3 {
        tracing::warn!(
            record = format_args!("{:#x} {:#x}", record[1], record[2]),
            rows = format_args!("slot {slot} {card:x?} {length} bytes"),
            host = format_args!("{host:x?}"),
            live,
            view = format_args!("{view:?}"),
            "table buffers rows: a check differs: what the rows resolve against the host path's copy or the pool (DARNER_TABLE_BUFFERS=rows)"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(range: (u64, u64), piece: Option<(u64, u64)>) -> Facts {
        Facts {
            srv: true,
            form: Form::Structured(16),
            range: Some(range),
            base: Some(0x10_0000_0000),
            in_pieces: true,
            piece,
            view_bytes: LARGE,
            pool: None,
            twin: None,
        }
    }

    const POOL_BASE: u64 = 0xd_8040_0000;
    const POOL: PoolAt = PoolAt { base: POOL_BASE, bytes: 0x8c00_0000, first: POOL_SLOT0 + POOL_WINDOWS };

    #[test]
    fn pool_addresses_go_to_their_view_by_arithmetic() {
        // 0x8c00_0000 bytes (2.19 GB): nine views of 2^28 bytes from their start, the last short.
        assert_eq!(pool_view_bytes(POOL.bytes, 0), 1 << 29);
        assert_eq!(pool_view_bytes(POOL.bytes, 8), 0x8c00_0000 - 8 * LARGE);
        assert_eq!(pool_view_bytes(POOL.bytes, 9), 0);
        assert_eq!(pool_view_bytes(3 << 30, POOL_WINDOWS - 1), LARGE);
        assert_eq!(pool_view_bytes(3 << 30, POOL_WINDOWS), 0);
        assert_eq!(pool_slot_of(POOL_BASE, 16, &POOL), Some((POOL.first, 0)));
        assert_eq!(pool_slot_of(POOL_BASE + 3 * LARGE + 0x40, 0x100, &POOL), Some((POOL.first + 3, 0x40)));
        // A view crossing into the next window is in the window of its first byte (it reaches 2^29).
        assert_eq!(pool_slot_of(POOL_BASE + LARGE - 0x10, 0x100, &POOL), Some((POOL.first, LARGE - 0x10)));
        // Below, past the end, across the end.
        assert_eq!(pool_slot_of(POOL_BASE - 4, 4, &POOL), None);
        assert_eq!(pool_slot_of(POOL_BASE + POOL.bytes, 4, &POOL), None);
        assert_eq!(pool_slot_of(POOL_BASE + POOL.bytes - 4, 8, &POOL), None);
        // Past its window's reach.
        assert_eq!(pool_slot_of(POOL_BASE + 0x10, (1 << 29) - 0x8, &POOL), None);
        let pools = [None, Some(POOL), None, None];
        assert_eq!(pool_holding(&pools, POOL_BASE + 5), Some(POOL));
        assert_eq!(pool_holding(&pools, POOL_BASE + POOL.bytes), None);
        // Host slots: pool views below the piece views, both by the view slot field.
        let null = (1 << 21) - 1;
        assert_eq!(FIXED, 115);
        assert_eq!(piece_view_slot(null, POOL_SLOT0), null - 115);
        assert_eq!(piece_view_slot(null, POOL_SLOT0 + POOL_VIEWS - 1), null - 68);
        assert!(POOL_SLOT0 + POOL_VIEWS <= 0x100);
        // The header carries each pool's base, bytes and first view slot.
        let h = header_words(0x10_0000_0000, 0, 0, &pools);
        assert_eq!(h[0], u32::from_le_bytes(*b"tbr2"));
        assert_eq!(&h[HEADER_POOLS..HEADER_POOLS + 4], &[0; 4]);
        assert_eq!(&h[HEADER_POOLS + 4..HEADER_POOLS + 8], &[0x8040_0000, 0xd, 0x8c00_0000, POOL.first]);
    }

    #[test]
    fn views_wholly_in_a_pool_are_direct_by_its_view() {
        let pooled = |at: u64, len: u64| Facts {
            in_pieces: false,
            piece: None,
            view_bytes: 0,
            pool: Some(POOL),
            ..facts((at, len), None)
        };
        let at = POOL_BASE + 2 * LARGE + 0x200;
        assert_eq!(
            decide(3, &pooled(at, 0x300)),
            Row::Direct { generation: 3, slot: POOL.first + 2, offset: 0x200, length: 0x300, stride: 16, format: FORMAT_STRUCTURED }
        );
        let host = |row: Row| match row {
            Row::Host { reason, .. } => reason,
            Row::Direct { .. } => panic!("{row:?}"),
        };
        assert_eq!(host(decide(3, &pooled(POOL_BASE + POOL.bytes - 0x10, 0x20))), Reason::NotInOnePool);
        assert_eq!(host(decide(3, &Facts { form: Form::Typed(41), ..pooled(at, 0x300) })), Reason::Typed);
        assert_eq!(host(decide(3, &Facts { pool: None, ..pooled(at, 0x300) })), Reason::Window);
        // A placed record in a pool: the pool's range first, by arithmetic from the header.
        let shape = decide_shape(true, Form::Raw, Some((0x40, 0x80)));
        let pools = [Some(POOL), None, None, None];
        assert_eq!(resolve_placed(shape, POOL_BASE + LARGE, Some(0x10_0000_0000), &pools, None), Ok((POOL.first + 1, 0x40, 0x80)));
        assert_eq!(resolve_placed(shape, POOL_BASE + POOL.bytes - 0x80, None, &pools, None), Err(Reason::NotInOnePool));
        assert_eq!(resolve_placed(shape, POOL_BASE, None, &[None; 4], None), Err(Reason::Window));
    }

    /// The twin as the shader's view shows it: from 0x1000_0000, 0x0a00_0000 bytes.
    const TWIN: (u64, u64) = (0x1000_0000, 0x1a00_0000);

    #[test]
    fn views_wholly_in_the_heap_twin_are_direct_by_its_view() {
        assert_eq!(TWIN_SLOT, 112);
        assert!(TWIN_SLOT <= 0xff, "in the row's 8-bit slot field");
        let twinned = |at: u64, len: u64| Facts { in_pieces: false, piece: None, view_bytes: 0, twin: Some(TWIN), ..facts((at, len), None) };
        assert_eq!(
            decide(4, &twinned(TWIN.0 + 0x2_0040, 0x100)),
            Row::Direct { generation: 4, slot: TWIN_SLOT, offset: 0x2_0040, length: 0x100, stride: 16, format: FORMAT_STRUCTURED }
        );
        let host = |row: Row| match row {
            Row::Host { reason, .. } => reason,
            Row::Direct { .. } => panic!("{row:?}"),
        };
        // Across the twin's end, before it, typed, no twin: as before.
        assert_eq!(host(decide(4, &twinned(TWIN.1 - 0x10, 0x20))), Reason::Window);
        assert_eq!(host(decide(4, &twinned(TWIN.0 - 0x10, 0x20))), Reason::Window);
        assert_eq!(host(decide(4, &Facts { form: Form::Typed(41), ..twinned(TWIN.0, 0x20) })), Reason::Typed);
        assert_eq!(host(decide(4, &Facts { twin: None, ..twinned(TWIN.0, 0x20) })), Reason::Window);
        // A pool holding it comes first (they never meet; the order is the shader's).
        let both = Facts { pool: Some(POOL), ..twinned(POOL_BASE, 0x20) };
        assert!(matches!(decide(4, &both), Row::Direct { slot, .. } if slot == POOL.first));
        // A placed record in the twin: by arithmetic, after the pools, before the pieces.
        let shape = decide_shape(true, Form::Raw, Some((0x40, 0x80)));
        let base = Some(0x10_0000_0000);
        assert_eq!(resolve_placed(shape, TWIN.0 + 0x1000, base, &[None; 4], Some(TWIN)), Ok((TWIN_SLOT, 0x1040, 0x80)));
        assert_eq!(resolve_placed(shape, TWIN.1 - 0x60, base, &[None; 4], Some(TWIN)), Err(Reason::NoView));
        assert_eq!(resolve_placed(shape, TWIN.0 + 0x1000, base, &[None; 4], None), Err(Reason::Window));
    }

    #[test]
    fn rows_round_trip() {
        let rows = [
            Row::Host { generation: 7, reason: Reason::Typed, stride: 0, format: 42 },
            Row::Host { generation: GENERATION_MASK, reason: Reason::Released, stride: 2048, format: FORMAT_STRUCTURED },
            Row::Direct { generation: 1, slot: 63, offset: 0x0fff_ff00, length: 0x1234, stride: 12, format: FORMAT_STRUCTURED },
            Row::Direct { generation: 99, slot: 0, offset: 0, length: 4, stride: 0, format: FORMAT_RAW },
        ];
        for row in rows {
            assert_eq!(Row::decode(row.encode()), row);
        }
        // Mode in w0's top bits, reason or slot in w1's low byte.
        assert_eq!(rows[2].encode()[0] >> 30, DIRECT);
        assert_eq!(rows[2].encode()[1] & 0xff, 63);
        assert_eq!(rows[0].encode()[1] & 0xff, Reason::Typed as u32);
        assert_eq!(Row::decode([0; 4]), Row::Host { generation: 0, reason: Reason::Unwritten, stride: 0, format: 0 });
    }

    #[test]
    fn direct_only_for_raw_or_structured_views_in_one_live_piece() {
        let base = 0x10_0000_0000u64;
        let at = base + 3 * LARGE + 0x1000;
        let piece = Some((base + 3 * LARGE + 0x0f00, 0x2000));
        assert_eq!(
            decide(5, &facts((at, 0x400), piece)),
            Row::Direct { generation: 5, slot: 3, offset: 0x1000, length: 0x400, stride: 16, format: FORMAT_STRUCTURED }
        );
        let host = |row: Row| match row {
            Row::Host { reason, .. } => reason,
            Row::Direct { .. } => panic!("{row:?}"),
        };
        // Past the piece's end; no live piece; outside the range.
        assert_eq!(host(decide(5, &facts((at, 0x1f01), piece))), Reason::NotOnePiece);
        assert_eq!(host(decide(5, &facts((at, 0x400), None))), Reason::Released);
        assert_eq!(host(decide(5, &Facts { in_pieces: false, ..facts((at, 0x400), piece) })), Reason::Window);
        assert_eq!(host(decide(5, &Facts { base: None, ..facts((at, 0x400), piece) })), Reason::Window);
        // Typed, whole, not a buffer shader view, no bytes.
        assert_eq!(host(decide(5, &Facts { form: Form::Typed(41), ..facts((at, 0x400), piece) })), Reason::Typed);
        assert_eq!(host(decide(5, &Facts { form: Form::Whole, ..facts((at, 0x400), piece) })), Reason::Typed);
        assert_eq!(host(decide(5, &Facts { srv: false, ..facts((at, 0x400), piece) })), Reason::NotSrv);
        assert_eq!(host(decide(5, &Facts { range: None, ..facts((at, 0x400), piece) })), Reason::Released);
        // No piece view over it, or a slot past the views.
        assert_eq!(host(decide(5, &Facts { view_bytes: 0, ..facts((at, 0x400), piece) })), Reason::NoView);
        let far = base + u64::from(PIECE_VIEWS) * LARGE;
        assert_eq!(host(decide(5, &facts((far, 0x100), Some((far, 0x100))))), Reason::NoView);
        // Raw keeps no stride.
        assert!(matches!(
            decide(5, &Facts { form: Form::Raw, ..facts((at, 0x400), piece) }),
            Row::Direct { stride: 0, format: FORMAT_RAW, .. }
        ));
    }

    #[test]
    fn slots_and_resolving() {
        let base = 0x10_0000_0000u64;
        assert_eq!(slot_of(base, base), Some((0, 0)));
        assert_eq!(slot_of(base + 5 * LARGE + 7, base), Some((5, 7)));
        assert_eq!(slot_of(base - 1, base), None);
        assert_eq!(slot_of(base + u64::from(PIECE_VIEWS) * LARGE, base), None);
        // Fixed slots below the null slot.
        let null = (1 << 21) - 1;
        assert_eq!(piece_view_slot(null, 0), null - 67);
        assert_eq!(piece_view_slot(null, PIECE_VIEWS - 1), null - TWIN_FROM_NULL - 1);
        assert_eq!(PIECES_FROM_NULL, 67);
        // An entry record resolves through a row of its own generation only.
        let row = Row::Direct { generation: 9, slot: 2, offset: 0x40, length: 0x80, stride: 0, format: FORMAT_RAW };
        assert_eq!(resolve_entry(row, 9), Ok((2, 0x40, 0x80)));
        assert_eq!(resolve_entry(row, 8), Err(Reason::Released));
        let freed = Row::Host { generation: 10, reason: Reason::Released, stride: 0, format: 0 };
        assert_eq!(resolve_entry(freed, 9), Err(Reason::Released));
        // A placed record: its address plus the shape's offset, by arithmetic.
        let shape = decide_shape(true, Form::Structured(8), Some((0x100, 0x800)));
        assert_eq!(resolve_placed(shape, base + LARGE + 0x1000, Some(base), &[], None), Ok((1, 0x1100, 0x800)));
        assert_eq!(resolve_placed(shape, 0x1000, Some(base), &[], None), Err(Reason::Window));
        assert_eq!(resolve_placed(shape, base, None, &[], None), Err(Reason::Window));
        assert_eq!(decide_shape(false, Form::Raw, Some((0, 4))), Row::Host { generation: 0, reason: Reason::NotSrv, stride: 0, format: 0 });
        assert!(matches!(decide_shape(true, Form::Raw, Some((1 << 33, 4))), Row::Host { reason: Reason::NoView, .. }));
    }

    #[test]
    fn checks_fall_due_every_n_entries() {
        // (The default is 256 without the environment.)
        let every = check_every() as usize;
        LEFT.with(|l| l.set(0));
        assert_eq!(check_due(every - 1), None);
        assert_eq!(check_due(3), Some(0));
        assert_eq!(check_due(every), Some(every - 1));
    }
}
