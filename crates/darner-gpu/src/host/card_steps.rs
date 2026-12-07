//! Steps of a submission that read title memory flights in the air may
//! still write, done on the card in the flights' order instead of on the
//! CPU after a wait for them (`DARNER_CARD_STEPS`, see [`stage`]).

use std::sync::Arc;

use super::*;
use crate::shadow::Shadow;

/// The stage (`DARNER_CARD_STEPS`; off by default): `1` constant buffers
/// (`Step::Fill` with a descriptor slot of its own or shared scratch memory),
/// `2` the title's buffer copies (`Step::Copy`) too, with the steps of the
/// same submission that depend on them. Only with the relay's second stage
/// (`relay_exact`).
///
/// Why: eleven dispatches a frame (the skinning passes, in two early
/// submissions) write through a view of the title's whole 174 MB heap, at
/// places they read out of job records in buffers: no bound of what they
/// write is known before they ran (frame capture replay2: 17af15c4015cb4b6,
/// 55679a0547649d0b, 89d08e561897d4e5, fdd56d97a806bcca and three more,
/// all through one view at offset 5920 of the title's bindless table). The
/// title's ring of constants lies in the same heap. One constant buffer of
/// 480 bytes and one copy of 20 KiB a frame, at a new place of the ring
/// each time, waited for these passes to land: 25-30 ms of a 105 ms frame,
/// the submitting thread standing (run record-1; with `DARNER_FILL_TITLE=1`
/// in run relaycopy-1 the copy alone took over the wait).
///
/// What is done: a list of ours goes to the card in front of the
/// submission's lists, in the same call. It copies the bytes read from the
/// host copy that the flights write into a buffer of ours, and from there
/// to the destination's host copy (a copy), or the fill's descriptor slot
/// is pointed at that buffer (a fill; the slot is the fill's alone, the
/// root signatures say such descriptors are volatile, and the list that
/// names it has not gone to the card).
///
/// Why that is the value the CPU would have read after the wait. After the
/// wait title memory holds, for every byte read, what the title wrote, or
/// what the last of the flights that wrote it wrote (the landings put it
/// there, in order). The host copy on the card holds the same when our list
/// runs: every flight that may write one of these bytes writes this same
/// host copy ([`holder`]: a write through another host copy, a read-back
/// or a value written behind a flight there, and the old wait is taken),
/// they are all ahead of our list on the queue, and the title's own bytes
/// are brought up to date by a refresh step of our list, which is prepared
/// like any other list's (also under flights' declared writes:
/// `stale_under_flights`, which settles if it cannot). Nothing of this
/// submission writes these bytes earlier than our list: the steps are done
/// in front of all its lists in either case, and among themselves in the
/// order they stand in wherever one depends on another: [`plan`] takes
/// every copy and fill of the submission that writes what a taken one
/// reads or writes, or reads what a taken one writes. Every draw that
/// reads a buffer view of the heap relies on the same refresh and the same
/// order; what is new is only that a constant buffer and a copy do too.
/// Where a page is not mapped the host copy may hold other bytes than the
/// CPU's copy would have left: refused.
///
/// For a copy's destination our list declares a shader write, exactly the
/// bytes copied, after a refresh of them: from there on it is what any
/// shader's write is. The relay compares, and puts what changed into title
/// memory before the title is told anything of this flight (its
/// bottom-of-pipe writes and fences come after, in order); CPU steps of
/// later submissions that read it find it declared and wait, or are done
/// here. Refused: a step of the submission that cannot be taken (a texture,
/// vertices expanded, a fill of memory of another kind) reads the
/// destination behind the copy, or a refresh brings another host copy of it
/// up to date ([`plan`], [`elsewhere`]). While such a copy is in the air a
/// submission that refreshes another host copy of its destination, or
/// reads it in a step that is not checked otherwise, waits for it
/// ([`copied_read`]); with the copy done on the CPU it was there at once.
///
/// What stage 2 does not see: code of ours that reads title memory away
/// from a submission's steps (the pass over textures picked by index, while
/// a list is recorded). With the CPU's copy such a read of the destination
/// found the bytes at once; now it finds them when the flight has landed.
/// The landing tells the guards (`crate::watch::landing`), so a texture
/// made from older bytes is made again. This is why stage 2 is its own.
///
/// Stage `3` (off unless asked for; 2 stays the default) also takes the
/// title's buffer copies that no flight holds up, whenever both sides are
/// host copies in the card's own memory: see [`three`].
pub(super) fn stage() -> u32 {
    static STAGE: OnceLock<u32> = OnceLock::new();
    *STAGE.get_or_init(|| match std::env::var("DARNER_CARD_STEPS").ok().as_deref() {
        Some("1") => 1,
        Some("2") => 2,
        Some("3") => 3,
        _ => 0,
    })
}

/// `DARNER_CARD_STEPS=3`: the title's buffer copies left to submission (`Step::Copy`, those
/// [`HostList::place_copy`] did not place) whose source and destination are both host copies
/// in the card's own memory are done on the card, out of the source's host copy into the
/// destination's, whether flights are in the air or not. Before, each was a copy in title memory
/// on the submitting thread, then a refresh of the destination's host copy and a send of the
/// same bytes up to the card: bytes that never needed to leave it.
///
/// What is done: our list in front of the submission's lists ([`Own`]) refreshes the source's
/// and the destination's ranges (what the title's CPU wrote there goes up with the submission's
/// sends, which the card runs ahead of every list of it, ours too), copies with one
/// `CopyBufferRegion` each, after the copies stage 2 took and in the order of the steps, and
/// declares the destination written by the card. The CPU leaves the step out: no copy in title
/// memory, and nothing to refresh or send for it.
///
/// When the title's memory has the bytes: at the landing of the submission's flight, by the
/// compare of the declared write (what changed is put into title memory before the title is told
/// anything of the flight: its fences come after). With the CPU's copy title memory had them
/// while the submission was prepared, before it went to the card. On the console the copy is
/// the card's, so the title can only count on them after its fence; a read of its CPU before that
/// now finds the old bytes. Code of ours that reads title memory: later submissions' steps find
/// the range declared and wait, or are done on the card ([`copied_read`], `blocked_by`); the
/// texture pass reads apart from the steps, so a destination under a placed texture is refused
/// (the gap stage 2 leaves open, closed here by not taking such a copy).
///
/// Refused, and left to the CPU as before (counted by reason, [`log`]): a step of ours that runs
/// in the submission; a side that is not a host copy in the card's memory (none, title memory in
/// place, one side only, a second side in the PC's memory with `DARNER_CARD_ALL`); a destination
/// whose declared writes stay on the card (write-combined `DARNER_WC_NO_BACK`,
/// `DARNER_UNIFIED_BACK`, card-owned) or lie in a descriptor heap (its records are read on the
/// CPU at submission) or under a placed texture; bytes flights in the air may write (stage 2's);
/// memory not all mapped; source and destination overlapping or in one card buffer; another step
/// of the submission writing either side, or reading the destination behind it (on the CPU, or
/// another host copy of it refreshed); a card buffer read by one taken copy and written by
/// another ([`pick3`]).
fn three() -> bool {
    stage() >= 3
}

/// Where a side of a copy [`three`] looks at is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    /// No host copy holds all of it.
    None,
    /// Its host copy is title memory itself.
    InPlace,
    /// Its host copy has one side, in the PC's memory.
    Pc,
    /// Its host copy's second side is in the PC's memory (`DARNER_CARD_ALL`, a spilled arena).
    System,
    /// A host copy with a side in the card's own memory.
    Card,
}

/// A title buffer copy [`three`] looks at: its place in the plan's steps, where its sides are,
/// their host copies and card buffers (by address), and what [`pick3`] asks of it: whether a
/// write declared at the destination lands in title memory, flights may write either side, the
/// destination lies in a descriptor heap, and all of both is mapped.
#[derive(Clone, Copy, Debug)]
struct Cand {
    i: usize,
    src: Side,
    dst: Side,
    dst_copy: usize,
    src_buf: usize,
    dst_buf: usize,
    lands: bool,
    flights: bool,
    heap: bool,
    mapped: bool,
}

/// Why [`pick3`] leaves a copy to the CPU.
const R3_RUN: &str = "a step of ours runs in the submission (it may write anything)";
const R3_EMPTY: &str = "nothing to copy";
const R3_SELF: &str = "source and destination overlap";
const R3_NONE: &str = "a side has no host copy that holds all of it";
const R3_IN_PLACE: &str = "a side's host copy is title memory in place";
const R3_PC: &str = "a side's host copy has no side in the card's memory";
const R3_SYSTEM: &str = "a side's card side is in the PC's memory (DARNER_CARD_ALL second side, spilled arena)";
const R3_STAYS: &str = "what the card writes at the destination stays on the card (write-combined, unified back, card-owned)";
const R3_FLIGHTS: &str = "flights in the air may write its bytes";
const R3_HEAP: &str = "the destination is in a descriptor heap (its records are read on the CPU)";
const R3_MAPPED: &str = "not all of it is mapped";
const R3_ONE_BUFFER: &str = "source and destination are in one card buffer";
const R3_OVERLAP: &str = "another buffer copy of the submission writes its bytes or reads its destination behind it (overlapping copies)";
const R3_WRITTEN: &str = "a copy at its place in a list writes its bytes";
const R3_READ_BEHIND: &str = "a step behind it reads the destination on the CPU (texture, vertices, fill, copy at its place)";
const R3_REFRESHED: &str = "another host copy of the destination is refreshed behind it";
const R3_TEXTURE: &str = "the destination is under a placed texture (the texture pass reads it apart from the steps)";
const R3_BUFFERS: &str = "a card buffer is read by one copy on the card and written by another";

/// Which of `cands` (copies of `does` that stage 2 did not take, nor flights hold up) [`three`]
/// does on the card, in their order: `Ok` or why not, for each. `texture`: whether a placed
/// texture lies over a destination (asked last, it takes a lock). Pure but for `texture`.
///
/// What is left on the CPU or done by stage 2 is in order with them so: no other step writes
/// their bytes, nor reads a destination behind them (it would read title memory before the
/// landing); a step ahead that reads a destination reads it before the copy either way (on the
/// CPU, title memory as it is; on the card, stage 2's copies are recorded first). Reads of a
/// source by others change nothing. Two taken copies never meet but where both only read.
fn pick3(does: &[Does], cands: &[Cand], mut texture: impl FnMut(usize, usize) -> bool) -> Vec<Result<(), &'static str>> {
    if does.iter().any(|d| matches!(d, Does::Run)) {
        return vec![Err(R3_RUN); cands.len()];
    }
    let mut out = Vec::with_capacity(cands.len());
    let (mut read_bufs, mut written_bufs): (Vec<usize>, Vec<usize>) = (Vec::new(), Vec::new());
    for c in cands {
        let Does::Copy { dst, src, len, .. } = does[c.i] else {
            out.push(Err(R3_EMPTY));
            continue;
        };
        let (from, to) = ((src, src + len), (dst, dst + len));
        let why = (|| {
            if len == 0 {
                return Err(R3_EMPTY);
            }
            if meet(from, to) {
                return Err(R3_SELF);
            }
            for side in [c.src, c.dst] {
                match side {
                    Side::None => return Err(R3_NONE),
                    Side::InPlace => return Err(R3_IN_PLACE),
                    Side::Pc => return Err(R3_PC),
                    Side::System => return Err(R3_SYSTEM),
                    Side::Card => {}
                }
            }
            if !c.lands {
                return Err(R3_STAYS);
            }
            if c.flights {
                return Err(R3_FLIGHTS);
            }
            if c.heap {
                return Err(R3_HEAP);
            }
            if !c.mapped {
                return Err(R3_MAPPED);
            }
            if c.src_buf == c.dst_buf {
                return Err(R3_ONE_BUFFER);
            }
            for (j, d) in does.iter().enumerate() {
                if j == c.i {
                    continue;
                }
                let behind = j > c.i;
                match *d {
                    Does::Copy { dst: d2, src: s2, len: n, .. } => {
                        let (r, w) = ((s2, s2 + n), (d2, d2 + n));
                        if meet(w, from) || meet(w, to) || behind && meet(r, to) {
                            return Err(R3_OVERLAP);
                        }
                    }
                    Does::Placed { dst: d2, src: s2, len: n } => {
                        let (r, w) = ((s2, s2 + n), (d2, d2 + n));
                        if meet(w, from) || meet(w, to) {
                            return Err(R3_WRITTEN);
                        }
                        if behind && meet(r, to) {
                            return Err(R3_READ_BEHIND);
                        }
                    }
                    Does::Fill { src: s2, len: n, .. } if behind && meet((s2, s2 + n), to) => return Err(R3_READ_BEHIND),
                    Does::Read { from: a, to: b, .. } if behind && meet((a, b), to) => return Err(R3_READ_BEHIND),
                    Does::Refresh { shadow, from: a, to: b } if behind && shadow != c.dst_copy && meet((a, b), to) => {
                        return Err(R3_REFRESHED);
                    }
                    _ => {}
                }
            }
            if texture(dst, len) {
                return Err(R3_TEXTURE);
            }
            if written_bufs.contains(&c.src_buf) || read_bufs.contains(&c.dst_buf) {
                return Err(R3_BUFFERS);
            }
            Ok(())
        })();
        if why.is_ok() {
            read_bufs.push(c.src_buf);
            written_bufs.push(c.dst_buf);
        }
        out.push(why);
    }
    out
}

/// Since the last line ([`log3`]): copies [`three`] did on the card and their bytes, those it
/// looked at, and the frames counted; why the others were left to the CPU.
static THREE: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];
static THREE_REFUSED: Mutex<Vec<(&'static str, u64)>> = Mutex::new(Vec::new());

fn count3(why: &'static str) {
    let mut all = THREE_REFUSED.lock().unwrap_or_else(|e| e.into_inner());
    match all.iter_mut().find(|(w, _)| std::ptr::eq(*w, why)) {
        Some((_, n)) => *n += 1,
        None => all.push((why, 1)),
    }
}

thread_local! {
    /// Why the last [`Host::card_steps`] of this thread took nothing, or took what it did.
    static WHY: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") };
}

fn said(why: &'static str) {
    WHY.with(|w| w.set(why));
}

/// Why this thread's last [`Host::card_steps`] left what it did to the CPU.
pub(super) fn last_why() -> &'static str {
    WHY.with(std::cell::Cell::get)
}

/// The title copies and fills of `runs` that read a host copy the card owns (`crate::poolheap`,
/// `DARNER_POOL_OWNED=1`) and that `own` does not take: done by the CPU out of stale title
/// memory. Counted with `why`, for the alias pool's line. Changes nothing.
pub(super) fn owned_left(runs: &[&HostList], own: Option<&Taken>, why: &'static str) {
    let mut n = 0;
    for list in runs {
        for (i, step) in list.deferred().copies.iter().enumerate() {
            let (src, len) = match *step {
                Step::Copy(_, src, len) | Step::Fill(_, src, len, _) => (src, len),
                _ => continue,
            };
            if len == 0 || !crate::poolheap::holds(src as u64, len as u64) || own.is_some_and(|t| t.takes(list, i)) {
                continue;
            }
            if crate::shadow::peek(src as u64, len as u64).is_some_and(|s| s.owned()) {
                n += 1;
            }
        }
    }
    crate::poolheap::left_to_cpu(why, n);
}

/// Every 600 frames: what [`three`] did and left (totals over those frames).
fn log3(frames: f64) {
    const EVERY: u64 = 600;
    let seen = THREE[3].fetch_add(frames.round() as u64, Ordering::Relaxed) + frames.round() as u64;
    if seen < EVERY {
        return;
    }
    THREE[3].store(0, Ordering::Relaxed);
    let [done, bytes, looked] = [0, 1, 2].map(|i| THREE[i].swap(0, Ordering::Relaxed));
    let refused = std::mem::take(&mut *THREE_REFUSED.lock().unwrap_or_else(|e| e.into_inner()));
    let why: Vec<String> = refused.iter().map(|(why, n)| format!("{n} {why}")).collect();
    // (Taken by the plan, then left with their submission when it was refused whole: a
    // refusal named on the submissions' line, or the list or buffer of ours not had.)
    let whole = looked.saturating_sub(done + refused.iter().map(|(_, n)| n).sum::<u64>());
    tracing::info!(
        "buffer copies on the card (DARNER_CARD_STEPS=3), in the last {seen} frames: {done} of {looked} looked at, {:.1} MB, \
         not copied in title memory, refreshed or sent; left to the CPU: {whole} with their submission, {}",
        bytes as f64 / 1e6,
        if why.is_empty() { "no other".to_string() } else { why.join("; ") },
    );
}

/// Where a side of a copy of `len` bytes at `at` is, for [`three`], and its host copy if that
/// holds all of it. Looked up, never made.
fn side3(at: usize, len: usize) -> (Side, Option<Arc<Shadow>>) {
    let Some(shadow) = crate::shadow::peek(at as u64, len as u64) else {
        return (Side::None, None);
    };
    let (start, n) = shadow.span();
    if (at as u64) < start || (at + len) as u64 > start + n {
        return (Side::None, None);
    }
    let side = if shadow.in_place() {
        Side::InPlace
    } else if !shadow.carded() {
        Side::Pc
    } else if !shadow.card_in_vram() {
        Side::System
    } else {
        Side::Card
    };
    (side, Some(shadow))
}

/// Records [`three`]'s copies (destination buffer and offset, source buffer and offset, bytes)
/// into `list` (open), after whatever it holds: every buffer in the common state before and
/// after, what shaders of earlier lists wrote to them seen first.
fn record3(list: &ID3D12GraphicsCommandList, copies: &[(&ID3D12Resource, u64, &ID3D12Resource, u64, u64)]) {
    if copies.is_empty() {
        return;
    }
    let common = D3D12_RESOURCE_STATE_COMMON;
    let (source, dest) = (D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST);
    let mut sources: Vec<&ID3D12Resource> = Vec::new();
    let mut dests: Vec<&ID3D12Resource> = Vec::new();
    for &(to, _, from, _, _) in copies {
        if !sources.iter().any(|b| b.as_raw() == from.as_raw()) {
            sources.push(from);
        }
        if !dests.iter().any(|b| b.as_raw() == to.as_raw()) {
            dests.push(to);
        }
    }
    let before: Vec<D3D12_RESOURCE_BARRIER> = sources
        .iter()
        .map(|b| transition(b, common, source))
        .chain(dests.iter().map(|b| transition(b, common, dest)))
        .collect();
    let after: Vec<D3D12_RESOURCE_BARRIER> = sources
        .iter()
        .map(|b| transition(b, source, common))
        .chain(dests.iter().map(|b| transition(b, dest, common)))
        .collect();
    // SAFETY: an open list; live buffers ([`pick3`]: no buffer is both a source and a
    // destination here), the ranges inside them.
    unsafe {
        let uav = crate::host::scoped_uav_barriers(sources.iter().copied().chain(dests.iter().copied()));
        if !uav.is_empty() {
            crate::barstat::rb(list, &uav);
        }
        crate::barstat::rb(list, &before);
        for &(to, at, from, offset, len) in copies {
            if !crate::gpuskip::skip(crate::gpuskip::Class::OursCopies) {
                list.CopyBufferRegion(to, at, from, offset, len);
            }
        }
        crate::barstat::rb(list, &after);
    }
}

/// Whether a copy at its place in a list ([`place`]) is only in the way of
/// what is done on the card in front of the lists if that stands behind it in
/// them (`DARNER_PLACED_ORDER=0` restores checking anywhere in the submission),
/// and a submission where it does is cut behind the copy's list ([`cut_for`]).
///
/// The fills of constant buffers read the title's ring (7,500 a frame in the
/// opening), and one copy of a few hundred bytes a frame writes into it at its
/// place in a list. The whole submission was refused for it, and stood 40 to
/// 60 ms until the flights had landed (run n19).
fn placed_order() -> bool {
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    if let Some(on) = crate::ab::pick("DARNER_PLACED_ORDER") {
        return on;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_PLACED_ORDER").is_none_or(|v| v != "0"))
}

/// Whether a fill behind a copy at its place in a list that reads only bytes the copy writes is
/// done on the card out of the bytes the copy reads (`DARNER_PLACED_READS=1`; off: the
/// submission is refused for it, [`BEHIND_PLACED`], and waits until the flights have landed).
///
/// In the boat cutscene of the opening this was the one reason submissions were refused for:
/// 0.2 to 0.5 of them a frame, each a wait of about 30 ms for the card, 9 to 14 ms of every
/// frame of the submitting thread (runs v2q and cloud4, 2026-11-27, RTX 4070 SUPER: 37.9 ms a
/// frame where the title asks for 33.3).
fn placed_reads() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("DARNER_PLACED_READS"))
}

/// Whether a fill behind a copy at its place in a list that reads only bytes
/// the copy writes is given them directly from the copy's destination host
/// copy on the card (`DARNER_PLACED_FILLS=1`, which takes [`placed_order`]
/// with it; off by default: falls back to [`placed_reads`] or waits for the
/// flights, as before).
///
/// Unlike [`placed_reads`], this does not copy from the placed copy's source
/// ahead of the lists: it points the fill's own constant-buffer descriptor
/// slot at the destination shadow on the card, behind the copy's
/// `wait_for_all` barrier (`place.rs`). That avoids an extra GPU copy and
/// also handles placed copies whose source has no host copy on the card.
/// On an RTX 3060 12 GB (Series X, 1440p) this reduced card-steps refusals
/// from 0.8-1.0 to 0.00 per frame, `waiting_flights` from 72 ms to 0.1 ms,
/// and median frametime from 192.6 ms to 100.8 ms.
fn placed_fills() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("DARNER_PLACED_FILLS"))
}

/// Whether stage 2 refuses the card's steps when a copy at its place would take its source
/// under a flight's writes, or leave title memory without its bytes for a step that reads
/// them there (`DARNER_PLACED_SOURCE_GUARD=1`, off: not yet shown to change a run, #288).
fn placed_source_guard() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("DARNER_PLACED_SOURCE_GUARD"))
}

/// Fills of `does` that stand behind a copy at its place, read nothing but bytes it writes and
/// would have to be done on the card (flights write what the copy reads or writes, or what
/// the fill reads): they are made to read the same bytes where the copy takes them from.
/// Returns how many.
///
/// A fill done on the card is done in front of all the lists, the copy at its place in one:
/// the fill would read the destination as it was before the copy. What the copy puts there
/// is its source as the submission finds it (so the CPU does it too, when the submission
/// waits: [`place::Placed`] puts the source's bytes into title memory, the fill reads them
/// there), and that the card holds in front of the lists.
///
/// Left as it is, and refused as before: a fill that reads more than the copy wrote, one
/// whose memory cannot be given bytes on the card, and one with a buffer copy between the
/// copy at its place and itself that writes what either of them reads.
fn read_behind_placed(does: &mut [Does], written: &[(usize, usize)]) -> usize {
    let placed: Vec<(usize, (usize, usize), usize)> = does
        .iter()
        .enumerate()
        .filter_map(|(i, d)| match *d {
            Does::Placed { dst, src, len } => Some((i, (dst, dst + len), src)),
            _ => None,
        })
        .collect();
    if placed.is_empty() {
        return 0;
    }
    let mut moved = 0;
    for i in 0..does.len() {
        let Does::Fill { src, len, asked, to: true, slot } = does[i] else {
            continue;
        };
        // From the fill back: each copy at its place whose bytes it reads (a copy may read
        // what one ahead of it wrote).
        let (mut at, mut before, mut waits) = (src, i, asked);
        let found = loop {
            let Some(&(p, to, from)) = placed.iter().rev().find(|&&(p, to, _)| p < before && meet(to, (at, at + len))) else {
                break before < i;
            };
            let copies = &does[p + 1..before];
            let between =
                |range: (usize, usize)| copies.iter().any(|d| matches!(*d, Does::Copy { dst, len: n, .. } if meet((dst, dst + n), range)));
            if at < to.0 || at + len > to.1 || between((at, at + len)) {
                break false;
            }
            waits |= touches(written, to.0, to.1) || touches(written, from, from + (to.1 - to.0));
            (at, before) = (from + (at - to.0), p);
            if between((at, at + len)) {
                break false;
            }
        };
        // (Nothing in the air writes any of it: title memory has the copy's bytes, the CPU's
        // fill reads them there.)
        if found && waits {
            does[i] = Does::Fill { src: at, len, asked: true, to: true, slot };
            moved += 1;
        }
    }
    if moved > 0 {
        DONE[4].fetch_add(moved as u64, Ordering::Relaxed);
    }
    moved
}

/// Why a submission whose fills read where a copy at its place does ([`read_behind_placed`]) is
/// refused all the same.
const PLACED_READER: &str = "a step other than a fill done on the card reads what a copy at its place writes";

/// Whether a step reads the destination of a copy at its place whose source or destination
/// flights may write: title memory does not hold that copy's bytes until they have landed
/// (`place::Placed`), so a texture, expanded vertices, a buffer copy or a fill that reads them
/// there reads what was there before. Without [`read_behind_placed`] the fills behind the copy
/// had the submission refused, and it waited; with them out of the way nothing did.
/// Seen as one character's skin drawn as coloured noise for some seconds in the opening (runs
/// d1 and rel2b of 2026-11-27, not in v5q and v6q with the same switches).
fn placed_read_on_cpu(does: &[Does], written: &[(usize, usize)]) -> bool {
    does.iter().enumerate().any(|(p, d)| {
        let Does::Placed { dst, src, len } = *d else {
            return false;
        };
        if !touches(written, src, src + len) && !touches(written, dst, dst + len) {
            return false;
        }
        let to = (dst, dst + len);
        does.iter().enumerate().any(|(i, r)| match *r {
            Does::Read { from, to: end, .. } => meet((from, end), to),
            Does::Copy { src, len: n, .. } | Does::Fill { src, len: n, .. } => meet((src, src + n), to),
            Does::Placed { src, len: n, .. } => i != p && meet((src, src + n), to),
            _ => false,
        })
    })
}

/// Why [`Host::take_steps`] refuses for [`placed_source_written`].
const PLACED_SOURCE: &str = "a copy at its place takes its source on the CPU where flights may write";

/// Whether a copy at its place in `runs` takes its source's bytes on the CPU (into its
/// list's upload memory, `place::Placed::prepare`) where flights may write (`written`):
/// [`place::Waits::Yes`], what `late_blocked` waits for. Steps on the card leave copies at
/// their place to the CPU, so without the wait the card copies what was there before and the
/// landing puts it into title memory as the card's.
fn placed_source_written(written: &[(usize, usize)], runs: &[&HostList]) -> bool {
    runs.iter().any(|list| {
        list.deferred()
            .copies
            .iter()
            .any(|step| matches!(step, Step::Placed(p) if matches!(p.waits(written), place::Waits::Yes)))
    })
}

/// Why [`plan`] refuses for [`place`].
const BEHIND_PLACED: &str = "a copy at its place in a list writes what it reads, or reads or writes what it writes";

/// The bytes of our buffer between reading and writing: what one submission
/// may do this way (each place read once, however many fills take it).
const BETWEEN: u64 = 4 << 20;

/// The most steps of a submission done this way.
const MOST: usize = 12288;

/// The most bytes between two places of one host copy read by one copy into
/// the buffer between (`DARNER_CARD_STEPS_JOIN`, off when unset or zero).
///
/// A frame's 2,000-5,000 fills of constant buffers read some hundreds of
/// bytes each out of the title's ring, one after the other. The gaps are
/// copied into our buffer too, where no step reads them. The existing
/// refresh of the host copy already covers those gaps.
fn join_gap() -> usize {
    static GAP: OnceLock<usize> = OnceLock::new();
    *GAP.get_or_init(|| std::env::var("DARNER_CARD_STEPS_JOIN").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0))
}

/// A range of a host copy that steps read, and where it goes in the buffer
/// between ([`lay_out`]).
#[derive(Clone, Copy, Debug, Default)]
struct Place {
    /// The host copy, by its address.
    from: usize,
    src: usize,
    len: usize,
    level: u32,
    /// Read through a descriptor slot: a constant buffer view, whose address
    /// must lie on 256 bytes.
    slot: bool,
    at: u64,
}

/// One copy into the buffer between: of the host copy that place `first`
/// reads, `[src, src + len)` to `at`.
#[derive(Debug)]
struct Span {
    first: usize,
    src: usize,
    len: usize,
    level: u32,
    at: u64,
}

/// Lays out the places in the buffer between (sets their `at`) and returns
/// the copies that bring them there: the places of one host copy and level
/// in address order, one copy for each run whose gaps are at most `gap`
/// bytes. A place in a run lies as far from the run's start as its address
/// does, and a run starts at an offset that is its address's modulo 256, so
/// a place on 256 bytes in title memory is on 256 bytes here too. A place
/// read by a slot whose address is not on 256 bytes gets a copy of its own
/// at an offset on 256 bytes, as every place did with no joining (`gap` 0
/// keeps that for all).
fn lay_out(places: &mut [Place], gap: usize) -> Vec<Span> {
    let mut order: Vec<usize> = (0..places.len()).collect();
    if gap > 0 {
        order.sort_by_key(|&i| (places[i].from, places[i].level, places[i].src));
    }
    let mut spans: Vec<Span> = Vec::new();
    // Whether the last span takes more places.
    let mut open = false;
    let mut end = 0u64;
    for i in order {
        let p = places[i];
        let mirrored = gap > 0 && (!p.slot || p.src.is_multiple_of(256));
        let joins = open
            && mirrored
            && spans.last().is_some_and(|s| {
                places[s.first].from == p.from && s.level == p.level && p.src.saturating_sub(s.src + s.len) <= gap
            });
        if joins {
            let s = spans.last_mut().unwrap_or_else(|| unreachable!());
            s.len = s.len.max(p.src + p.len - s.src);
            places[i].at = s.at + (p.src - s.src) as u64;
            end = end.max(s.at + s.len as u64);
        } else {
            let base = end.next_multiple_of(256);
            let at = if mirrored { base + (p.src % 256) as u64 } else { base };
            places[i].at = at;
            spans.push(Span { first: i, src: p.src, len: p.len, level: p.level, at });
            end = at + p.len as u64;
            open = mirrored;
        }
    }
    spans
}

/// How a fill's bytes get where its list reads them, if the card brings
/// them.
#[derive(Clone)]
pub(super) enum FillTo {
    /// A descriptor slot that shows the fill's memory, and nothing else does
    /// (title heap, slot): it is made to show our buffer instead.
    Slot(usize, u32),
    /// A buffer the card can write, and the byte offset in it.
    Buffer(ID3D12Resource, u64),
}

/// Title memory something in the air writes: the host copy it goes through
/// (`None`: none, the bytes reach title memory when the flight lands), from,
/// to, and whether it is the destination of a copy done here.
pub(super) struct Writer {
    shadow: Option<Arc<Shadow>>,
    from: usize,
    to: usize,
    copy: bool,
}

impl Writer {
    /// The title memory it writes: from, to.
    pub(super) fn range(&self) -> (usize, usize) {
        (self.from, self.to)
    }
}

/// What `items` of the line write.
pub(super) fn writers(items: &[Late]) -> Vec<Writer> {
    let mut out = Vec::new();
    for item in items {
        match item {
            Late::Run(flight) => {
                for (shadow, ranges) in &flight.back {
                    out.extend(ranges.iter().map(|&(from, to)| Writer {
                        shadow: Some(shadow.clone()),
                        from,
                        to,
                        copy: false,
                    }));
                }
                for &i in &flight.order {
                    for &(_, at, shape) in &flight.lists[i].host().deferred().backs {
                        out.push(Writer {
                            shadow: None,
                            from: at,
                            to: at + shape.guest_bytes(),
                            copy: false,
                        });
                    }
                }
                out.extend(flight.texture_back_ranges.iter().map(|&(from, to)| Writer {
                    shadow: None,
                    from,
                    to,
                    copy: false,
                }));
                out.extend(flight.own.iter().flat_map(Taken::copied));
            }
            Late::Write(at, _, bytes) => out.push(Writer {
                shadow: None,
                from: *at,
                to: *at + *bytes,
                copy: false,
            }),
            Late::Signal(..) => {}
        }
    }
    out
}

/// The destinations of copies done here that have not landed.
pub(super) fn copies(line: &Line) -> Vec<Writer> {
    if stage() < 2 {
        return Vec::new();
    }
    let flying = line.line.iter().filter_map(|l| match l {
        Late::Run(flight) => flight.own.as_ref(),
        _ => None,
    });
    let landing = line.landing.iter().filter(|w| w.copy).map(|w| Writer {
        shadow: w.shadow.clone(),
        ..*w
    });
    flying.flat_map(Taken::copied).chain(landing).collect()
}

/// Whether `runs` refresh another host copy of a destination in `copies`,
/// or read it in a step that flights are not waited for otherwise
/// (`Step::Host`): that reads title memory, where the copy is not yet.
pub(super) fn copied_read(copies: &[Writer], runs: &[&HostList]) -> bool {
    copied_reads(copies, runs, None, Forwarding { copies: false, pools: pool_forward_on() }).is_some()
}

/// Whether a step of `runs` that `own` does not take (all of them without `own`) reads or writes
/// title memory in a pool of card memory the CPU maps (`DARNER_REBAR_POOLS=1`) that a copy of an
/// earlier submission done on the card into the pool ([`To::Pool`]; in `copies` as a writer
/// with no host copy) writes and that has not landed. The submission then waits for those
/// flights before its steps are done, as for any other read of what flights write.
///
/// Why: such a copy declares no write (the pool is the title's memory itself), so nothing else
/// holds the submission up. Left to the CPU, a fill out of the pool goes through
/// `crate::rebar_pool::read_via_card`, on a queue of its own that the submission's queue does
/// not order: it may read the pool before the copy has run there. A buffer copy or a texture's
/// upload reads it on the CPU, and a buffer copy that writes there would be overwritten when the
/// earlier copy runs (the roadmap's open problem 4, `docs/roadmap-plan.md`). Steps `own` takes
/// are done on the card behind the flights, in queue order: no wait for those.
///
/// `DARNER_REBAR_COPY_WAIT=0` leaves it out (never true), as before, to tell its waits apart in
/// a run.
pub(super) fn pool_copy_read(copies: &[Writer], runs: &[&HostList], own: Option<&Taken>) -> bool {
    if copies.is_empty() || !crate::toggled!("DARNER_REBAR_COPY_WAIT") {
        return false;
    }
    let pooled: Vec<(usize, usize)> = copies.iter().filter(|w| w.copy && w.shadow.is_none()).map(|w| (w.from, w.to)).collect();
    if pooled.is_empty() {
        return false;
    }
    runs.iter().any(|list| {
        list.deferred().copies.iter().enumerate().any(|(i, step)| {
            let touched = match step {
                &Step::Copy(dst, src, len) => [(src, src + len), (dst, dst + len)],
                &Step::Fill(_, src, len, _) => [(src, src + len), (0, 0)],
                Step::Texture(staging) => {
                    let (at, len) = staging.memory();
                    [(at, at + len), (0, 0)]
                }
                _ => return false,
            };
            touched.iter().any(|&r| r.0 < r.1 && pooled.iter().any(|&p| meet(p, r))) && own.is_none_or(|own| !own.takes(list, i))
        })
    })
}

/// Whether a copy done on the card that has not landed is refreshed through
/// another host copy (`DARNER_CARD_FORWARD=1`; off by default): the bytes
/// are copied on the card from the host copy the copy wrote into the other
/// one, in the list in front of the submission ([`Forward`]), and the
/// submission does not wait for the copy's flight.
///
/// Why: such a refresh was the first reason submissions waited for
/// flights in play (the fill at +0x50 that came first in the submission
/// was named for it).
///
/// Why that is what the CPU would have read after the wait. The other
/// host copy is brought up to date on the CPU while the submission is
/// prepared, from title memory, where the copy is not yet. Our list runs
/// after the copy's flight on the queue and before the submission's lists,
/// and puts the copy's bytes over it; after the landing title memory holds
/// the same bytes. Nothing is declared written there: what the CPU knows of
/// the other host copy is older than what it holds, and its next refresh
/// after the landing finds title memory changed and copies the same bytes,
/// or finds nothing and leaves them. A later submission that refreshes it
/// before the copy has landed gets the same done again. Not: a host copy in
/// the card's memory (its CPU side goes up apart from our list), title
/// memory in place, or a range shaders of a flight may be writing in the
/// other host copy (the old wait).
fn forward_on() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("DARNER_CARD_FORWARD") {
        return on;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("DARNER_CARD_FORWARD"))
}

/// The same for a copy into a pool of card memory (`DARNER_REBAR_POOLS=1`,
/// `DARNER_CARD_STEPS_IN_PLACE=1`; `DARNER_POOL_FORWARD=1`, off by default).
/// Such a copy has no host copy: the pool's own buffer holds its bytes, so
/// they are copied from there into the other host copy ([`Src::Pool`]).
///
/// Why: with the copies into pools done on the card, a later submission that
/// refreshed another host copy over their bytes was refused ([`REFRESHED`])
/// and its thread waited for the copies' flight.
///
/// Why that is what the CPU would have read after the wait: as for
/// [`forward_on`]. The other host copy is not in the card's memory (system
/// memory the CPU writes): its refresh is done by the CPU while the
/// submission is prepared, from title memory, where the pool copy is not yet.
/// Our list runs on the queue after the pool copy's flight, which wrote the
/// pool through its destination buffer (the all-resources barrier first
/// orders that against our read through the pool's other buffer), and before
/// the submission's lists, and puts the pool's bytes `[at, end)` over the
/// host copy; after the landing title memory holds the same bytes. Nothing is
/// declared written. A later submission that refreshes it before the landing
/// gets the same done again. Not: a host copy in the card's memory, in place,
/// or one a flight's shaders may write in that range (all refused as before),
/// nor a writer that is no copy done here (a read-back, a value).
fn pool_forward_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::toggled!("DARNER_POOL_FORWARD"))
}

/// Which of the forwards are on.
#[derive(Clone, Copy)]
struct Forwarding {
    /// From the host copy a copy wrote ([`forward_on`]).
    copies: bool,
    /// From a pool ([`pool_forward_on`]).
    pools: bool,
}

impl Forwarding {
    fn current() -> Self {
        Forwarding { copies: forward_on(), pools: pool_forward_on() }
    }

    fn any(self) -> bool {
        self.copies || self.pools
    }
}

/// Where the bytes of a writer come from when a refresh of another host copy
/// is given them on the card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Brought {
    Copy,
    Pool,
}

/// Where a refresh is given its bytes from (`None`: the submission is
/// refused as before). `target`: the refreshed host copy may be written on
/// the card (nothing of it is touched, or it is not carded, in place or
/// written by the CPU meanwhile); `shadow`: the writer goes through a host
/// copy; `copy`: it is a copy done here; `in_pool`: its bytes lie in a pool.
fn forward_from(how: Forwarding, target: bool, shadow: bool, copy: bool, in_pool: impl FnOnce() -> bool) -> Option<Brought> {
    if !target {
        return None;
    }
    if shadow {
        return how.copies.then_some(Brought::Copy);
    }
    (how.pools && copy && in_pool()).then_some(Brought::Pool)
}

/// A copy of an earlier flight brought on the card from the host copy it
/// wrote (or from the pool it wrote into: [`pool_forward_on`]) into another
/// that the submission refreshes ([`forward_on`]): title memory `[at, end)`.
pub(super) struct Forward {
    from: Src,
    to: Arc<Shadow>,
    at: usize,
    end: usize,
}

/// What [`copied_reads`] found in the way: whether by a step that reads on
/// the CPU, the span of the host copy the copy wrote, and the span of the
/// one refreshed (none for a read on the CPU).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Seen {
    host: bool,
    copy: (u64, u64),
    other: (u64, u64),
}

/// Why a submission is refused for [`Seen`].
const REFRESHED: &str = "a copy done on the card is refreshed through another host copy";
const READ_ON_CPU: &str = "a copy done on the card is read on the CPU by a step of ours (rectangle vertices, movie planes)";

impl Seen {
    fn why(&self) -> &'static str {
        if self.host { READ_ON_CPU } else { REFRESHED }
    }

    /// The same with both spans, once for each.
    #[cfg(feature = "diagnostics")]
    fn named(&self) -> &'static str {
        static NAMED: Mutex<Option<std::collections::HashMap<Seen, &'static str>>> = Mutex::new(None);
        let mut named = NAMED.lock().unwrap_or_else(|e| e.into_inner());
        let named = named.get_or_insert_with(Default::default);
        if let Some(why) = named.get(self) {
            return why;
        }
        if named.len() >= 256 {
            return self.why();
        }
        let (start, len) = self.copy;
        let why = if self.host {
            format!("{READ_ON_CPU}; the copy into {start:#x}+{len:#x}")
        } else {
            let (other, other_len) = self.other;
            format!("{REFRESHED}; the copy into {start:#x}+{len:#x}, the one refreshed {other:#x}+{other_len:#x}")
        };
        let why: &'static str = Box::leak(why.into_boxed_str());
        named.insert(*self, why);
        why
    }
}

/// [`copied_read`]: the first such read. With `forwards` a refresh that can
/// be given the copy's bytes on the card ([`forward_on`], [`pool_forward_on`]
/// by `how`) is not one, and is added to them.
fn copied_reads(
    copies: &[Writer],
    runs: &[&HostList],
    mut forwards: Option<&mut Vec<Forward>>,
    how: Forwarding,
) -> Option<Seen> {
    if copies.is_empty() {
        return None;
    }
    let span = |w: &Writer| w.shadow.as_ref().map_or((0, 0), |s| s.span());
    for list in runs {
        for step in list.deferred().copies.iter() {
            match step {
                Step::Refresh(shadow, at, len) => {
                    for w in copies.iter().filter(|w| meet((w.from, w.to), (*at, *at + *len))) {
                        if w.shadow.as_ref().is_some_and(|s| Arc::ptr_eq(s, shadow)) {
                            continue;
                        }
                        let (start, size) = shadow.span();
                        let (from, to) = (w.from.max(*at).max(start as usize), w.to.min(*at + *len).min((start + size) as usize));
                        // A copy in place in the pool itself ([`pool_forward_on`]): its refresh
                        // reads nothing on the CPU (`Shadow::update_ranges`, `refresh_as`), and the
                        // lists read the pool on the card, behind the copy's flight, whose card-steps
                        // list ends with the pool's barrier (`pool_done`). Nothing to bring, nothing
                        // to wait for, on every path that asks (also without forwards).
                        if how.pools
                            && w.shadow.is_none()
                            && w.copy
                            && shadow.backing() == Some(crate::inplace::PlacementBacking::RebarPool)
                            && crate::rebar_pool::contains(w.from as u64, (w.to - w.from) as u64)
                        {
                            if forwards.is_some() {
                                POOL_IN_PLACE.fetch_add(1, Ordering::Relaxed);
                            }
                            continue;
                        }
                        if let Some(forwards) = forwards.as_deref_mut() {
                            let target =from >= to || (!shadow.carded() && !shadow.in_place() && !shadow.writes_pending_in(from, to));
                            let brought = forward_from(how, target, w.shadow.is_some(), w.copy, || {
                                crate::rebar_pool::contains(w.from as u64, (w.to - w.from) as u64)
                            });
                            let source = match (brought, &w.shadow) {
                                (Some(Brought::Copy), Some(copy)) => Some(Src::Copy(copy.clone())),
                                (Some(Brought::Pool), _) if from >= to => None,
                                (Some(Brought::Pool), _) => {
                                    crate::rebar_pool::buffer_of(from, to - from).map(|(buffer, base)| Src::Pool(buffer, base))
                                }
                                _ => None,
                            };
                            if let Some(source) = source {
                                if from < to {
                                    forwards.push(Forward {
                                        from: source,
                                        to: shadow.clone(),
                                        at: from,
                                        end: to,
                                    });
                                }
                                continue;
                            }
                            // (Nothing to give, whatever it comes from.)
                            if brought.is_some() && from >= to {
                                continue;
                            }
                            // Why it is refused, by the first condition that fails ([`log`]).
                            let why = if w.shadow.is_some() {
                                0
                            } else if !w.copy {
                                1
                            } else if !crate::rebar_pool::contains(w.from as u64, (w.to - w.from) as u64) {
                                2
                            } else if shadow.carded() {
                                3
                            } else if shadow.in_place() {
                                4
                            } else if shadow.writes_pending_in(from, to) {
                                5
                            } else if brought.is_none() {
                                6
                            } else {
                                7
                            };
                            REFUSED_WHY[why].fetch_add(1, Ordering::Relaxed);
                        }
                        return Some(Seen {
                            host: false,
                            copy: span(w),
                            other: (start, size),
                        });
                    }
                }
                Step::Host(_, (from, to)) => {
                    if let Some(w) = copies.iter().find(|w| meet((w.from, w.to), (*from, *to))) {
                        return Some(Seen {
                            host: true,
                            copy: span(w),
                            other: (0, 0),
                        });
                    }
                }
                Step::Plane((at, len), _) => {
                    if let Some(w) = copies.iter().find(|w| meet((w.from, w.to), (*at, at.saturating_add(*len)))) {
                        return Some(Seen {
                            host: true,
                            copy: span(w),
                            other: (0, 0),
                        });
                    }
                }
                _ => {}
            }
        }
    }
    None
}

/// Since the last frame-rate line: submissions refused for a copy done on
/// the card refreshed through another host copy, for one read on the CPU;
/// copies brought into another host copy ([`forward_on`]), their bytes.
/// Those brought from a pool ([`pool_forward_on`]) are counted apart, their
/// bytes too.
static COPIED: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];
/// Since the last line: refreshes of another host copy over a copy done on the card that were
/// not brought on the card, by why (`copied_reads`, only where forwards are asked for).
static POOL_IN_PLACE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// (Above: such refreshes of a copy in place in the pool itself, which need nothing.)
static REFUSED_WHY: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];

/// What a step of a submission does to title memory, as the plan sees it.
/// `asked`: flights in the air stop it from being done on the CPU now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Does {
    Copy { dst: usize, src: usize, len: usize, asked: bool },
    /// `to`: its memory can be given the bytes on the card; `slot`: through a
    /// descriptor slot (`FillTo::Slot`, needed by [`served_fills`]).
    Fill { src: usize, len: usize, asked: bool, to: bool, slot: bool },
    /// Another read on the CPU (a texture, vertices expanded).
    Read { from: usize, to: usize, asked: bool },
    /// A refresh of a host copy (named by its address).
    Refresh { shadow: usize, from: usize, to: usize },
    /// A copy that its list does on the card ([`place`]).
    Placed { dst: usize, src: usize, len: usize },
    /// Anything, anywhere.
    Run,
}

fn meet(a: (usize, usize), b: (usize, usize)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

/// The bytes `d` reads and writes as a copy or a fill (empty ranges for
/// what it does not).
fn reads_writes(d: &Does) -> Option<((usize, usize), (usize, usize))> {
    match *d {
        Does::Copy { dst, src, len, .. } => Some(((src, src + len), (dst, dst + len))),
        Does::Fill { src, len, .. } => Some(((src, src + len), (0, 0))),
        _ => None,
    }
}

fn touched(ranges: &[(usize, usize)], r: (usize, usize)) -> bool {
    touches(ranges, r.0, r.1)
}

/// The steps of `does` (by place) to be done on the card, in order, each
/// with its level; or why not. All that are asked for, and every copy and
/// fill that is in the way of one that is done there: it writes what that
/// one reads or writes, or reads what it writes, whichever comes first. So
/// what is left on the CPU writes none of their bytes, and reads of them
/// only what a taken copy has not been told to write yet: bytes a step
/// ahead of it reads, in title memory as it is.
///
/// `behind`: for [`BEHIND_PLACED`], the copy at its place and the first step
/// behind it that is in its way.
///
/// Steps of a level are done together, every read before every write; a
/// step that writes what an earlier one reads or writes, or reads what it
/// writes, is of a higher level. Our list does them level by level.
///
/// With `serve` ([`placed_fills`]) also the taken fills behind a copy at its
/// place that read only bytes it writes, as `(fill, copy)` in `served`: such
/// a fill is left out of what is done in front of the lists and is in no
/// copy's way. The copy is the last one ahead of the fill that writes any of
/// its bytes, and nothing else behind the copy reads its bytes on the CPU.
/// The caller leaves served fills to the CPU no more than taken ones.
fn plan_with(
    does: &[Does],
    stage: u32,
    by_order: bool,
    serve: bool,
    behind: &mut Option<(usize, usize)>,
    served: &mut Vec<(usize, usize)>,
) -> Result<Vec<(usize, u32)>, &'static str> {
    let takes = |d: &Does| match *d {
        Does::Copy { .. } if stage < 2 => Err("a buffer copy (DARNER_CARD_STEPS=2 does it on the card)"),
        Does::Fill { to: false, .. } => Err("a fill of memory the card cannot be given the bytes of"),
        _ => Ok(()),
    };
    let mut taken = vec![false; does.len()];
    let (mut read, mut written) = (Vec::new(), Vec::new());
    let mut more = Vec::new();
    for (i, d) in does.iter().enumerate() {
        match *d {
            Does::Run => return Err("a step of ours runs"),
            Does::Read { asked: true, .. } => return Err("a texture reads it"),
            Does::Copy { asked: true, .. } | Does::Fill { asked: true, .. } => more.push(i),
            _ => {}
        }
    }
    while !more.is_empty() {
        // (Joined once for the round: one by one the 2,800 fills of a frame
        // sorted the ranges each time, 16 ms of the submitting thread.)
        let (mut reads, mut writes) = (Vec::new(), Vec::new());
        for i in std::mem::take(&mut more) {
            takes(&does[i])?;
            taken[i] = true;
            if let Some((r, w)) = reads_writes(&does[i]) {
                if w.0 < w.1 && meet(r, w) {
                    return Err("a copy onto itself");
                }
                reads.push(r);
                writes.push(w);
            }
        }
        join_ranges(&mut read, reads);
        if writes.iter().any(|w| w.0 < w.1) {
            join_ranges(&mut written, writes);
        }
        if taken.iter().filter(|t| **t).count() > MOST {
            return Err("too many steps depend on it");
        }
        for (i, d) in does.iter().enumerate() {
            // A fill that cannot be taken is looked at below.
            if taken[i] || matches!(d, Does::Fill { to: false, .. }) {
                continue;
            }
            if let Some((r, w)) = reads_writes(d)
                && (touched(&written, r) || touched(&written, w) || touched(&read, w))
            {
                more.push(i);
            }
        }
    }
    let mut given = vec![false; does.len()];
    if serve {
        served_fills(does, &taken, served);
        for &(i, _) in served.iter() {
            given[i] = true;
        }
    }
    // A copy at its place in a list comes after what is done in front of all
    // of them: as it should after the steps ahead of it, but not after those
    // behind it that read or write its bytes.
    for (p, d) in does.iter().enumerate() {
        if let Does::Placed { dst, src, len } = *d
            && (touched(&read, (dst, dst + len)) || touched(&written, (dst, dst + len)) || touched(&written, (src, src + len)))
        {
            let (to, from) = ((dst, dst + len), (src, src + len));
            let in_the_way = |i: usize| {
                !given[i]
                    && reads_writes(&does[i]).is_some_and(|(r, w)| meet(r, to) || w.0 < w.1 && (meet(w, to) || meet(w, from)))
            };
            let found = (p + 1..does.len()).find(|&i| taken[i] && in_the_way(i));
            *behind = found.map(|i| (p, i));
            if !by_order || found.is_some() {
                return Err(BEHIND_PLACED);
            }
        }
    }
    let order: Vec<usize> = (0..does.len()).filter(|&i| taken[i] && !given[i]).collect();
    // What stays on the CPU and reads what an earlier taken copy writes
    // would read it too early.
    let mut behind: Vec<(usize, usize)> = Vec::new();
    for (i, d) in does.iter().enumerate() {
        if taken[i] {
            if let Some((_, w)) = reads_writes(d)
                && w.0 < w.1
            {
                join_ranges(&mut behind, [w]);
            }
            continue;
        }
        match *d {
            Does::Read { from, to, .. } if touched(&behind, (from, to)) => {
                return Err("a texture or expanded vertices read what it writes");
            }
            Does::Fill { src, len, .. } if touched(&behind, (src, src + len)) => {
                return Err("a fill of memory the card cannot be given the bytes of reads what it writes");
            }
            _ => {}
        }
    }
    let mut out: Vec<(usize, u32)> = Vec::with_capacity(order.len());
    // The copies among them, which alone put others behind them or have to
    // stand behind others.
    let mut copies: Vec<usize> = Vec::new();
    for &i in &order {
        let Some((r, w)) = reads_writes(&does[i]) else {
            continue;
        };
        let writes = w.0 < w.1;
        let mut level = 0;
        // Behind what writes what this reads or writes, and, if this
        // writes, behind what reads it.
        let ahead: Box<dyn Iterator<Item = usize>> =
            if writes { Box::new(0..out.len()) } else { Box::new(copies.iter().copied()) };
        for k in ahead {
            let (j, at): (usize, u32) = out[k];
            let Some((jr, jw)) = reads_writes(&does[j]) else {
                continue;
            };
            if at >= level && (meet(jw, r) || meet(jw, w) || meet(jr, w)) {
                level = at + 1;
            }
        }
        if writes {
            copies.push(out.len());
        }
        out.push((i, level));
    }
    Ok(out)
}

/// For [`plan_with`]: the fills of `does` that are `taken` and read only bytes
/// that the last copy at its place ahead of them writes, as `(fill, copy)`, in
/// `served`. Not by a copy whose bytes something behind it that stays on the
/// CPU reads (including another placed copy that may read from CPU memory):
/// that reads title memory, where the copy's bytes are only after the flights
/// have landed.
fn served_fills(does: &[Does], taken: &[bool], served: &mut Vec<(usize, usize)>) {
    // Each copy at its place: where it stands, what it writes, and whether it
    // can serve. (One or two a submission, against thousands of fills.)
    let placed: Vec<(usize, (usize, usize), bool)> = does
        .iter()
        .enumerate()
        .filter_map(|(p, d)| match *d {
            Does::Placed { dst, len, .. } => Some((p, (dst, dst + len))),
            _ => None,
        })
        .map(|(p, to)| {
            let read_on_cpu = does.iter().enumerate().skip(p + 1).any(|(i, d)| {
                !taken[i]
                    && match *d {
                        Does::Read { from, to: end, .. } => meet((from, end), to),
                        Does::Placed { src, len: n, .. } => meet((src, src + n), to),
                        _ => reads_writes(d).is_some_and(|(r, _)| meet(r, to)),
                    }
            });
            (p, to, !read_on_cpu)
        })
        .collect();
    if !placed.iter().any(|&(.., can)| can) {
        return;
    }
    for (i, d) in does.iter().enumerate() {
        let Does::Fill { src, len, slot: true, .. } = *d else {
            continue;
        };
        let reads = (src, src + len);
        if !taken[i] || len == 0 {
            continue;
        }
        // The last copy at its place ahead of it that writes any of its
        // bytes; one that cannot serve leaves it where it was.
        let last = placed.iter().rev().find(|&&(p, to, _)| p < i && meet(to, reads));
        if let Some(&(p, to, true)) = last
            && to.0 <= reads.0
            && reads.1 <= to.1
        {
            served.push((i, p));
        }
    }
}

/// Whether a refresh of `does` brings a host copy other than `shadow` up to
/// date in `[from, to)`.
fn elsewhere(does: &[Does], shadow: usize, from: usize, to: usize) -> bool {
    does.iter().any(|d| match *d {
        Does::Refresh { shadow: s, from: a, to: b } => s != shadow && meet((a, b), (from, to)),
        _ => false,
    })
}

/// Whether card steps may read a source held by a copy in place whose placed buffer is in card
/// memory (`DARNER_CARD_STEPS_IN_PLACE=1`; off by default): the graphics heap's twin
/// (`DARNER_HEAP_TWIN`) through the placed buffer, a pool of card memory the CPU maps
/// (`DARNER_REBAR_POOLS`) through the pool's whole buffer ([`Src::Pool`]), for a title copy
/// whatever its destination.
///
/// Why: a title copy into a pool whose source is such a copy was refused by [`holder`] (no host
/// copy of its own), and with it the pool fills it was taken along for, about 350 a frame, which
/// then went through `crate::rebar_pool::read_via_card` (about 3 ms of round trips a frame, the
/// roadmap's open problem 2, `docs/roadmap-plan.md`).
///
/// Why the bytes read are the ones the CPU step would have read, or newer:
/// - The twin. The CPU's writes since the last sync are copied up before every host submission
///   is sent (`crate::heap_twin::sync`, on both the sender's path and the submitting thread's),
///   and our list goes to the card in the same call, in front of the submission's lists. A step
///   of ours that wrote title memory forces that sync (`heap_twin::ours`, `wrote_through`). The
///   twin may hold bytes newer than at submission, where the title wrote again since, and holds
///   what earlier flights' shaders wrote there, which the title's side of the heap never gets
///   (`heap_twin`'s risks 1 and 2): the console reads one memory when the GPU runs, so newer is
///   what it would read too, the same argument as for a fill out of a pool ([`fills_in_pools`]).
///   Earlier lists' shader writes through other buffers placed over the twin's heap are waited
///   for by a UAV barrier on all resources at our list's first level ([`PoolSteps::all`]).
/// - A pool: read live, as fills out of pools are.
///
/// Only as a source: a step of ours that wrote into the twin would be overwritten by the next
/// sync and never reach the title's side; a copy over title memory in place is read over the bus
/// and is not asked for here (both still refused, each with its own reason on the frame line).
fn in_place_sources() -> bool {
    crate::toggled!("DARNER_CARD_STEPS_IN_PLACE")
}

/// [`holder`]'s refusal of a copy in place with `backing`, read (`read`) or written, with
/// [`in_place_sources`] as `asked`; `None`: it may serve. (A pool's bytes are read through
/// [`Src::Pool`], never through a placed buffer of it.)
fn in_place_refusal(backing: crate::inplace::PlacementBacking, read: bool, asked: bool) -> Option<&'static str> {
    use crate::inplace::PlacementBacking as B;
    match backing {
        B::HeapTwin if read && asked => None,
        B::HeapTwin if read => Some("its host copy is in the graphics heap's twin (DARNER_CARD_STEPS_IN_PLACE=1 reads it)"),
        B::HeapTwin => Some("it writes the graphics heap's twin (the next sync would overwrite it)"),
        B::RebarPool if read => Some("it reads a pool through a placed buffer, not the pool's own"),
        B::RebarPool => Some("it writes a pool through a placed buffer, not the pool's own"),
        B::TitleMemory => Some("its host copy is title memory in place"),
    }
}

/// The host copy that holds `[from, to)` on the card once what `writers`
/// write is there: the one they all write it through, or without any the
/// one shaders would be given. `read`: a source (a copy in place in card memory may then serve,
/// [`in_place_sources`]), else a destination.
fn holder(writers: &[Writer], from: usize, to: usize, read: bool) -> Result<Arc<Shadow>, &'static str> {
    let mut found: Option<&Arc<Shadow>> = None;
    for w in writers.iter().filter(|w| meet((w.from, w.to), (from, to))) {
        match (&w.shadow, found) {
            (None, _) => return Err("a read-back or a value behind a flight is written there"),
            (Some(s), Some(f)) if !Arc::ptr_eq(s, f) => return Err("flights write it through two host copies"),
            (Some(s), _) => found = Some(s),
        }
    }
    let shadow = match found {
        Some(s) => s.clone(),
        None => crate::shadow::find(from as u64, (to - from) as u64).ok_or("no host copy of it")?,
    };
    if let Some(why) = shadow.backing().and_then(|backing| in_place_refusal(backing, read, in_place_sources())) {
        return Err(why);
    }
    let (start, len) = shadow.span();
    if (from as u64) < start || to as u64 > start + len {
        return Err("no host copy holds all of it");
    }
    Ok(shadow)
}

/// Whether a fill of `runs` reads title memory wholly in a pool of card memory the CPU maps
/// (`DARNER_REBAR_POOLS=1`) and has a target the card can fill ([`FillTo`]): such a fill is done
/// on the card whether or not flights write what it reads, so that the CPU never reads the pool
/// (about a microsecond a load) and the submission never waits for a read of it. Counted, by
/// where the fills' bytes go, for the frame line (`crate::rebar_pool`).
///
/// Why that is the value the CPU fill would have read. Our list goes to the card in front of the
/// submission's lists, after every earlier submission of the queue and after the title's CPU
/// stores into the pool (write-combined; flushed by the submission's locked instructions and the
/// queue's signal), and reads the pool when it runs: what the title wrote before the submission
/// was sent, or newer where it wrote again, or where an earlier flight's shaders wrote through a
/// buffer placed in the pool (ahead of it on the queue, a UAV barrier on all resources before the
/// reads). The console reads constants when the draw runs, and the title fences its ring, so
/// newer is right.
///
/// Alone or with others: a fill out of a pool reads, and writes nothing, so [`plan_with`] takes
/// no other step for it but a title buffer copy (`Does::Copy`) that writes what it reads; those
/// are taken with it when `DARNER_CARD_STEPS=2`, a copy into a pool as a copy on the card into
/// the pool's destination buffer ([`To::Pool`]; the pool has no host copy to hold it).
/// Fills with no target (plain upload memory) are not asked: the CPU does them.
///
/// How many such fills there are.
fn fills_in_pools(runs: &[&HostList]) -> usize {
    if !crate::rebar_pool::any() {
        return 0;
    }
    let mut found = 0;
    for list in runs {
        for step in &list.deferred().copies {
            if let Step::Fill(_, src, len, to) = step
                && *len > 0
                && crate::rebar_pool::contains(*src as u64, *len as u64)
            {
                crate::rebar_pool::fill_seen(match to {
                    Some(FillTo::Slot(..)) => 0,
                    Some(FillTo::Buffer(..)) => 1,
                    None => 2,
                });
                found += usize::from(to.is_some());
            }
        }
    }
    found
}

/// How many title buffer copies of `runs` write into, or across the edge of, a pool of card
/// memory the CPU maps (`DARNER_REBAR_POOLS=1`): the plan may drag them in, and those wholly
/// inside are then done on the card
/// ([`To::Pool`]), where the order of the writes in front of the submission's lists is the one
/// the console's GPU gives them.
fn copies_in_pools(runs: &[&HostList]) -> usize {
    if !crate::rebar_pool::any() {
        return 0;
    }
    runs.iter()
        .map(|list| {
            list.deferred()
                .copies
                .iter()
                .filter(|step| matches!(step, Step::Copy(dst, _, len) if *len > 0 && crate::rebar_pool::overlaps(*dst, *len)))
                .count()
        })
        .sum()
}

/// For a submission nothing holds up ([`Host::take_steps`] without `stage2`) whose plan failed
/// all the same (a step of ours runs, a title copy cannot be done on the card, ...): the pool's
/// fills (asked: nothing else is) that stand alone, each at level 0. A fill out of a pool
/// writes nothing, and what the card reads when our list runs is what the CPU fill read at
/// submission but for steps of the submission that come after the fill in its order and write
/// its source: a step of ours that runs (it may write anywhere) or a title copy onto it. Those
/// leave the fill to the CPU; a step before it writes before the list runs, and the card sees it.
/// (A copy at its place does its copy in a list behind ours and the CPU fill read what it did
/// not write yet: neither matters.) Never with flights holding the submission up: the old wait
/// for them goes with the steps that cannot be taken.
fn pool_fills_alone(does: &[Does]) -> Vec<(usize, u32)> {
    let run_at = does.iter().rposition(|d| matches!(d, Does::Run));
    let copies: Vec<(usize, (usize, usize))> = does
        .iter()
        .enumerate()
        .filter_map(|(i, d)| match *d {
            Does::Copy { dst, len, .. } => Some((i, (dst, dst + len))),
            _ => None,
        })
        .collect();
    does.iter()
        .enumerate()
        .filter_map(|(i, d)| match *d {
            Does::Fill { src, len, asked: true, to: true, .. }
                if len > 0
                    && run_at.is_none_or(|r| r < i)
                    && !copies.iter().any(|&(c, range)| c > i && meet(range, (src, src + len))) =>
            {
                Some((i, 0))
            }
            _ => None,
        })
        .take(MOST + 1)
        .collect()
}

/// What the steps of `runs` do, and which step each is (its list by address,
/// its place in it). `written`: what flights may write. `pooled` (`DARNER_REBAR_POOLS=1`): a fill
/// whose source lies wholly in a pool of card memory the CPU maps, and whose bytes the card can
/// be given, is always asked for: it is done on the card, in front of the submission's lists,
/// whether or not flights write it ([`fills_in_pools`]).
fn does_of(written: &[(usize, usize)], runs: &[&HostList], pooled: bool) -> (Vec<Does>, Vec<(usize, usize)>) {
    let mut does = Vec::new();
    // Which step each is. One list's lock at a time: a submission may
    // name a list twice.
    let mut steps = Vec::new();
    // Fills that take a copy's bytes are not stopped by flights.
    let forwards = place::forwards(written, runs);
    for (n, list) in runs.iter().enumerate() {
        for (i, step) in list.deferred().copies.iter().enumerate() {
            does.push(match step {
                &Step::Copy(dst, src, len) => Does::Copy {
                    dst,
                    src,
                    len,
                    asked: copy_blocked(written, dst, src, len).is_some(),
                },
                Step::Fill(_, src, len, to) => Does::Fill {
                    src: *src,
                    len: *len,
                    asked: read_blocked(written, *src, *len) && !place::forwarded(&forwards, n, i)
                        || pooled && to.is_some() && crate::rebar_pool::contains(*src as u64, *len as u64),
                    to: to.is_some(),
                    slot: matches!(to, Some(FillTo::Slot(..))),
                },
                Step::Texture(staging) => {
                    let (at, len) = staging.memory();
                    Does::Read {
                        from: at,
                        to: at + len,
                        asked: touches(written, at, at + len),
                    }
                }
                &Step::Plane((at, len), _) => Does::Read {
                    from: at,
                    to: at.saturating_add(len),
                    asked: touches(written, at, at.saturating_add(len)),
                },
                &Step::Host(_, (from, to)) if from < to => Does::Read { from, to, asked: false },
                Step::Refresh(shadow, at, len) => Does::Refresh {
                    shadow: Arc::as_ptr(shadow) as usize,
                    from: *at,
                    to: *at + *len,
                },
                Step::Run(_) => Does::Run,
                Step::Placed(p) => Does::Placed { dst: p.dst, src: p.src, len: p.len },
                Step::GpuWrite(..) | Step::GpuOwned(..) | Step::Host(..) => continue,
            });
            steps.push((std::ptr::from_ref::<HostList>(list) as usize, i));
        }
    }
    (does, steps)
}

/// With flights in the air: before which of `runs` the submission is cut so
/// that what reads or writes the bytes of a copy at its place in an earlier
/// list ([`BEHIND_PLACED`]) is done on the card in front of a submission of
/// its own, behind that copy.
pub(super) fn cut_for(runs: &[&HostList]) -> Option<usize> {
    if stage() == 0 || !relay_exact() || !(placed_order() || placed_fills()) || runs.len() < 2 {
        return None;
    }
    // (Most submissions have none.)
    let first = runs.iter().position(|l| l.deferred().copies.iter().any(|s| matches!(s, Step::Placed(_))))?;
    if first + 1 == runs.len() {
        return None;
    }
    let written = line().blocking().clone();
    blocked_by(&written, runs, false)?;
    let (does, steps) = does_of(&written, runs, false);
    let mut behind = None;
    if plan_with(&does, stage(), true, placed_fills(), &mut behind, &mut Vec::new()) != Err(BEHIND_PLACED) {
        return None;
    }
    let (placed, reader) = behind?;
    let place = |i: usize| runs.iter().position(|l| std::ptr::from_ref::<HostList>(l) as usize == steps[i].0);
    let cut = place(placed)? + 1;
    (place(reader)? >= cut).then_some(cut)
}

/// Whether every page of `[from, to)` can be read (through the kernel:
/// asking Windows walks the page tables, milliseconds in the title's heap).
/// `known`: pages that could be, of the same submission: its fills' places
/// lie eight to a page, and each was read whole to find out.
fn mapped(from: usize, to: usize, known: &mut HashMap<usize, ()>) -> bool {
    const PAGE: usize = 4096;
    (from / PAGE..to.div_ceil(PAGE)).all(|page| {
        known.contains_key(&page) || {
            let there = read_into((page * PAGE).max(from) as *const u8, &mut [0]);
            if there {
                known.insert(page, ());
            }
            there
        }
    })
}

/// A table by addresses and numbers of ours.
type HashMap<K, V> = std::collections::HashMap<K, V, std::hash::BuildHasherDefault<AddressHash>>;

/// Where the bytes of the fill that is `step` (its list by address, its place
/// in it) go.
fn fill_to(runs: &[&HostList], step: (usize, usize)) -> Option<FillTo> {
    let list = runs.iter().find(|l| std::ptr::from_ref::<HostList>(l) as usize == step.0)?;
    match list.deferred().copies.get(step.1)? {
        Step::Fill(_, _, _, to) => to.clone(),
        _ => None,
    }
}

/// A fill's slot made to show a copy at its place's bytes ([`placed_fills`]):
/// the slot (title heap, slot), the host copy the copy writes, and the card
/// address and bytes of the fill's part of it.
struct Shown {
    heap: usize,
    index: u32,
    shadow: Arc<Shadow>,
    gpu: u64,
    len: u32,
}

/// Since the last frame-rate line: fills shown a copy at its place's bytes.
static SERVED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// For [`Host::take_steps`]: where each fill of `served` (fill, copy at its
/// place, by place in `does` and `steps`) is shown its bytes. Refused unless
/// every one can be: the fill has a slot of its own (not a buffer, which
/// our list would have to fill at the copy's place); flights in the air do
/// not hold the copy up (it would take a source on the CPU they may write:
/// [`place::Placed::waits`]); the card address is one a constant buffer view
/// may start at, and the view's bytes lie in the host copy's buffer.
fn show_placed(
    written: &[(usize, usize)],
    runs: &[&HostList],
    does: &[Does],
    steps: &[(usize, usize)],
    served: &[(usize, usize)],
) -> Result<Vec<Shown>, &'static str> {
    // A constant buffer view starts at a multiple of 256 bytes and covers a
    // multiple of 256 bytes (`descriptor/host.rs` `constant_bytes`).
    const ALIGN: u64 = 256;
    let mut shown = Vec::with_capacity(served.len());
    for &(i, p) in served {
        let Does::Fill { src, len, .. } = does[i] else {
            continue;
        };
        let slot = match fill_to(runs, steps[i]) {
            Some(FillTo::Slot(heap, index)) => Some((heap, index)),
            _ => None,
        };
        let placed = runs.iter().find(|l| std::ptr::from_ref::<HostList>(l) as usize == steps[p].0).and_then(|list| {
            match list.deferred().copies.get(steps[p].1) {
                Some(Step::Placed(placed)) => Some((placed.shadow.clone(), matches!(placed.waits(written), place::Waits::Yes))),
                _ => None,
            }
        });
        let view = (len as u64).min(64 << 10).next_multiple_of(ALIGN);
        match (slot, placed) {
            (Some((heap, index)), Some((shadow, false)))
                if !shadow.in_place()
                    && shadow.gpu(src as u64).is_multiple_of(ALIGN)
                    && shadow.offset(src as u64) + view <= shadow.width() =>
            {
                let gpu = shadow.gpu(src as u64);
                shown.push(Shown { heap, index, shadow, gpu, len: len as u32 });
            }
            _ => return Err("a fill behind a copy at its place cannot be shown that copy's bytes"),
        }
    }
    Ok(shown)
}

/// What a step done on the card reads: a host copy, or (`DARNER_REBAR_POOLS=1`) a pool of card
/// memory the CPU maps, which holds the title's bytes itself: its whole buffer and the title
/// address its first byte is.
#[derive(Clone)]
enum Src {
    Copy(Arc<Shadow>),
    Pool(ID3D12Resource, usize),
}

impl Src {
    /// By identity: the host copy's address, or the pool buffer's.
    fn key(&self) -> usize {
        match self {
            Src::Copy(shadow) => Arc::as_ptr(shadow) as usize,
            Src::Pool(buffer, _) => buffer.as_raw() as usize,
        }
    }

    fn buffer(&self) -> &ID3D12Resource {
        match self {
            Src::Copy(shadow) => &shadow.buffer,
            Src::Pool(buffer, _) => buffer,
        }
    }

    /// The offset of title address `address` in [`Src::buffer`].
    fn offset(&self, address: u64) -> u64 {
        match self {
            Src::Copy(shadow) => shadow.offset(address),
            Src::Pool(_, base) => address - *base as u64,
        }
    }

    fn pool(&self) -> bool {
        matches!(self, Src::Pool(..))
    }

    /// A host copy in place in the graphics heap's twin ([`in_place_sources`]).
    fn in_twin(&self) -> bool {
        matches!(self, Src::Copy(shadow) if shadow.backing() == Some(crate::inplace::PlacementBacking::HeapTwin))
    }

    /// The host copy's start and length (a pool: none).
    #[cfg(feature = "diagnostics")]
    fn span(&self) -> (u64, u64) {
        match self {
            Src::Copy(shadow) => shadow.span(),
            Src::Pool(..) => (0, 0),
        }
    }
}

/// A step done on the card.
struct Op {
    from: (Src, usize),
    len: usize,
    /// Its place in the buffer between.
    at: u64,
    level: u32,
    to: To,
}

enum To {
    /// A host copy, and the title address.
    Copy(Arc<Shadow>, usize),
    /// A descriptor slot (title heap, slot).
    Slot(usize, u32),
    /// A buffer, and the byte offset in it.
    Buffer(ID3D12Resource, u64),
    /// Title memory in a pool of card memory the CPU maps (`DARNER_REBAR_POOLS=1`): the pool's
    /// destination buffer ([`crate::rebar_pool::dest_buffer_of`]) and the offset in it, the
    /// same as in the pool's whole buffer, and the title address. No host copy, nothing to
    /// declare written or compare.
    Pool(ID3D12Resource, u64, usize),
}

/// What [`record`] does for a pool of card memory the CPU maps, beyond what the buffers it is
/// given say (the whole pool buffer is read in the common state and its destination buffer
/// written in it, both promoted by their use; aliases of one heap are not ordered by buffer
/// barriers, so those are of all resources or of aliasing).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PoolSteps {
    /// First: a UAV barrier on all resources (what earlier lists' shaders wrote into the pool
    /// through other buffers, or read there before this list writes it). Once for the list, at
    /// its first level, whichever level touches the pool.
    all: bool,
    /// First: an aliasing barrier, before and after none: an earlier level wrote the pool
    /// through the destination buffer, and this level reads or writes it again.
    alias_before: bool,
}

/// Why a title copy into a pool is left to the CPU (counted, [`crate::rebar_pool::copies_lost`]).
const POOL_EDGE: &str = "a title copy across a pool's edge (part of it has no pool buffer)";
const POOL_GONE: &str = "the pool's destination buffer is gone (the title freed the pool)";
const POOL_CLASH: &str = "a level reads and writes the same pool bytes";
const POOL_NOT_ASKED: &str = "not asked: nothing held it up or read what it writes";

/// Whether a level does what [`PoolSteps`] counts: reads out of a pool's whole buffer, writes
/// into a pool's destination buffer.
fn pool_touched(reads: &[(&ID3D12Resource, u64, u64, u64)], writes: &[(&ID3D12Resource, u64, u64, u64)]) -> (bool, bool) {
    (
        reads.iter().any(|&(buffer, ..)| crate::rebar_pool::is_buffer(buffer)),
        writes.iter().any(|&(buffer, ..)| crate::rebar_pool::is_dest_buffer(buffer)),
    )
}

/// An aliasing barrier with no resource before and none after: every resource sharing memory
/// with another is ordered after what went before.
fn aliasing_barrier() -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                pResourceBefore: std::mem::ManuallyDrop::new(None),
                pResourceAfter: std::mem::ManuallyDrop::new(None),
            }),
        },
    }
}

/// A UAV barrier on all resources (none named: the pool's aliases included).
fn all_uav_barrier() -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::ManuallyDrop::new(None) }),
        },
    }
}

/// Whether, among the levels of a submission's steps, a level reads pool bytes that the same
/// level writes. `reads`, `writes`: (level, title address start, end) of what is read out of a
/// pool and written into one. Reads come before writes within a level in [`record`] with
/// nothing between them, so overlapping bytes would be read after they were written or not:
/// the plan's levels should never put them together, and a submission that does is refused.
fn pool_clash(reads: &[(u32, usize, usize)], writes: &[(u32, usize, usize)]) -> bool {
    writes.iter().any(|&(level, from, to)| reads.iter().any(|&(l, a, b)| l == level && meet((a, b), (from, to))))
}

/// Records a level of what [`stage`] describes into `list` (open): `reads`
/// are copied into `between` (source, offset in it, offset in `between`,
/// bytes), then `writes` out of it (destination, offset in it, offset in
/// `between`, bytes). `between` is left readable as constants (and must be
/// so, unless this is the first level), the others in the common state,
/// as the submission's lists expect them.
///
/// Pass `first_uav = Some(extra)` for the first level to emit resource-scoped
/// UAV barriers covering `reads`, `writes`, and any buffers touched only by
/// later levels (`extra`). Pass `None` for subsequent levels.
///
/// `pool` (`DARNER_REBAR_POOLS=1`): what is done for a pool of card memory the CPU maps. A
/// level may read its whole buffer and write its destination buffer ([`To::Pool`]); neither is
/// moved between states, each is promoted from the common state by its use (as a copy source and
/// a copy destination, the pool's two buffers never in one state), and they decay in the common
/// state when the call is done. Both lie over the same bytes, which the buffer barriers do not
/// know: bytes written through one are ordered before what reads or writes them again through
/// the other by an aliasing barrier ([`PoolSteps::alias_before`]), and the end of the list by
/// [`pool_done`].
fn record(
    first_uav: Option<&[&ID3D12Resource]>,
    list: &ID3D12GraphicsCommandList,
    between: &ID3D12Resource,
    reads: &[(&ID3D12Resource, u64, u64, u64)],
    writes: &[(&ID3D12Resource, u64, u64, u64)],
    pool: PoolSteps,
) {
    let common = D3D12_RESOURCE_STATE_COMMON;
    let (source, dest) = (D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST);
    let mut sources: Vec<&ID3D12Resource> = Vec::new();
    let mut dests: Vec<&ID3D12Resource> = Vec::new();
    for (all, list) in [(reads, &mut sources), (writes, &mut dests)] {
        for &(buffer, ..) in all {
            if !list.iter().any(|b| b.as_raw() == buffer.as_raw()) {
                list.push(buffer);
            }
        }
    }
    // A pool of card memory the CPU maps (`DARNER_REBAR_POOLS`) is read in the common state, which
    // promotes to a copy source and decays back by itself: no transition of its buffer (a resource
    // in such a heap is not one to move between states). What earlier lists' shaders wrote
    // into it through other buffers placed over the same heap is waited for by a UAV barrier on
    // all resources, below (one resource's barrier does not cover its aliases).
    let pooled = pool.all || sources.iter().any(|b| crate::rebar_pool::is_buffer(b));
    sources.retain(|b| !crate::rebar_pool::is_buffer(b));
    // (Its destination buffer is written in the common state the same way.)
    dests.retain(|b| !crate::rebar_pool::is_dest_buffer(b));
    let both = |b: &ID3D12Resource| dests.iter().any(|d| d.as_raw() == b.as_raw());
    let constants = source | D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER;
    let mut barriers = vec![transition(between, dest, constants)];
    barriers.extend(sources.iter().map(|b| transition(b, source, if both(b) { dest } else { common })));
    let done: Vec<D3D12_RESOURCE_BARRIER> = dests.iter().map(|b| transition(b, dest, common)).collect();
    // SAFETY: an open list; live buffers, and the callers' ranges lie in
    // them. The buffers start in the common state (the list is the first of
    // its call) and are promoted by their first use.
    unsafe {
        if let Some(extra_uav) = first_uav {
            // What earlier lists' shaders wrote to the buffers these levels
            // read or overwrite, first.
            let uav = crate::host::scoped_uav_barriers(
                sources.iter().copied().chain(dests.iter().copied()).chain(extra_uav.iter().copied()),
            );
            if !uav.is_empty() {
                crate::barstat::rb(list, &uav);
            }
            if pooled {
                // (No resource named: every resource, aliases of the pool's heap included.)
                crate::barstat::rb(list, &[all_uav_barrier()]);
            }
        } else {
            crate::barstat::rb(list, &[transition(between, constants, dest)]);
        }
        if pool.alias_before {
            crate::barstat::rb(list, &[aliasing_barrier()]);
        }
        for &(buffer, offset, at, len) in reads {
            if !crate::gpuskip::skip(crate::gpuskip::Class::OursCopies) { let _m = crate::marks::copy(list, "ours: card steps, reads"); list.CopyBufferRegion(between, at, buffer, offset, len); }
        }
        crate::barstat::rb(list, &barriers);
        for &(buffer, offset, at, len) in writes {
            if !crate::gpuskip::skip(crate::gpuskip::Class::OursCopies) { let _m = crate::marks::copy(list, "ours: card steps, writes"); list.CopyBufferRegion(buffer, offset, between, at, len); }
        }
        if !done.is_empty() {
            crate::barstat::rb(list, &done);
        }
    }
}

/// The end of a list that wrote a pool through its destination buffer ([`To::Pool`]): an
/// aliasing barrier and a UAV barrier on all resources, so that the submission's lists, which
/// read the pool through other buffers placed over it, see the bytes (the writing list is ahead
/// of them on the queue; the queue does not order aliases by itself).
fn pool_done(list: &ID3D12GraphicsCommandList) {
    // SAFETY: an open list.
    unsafe { crate::barstat::rb(list, &[aliasing_barrier(), all_uav_barrier()]) };
}

/// The list in front of a submission's, and its buffer ([`BETWEEN`] bytes).
struct Own {
    list: HostList,
    between: ID3D12Resource,
    /// What the buffer between held, read back ([`late`]).
    back: Option<ID3D12Resource>,
}

// SAFETY: D3D12 objects are free-threaded, and the list is touched by one
// thread at a time (the submitting one until it is sent, then the one that
// lands it, then nobody until it is taken out of `POOL`).
unsafe impl Send for Own {}

/// Those that have landed: closed, their steps dropped.
static POOL: Mutex<Vec<Own>> = Mutex::new(Vec::new());

/// The most lists (each with its 4 MiB buffer between, [`BETWEEN`]) [`POOL`]
/// keeps: `DARNER_CARD_STEPS_KEPT=<n>`; unset, all, as before (as many as
/// were ever in the air at once). A list past it goes when it lands, and the
/// next to want one is made anew.
fn pool_kept() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("DARNER_CARD_STEPS_KEPT").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(usize::MAX))
}

/// Since the last frame-rate line: fills and copies done on the card, their
/// bytes, submissions that waited instead, refused by a check, and fills that read where a
/// copy at its place ahead of them takes its bytes from ([`read_behind_placed`]).
static DONE: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// Since the last frame-rate line: copies into the buffer between (the spans
/// of [`lay_out`]).
static READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What [`Host::card_steps`] took off a submission: the list that does it,
/// for the submission to run first, and the steps the CPU leaves out (their
/// list by address, their place in it).
pub(super) struct Taken {
    own: Own,
    steps: std::collections::HashSet<(usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
    copied: Vec<(Arc<Shadow>, usize, usize)>,
    /// Copies of earlier flights it brought into other host copies, held
    /// so their host copies live as long as the list that copies them.
    _forwards: Vec<Forward>,
    /// The pools' buffers fills were read out of on the card, held until the list has run.
    _pools: Vec<ID3D12Resource>,
    /// How many fills out of pools it took, and why the others of the submission were not
    /// ([`fills_in_pools`]).
    pool_fills: usize,
    pool_why: Option<&'static str>,
    /// The title buffer copies into pools it took ([`To::Pool`]), and where they write (title
    /// addresses): no host copy holds those bytes, so later submissions find them as writers
    /// with none ([`Taken::copied`]).
    pool_copies: usize,
    pool_copied: Vec<(usize, usize)>,
    /// The fills' places, lengths and places in the buffer between
    /// ([`late`]).
    sent: Vec<(usize, usize, u64)>,
    /// The fills of the submission done on the CPU: upload memory, place,
    /// length ([`late`]).
    cpu: Vec<(usize, usize, usize)>,
    /// Those of them on learned pages, done when the card gets to the
    /// submission ([`put_off`]).
    put_off: Vec<(usize, usize, usize)>,
    /// The slots it fills, if they are written later ([`Host::card_steps`]).
    slots: Option<Slots>,
}

/// Places the title writes after the submission that reads them was sent.
///
/// Without card steps a submission behind flights waits for them, and all its
/// fills read title memory after that; on the console the card reads a
/// constant buffer when the draw runs. Taken, the submission is sent at once:
/// the fills done on the card take their bytes then, and so do the ones left
/// to the CPU, which no flight writes and are done while it is prepared. The
/// title counts on the later moment: some constant buffers (at the boat five
/// places of 240 bytes to 32 KiB read on the card, and two of 32 and 544
/// bytes read on the CPU, the same ones frame after frame) are written again
/// by its CPU between sending and landing, and the draws get the bytes of
/// before: the skinned characters and the boat throw vertices off, a few times
/// a second, more the longer a cutscene runs and the more the camera moves
/// (`DARNER_CARD_STEPS=1` and `2`). A check that read back what the card took
/// found every such fill's bytes changed by no write of the relay, and none
/// changed while the card's host copy was behind; with fills on the card
/// learned and those on the CPU not, the stretching stayed.
///
/// So what each fill of a taken submission read (on the card: read back from
/// the buffer between; on the CPU: the upload memory it filled) is compared
/// with title memory when the submission has landed (the title has not been
/// told: what it wrote meanwhile it wrote before the card was to read it).
/// Pages where they differ are learned, and a submission with any fill there
/// waits as without card steps. The first time is drawn with the old bytes;
/// from then on it is exact. At the boat that is about every submission card
/// steps took: 88 ms a frame against 94 without the check, and 95 without card
/// steps (the frame waits on the card; runs at one place, within their
/// spread). Only with `DARNER_CARD_STEPS_LEARN=1`; off by default.
///
/// A page learned in loading stays learned, and every submission with a fill
/// there waits from then on, even when the title never writes it late again.
/// With `DARNER_LEARN_FORGET=N` (8 when unset, 0 never) a submission refused
/// for a learned page keeps what its fills there read when it was refused;
/// once the wait is over that is compared with title memory, and a page found
/// the same N times running is forgotten. A difference starts its count
/// again. A forgotten page is back on the card, compared at landing, and
/// learned again if it differs. Each time a page is learned again the waits
/// it needs double, so a page the title really writes late now and then is
/// drawn with old bytes a few times and then stays learned.
mod late {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};

    const PAGE: usize = 4096;

    /// Learned pages, and how many waits running each was found the same
    /// after ([`waited`]).
    static PAGES: Mutex<Option<std::collections::HashMap<usize, u32>>> = Mutex::new(None);
    /// Pages forgotten ([`waited`]), for counting the ones learned again.
    static FORGOTTEN: Mutex<Option<std::collections::HashMap<usize, u32>>> = Mutex::new(None);
    /// What the refused submission's fills of learned pages read (place,
    /// bytes) when it was refused.
    static HELD: Mutex<Vec<(usize, Vec<u8>)>> = Mutex::new(Vec::new());
    /// Fills done on the card compared, found written again, submissions
    /// refused for a learned page; pages learned in all; fills done on the CPU
    /// compared, found written again; fills put off to the card's turn, and
    /// the submissions with them ([`super::put_off`]); fills of learned pages
    /// compared after a wait, found written; pages forgotten in all, learned
    /// again in all.
    pub(super) static COUNTS: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];

    pub(super) fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("DARNER_CARD_STEPS_LEARN").is_some_and(|v| v == "1"))
    }

    /// `DARNER_LEARN_FORGET`: the waits a learned page is found the same
    /// after before it is forgotten the first time; 0 never.
    pub(super) fn forget() -> u32 {
        static N: OnceLock<u32> = OnceLock::new();
        *N.get_or_init(|| std::env::var("DARNER_LEARN_FORGET").ok().and_then(|v| v.parse().ok()).unwrap_or(8))
    }

    /// Whether the title was found writing a page of `[from, to)` late.
    pub(super) fn written(from: usize, to: usize) -> bool {
        let pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
        pages.as_ref().is_some_and(|p| (from / PAGE..to.div_ceil(PAGE)).any(|page| p.contains_key(&page)))
    }

    /// A submission is refused for a learned page: what its fill of
    /// `[src, src + len)` reads now is kept for [`waited`].
    pub(super) fn hold(src: usize, len: usize) {
        let mut now = vec![0; len];
        if crate::host::read_into(src as *const u8, &mut now) {
            HELD.lock().unwrap_or_else(|e| e.into_inner()).push((src, now));
        }
    }

    /// The refused submission's wait is over (`waited`), or it did not wait:
    /// what [`hold`] kept compared with title memory now.
    pub(super) fn waited(waited: bool) {
        let held = std::mem::take(&mut *HELD.lock().unwrap_or_else(|e| e.into_inner()));
        if !waited || held.is_empty() {
            return;
        }
        let n = forget();
        let mut now = Vec::new();
        let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pages) = pages.as_mut() else { return };
        for (src, then) in held {
            now.clear();
            now.resize(then.len(), 0);
            if !crate::host::read_into(src as *const u8, &mut now) {
                continue;
            }
            COUNTS[8].fetch_add(1, Ordering::Relaxed);
            let same = now == then;
            if !same {
                COUNTS[9].fetch_add(1, Ordering::Relaxed);
            }
            for page in src / PAGE..(src + then.len()).div_ceil(PAGE) {
                let Some(clean) = pages.get_mut(&page) else { continue };
                *clean = if same { *clean + 1 } else { 0 };
                let mut forgotten = FORGOTTEN.lock().unwrap_or_else(|e| e.into_inner());
                let times = forgotten.get_or_insert_with(Default::default).entry(page).or_insert(0);
                if *clean < n.saturating_mul(1 << (*times).min(10)) {
                    continue;
                }
                *times += 1;
                drop(forgotten);
                let waits = *clean;
                pages.remove(&page);
                COUNTS[10].fetch_add(1, Ordering::Relaxed);
                tracing::info!(
                    page = format_args!("{:#x}", page * PAGE),
                    fill = format_args!("{src:#x}+{:#x}", then.len()),
                    "card steps: a learned page was found the same after {waits} waits running (DARNER_LEARN_FORGET); \
                     fills there go on the card again"
                );
            }
        }
    }

    #[cfg(test)]
    pub(super) fn forget_pages(from: usize, to: usize) {
        let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = pages.as_mut() {
            for page in from / PAGE..to.div_ceil(PAGE) {
                p.remove(&page);
            }
        }
    }

    /// The submission has landed: what the fills of `sent` (place, length,
    /// place in the buffer between) read, in `back`, compared with title
    /// memory now.
    pub(super) fn landed(sent: &[(usize, usize, u64)], back: &windows::Win32::Graphics::Direct3D12::ID3D12Resource) {
        use windows::Win32::Graphics::Direct3D12::D3D12_RANGE;
        let Some(end) = sent.iter().map(|&(_, len, at)| at as usize + len).max() else {
            return;
        };
        let mut mapped: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: a read-back buffer the landed list wrote, `end` bytes of it.
        if unsafe { back.Map(0, Some(&D3D12_RANGE { Begin: 0, End: end }), Some(&mut mapped)) }.is_err() || mapped.is_null() {
            return;
        }
        // SAFETY: mapped, `end` bytes.
        compare(sent, unsafe { std::slice::from_raw_parts(mapped as *const u8, end) });
        // SAFETY: mapped above; nothing written.
        unsafe { back.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 })) };
    }

    /// [`landed`] with what the card read in `card`.
    pub(super) fn compare(sent: &[(usize, usize, u64)], card: &[u8]) {
        let mut now = Vec::new();
        for &(src, len, at) in sent {
            let Some(read) = card.get(at as usize..at as usize + len) else { continue };
            now.clear();
            now.resize(len, 0);
            if !crate::host::read_into(src as *const u8, &mut now) {
                continue;
            }
            COUNTS[0].fetch_add(1, Ordering::Relaxed);
            if now == read {
                continue;
            }
            COUNTS[1].fetch_add(1, Ordering::Relaxed);
            learn(src, src + len, "on the card");
        }
    }

    /// The submission has landed: the fills of it the CPU did when it was
    /// sent (upload memory, place, length) compared with title memory now.
    pub(super) fn landed_cpu(cpu: &[(usize, usize, usize)]) {
        let mut now = Vec::new();
        for &(dst, src, len) in cpu {
            now.clear();
            now.resize(len, 0);
            if !crate::host::read_into(src as *const u8, &mut now) {
                continue;
            }
            // SAFETY: the submission's upload memory, alive until its lists
            // are reset, after this.
            let read = unsafe { std::slice::from_raw_parts(dst as *const u8, len) };
            COUNTS[4].fetch_add(1, Ordering::Relaxed);
            if now == read {
                continue;
            }
            COUNTS[5].fetch_add(1, Ordering::Relaxed);
            learn(src, src + len, "on the CPU");
        }
    }

    fn learn(from: usize, to: usize, by: &str) {
        let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
        let pages = pages.get_or_insert_with(Default::default);
        for page in from / PAGE..to.div_ceil(PAGE) {
            if pages.insert(page, 0).is_none() {
                COUNTS[3].fetch_add(1, Ordering::Relaxed);
                let forgotten = FORGOTTEN.lock().unwrap_or_else(|e| e.into_inner());
                let again = forgotten.as_ref().is_some_and(|f| f.get(&page).is_some_and(|&t| t > 0));
                if again {
                    COUNTS[11].fetch_add(1, Ordering::Relaxed);
                }
                tracing::info!(
                    page = format_args!("{:#x}", page * PAGE),
                    fill = format_args!("{from:#x}+{:#x}", to - from),
                    by,
                    again,
                    "card steps: the title wrote a constant buffer after the submission that reads it was sent; fills \
                     there wait from now on"
                );
            }
        }
    }

    #[cfg(test)]
    pub(super) fn reset() {
        *PAGES.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Why a submission is refused for [`late`].
const WRITTEN_LATE: &str = "a fill reads a place the title was found writing after sending";

/// `DARNER_LATE_FILLS=1`: a submission with fills on learned pages
/// ([`late`]) is not refused when those fills read nothing a flight writes
/// and none is done on the card. The CPU leaves them out when it prepares the
/// submission; the card waits on a fence of ours before running it, and a
/// thread of ours does them and signals that fence once the card has run
/// everything sent before. So they read title memory when the card gets to
/// the submission, as on the console, and the rest of it no longer waits.
///
/// In play every submission that still waited waited for this, with the
/// card idle behind us.
/// The submission [`Host::card_steps`] gave nothing for is past its wait for
/// flights (`waited`), or did not wait ([`late`]).
pub(super) fn waited(waited: bool) {
    if late::on() && late::forget() > 0 {
        late::waited(waited);
    }
}

pub(super) mod put_off {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Condvar, Mutex, OnceLock};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Graphics::Direct3D12::{D3D12_FENCE_FLAG_NONE, ID3D12Device, ID3D12Fence};
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};

    pub(in super::super) fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("DARNER_LATE_FILLS").is_some_and(|v| v == "1"))
    }

    struct Fence(ID3D12Fence);
    // SAFETY: D3D12 fences are free-threaded.
    unsafe impl Send for Fence {}
    unsafe impl Sync for Fence {}

    struct Job {
        card: Fence,
        after: u64,
        fills: Vec<(usize, usize, usize)>,
        value: u64,
    }

    static JOBS: Mutex<VecDeque<Job>> = Mutex::new(VecDeque::new());
    static MOVED: Condvar = Condvar::new();
    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn ours(device: &ID3D12Device) -> Option<&'static Fence> {
        static OURS: OnceLock<Option<Fence>> = OnceLock::new();
        OURS.get_or_init(|| {
            // SAFETY: a plain fence of our own.
            let fence = Fence(unsafe { device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) }.ok()?);
            let signals = Fence(fence.0.clone());
            if let Err(e) = std::thread::Builder::new().name("darner-late-fills".into()).spawn(move || worker(signals)) {
                tracing::warn!(error = %e, "no thread for fills put off to the card's turn: they are done when prepared");
                return None;
            }
            tracing::info!("fills on learned pages are done when the card gets to their submission (DARNER_LATE_FILLS=1)");
            Some(fence)
        })
        .as_ref()
    }

    /// The fills `fills` (upload memory, place, length) of the submission
    /// sent after `card` reaches `after`: the fence and value the queue is to
    /// wait for before it. `None`: done now.
    pub(in super::super) fn send(
        device: &ID3D12Device,
        card: &ID3D12Fence,
        after: u64,
        fills: Vec<(usize, usize, usize)>,
    ) -> Option<(ID3D12Fence, u64)> {
        let Some(fence) = ours(device) else {
            for &(dst, src, len) in &fills {
                crate::host::copy_mapped(dst as *mut u8, src as *const u8, len, false);
            }
            return None;
        };
        super::late::COUNTS[6].fetch_add(fills.len() as u64, Ordering::Relaxed);
        super::late::COUNTS[7].fetch_add(1, Ordering::Relaxed);
        let value = NEXT.fetch_add(1, Ordering::Relaxed) + 1;
        JOBS.lock().unwrap_or_else(|e| e.into_inner()).push_back(Job {
            card: Fence(card.clone()),
            after,
            fills,
            value,
        });
        MOVED.notify_one();
        Some((fence.0.clone(), value))
    }

    fn worker(signals: Fence) {
        crate::cores::keep_on_fast_cores("darner-late-fills");
        // SAFETY: a plain event of our own.
        let event: Option<HANDLE> = unsafe { CreateEventW(None, false, false, None) }.ok();
        loop {
            let job = {
                let mut jobs = JOBS.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(job) = jobs.pop_front() {
                        break job;
                    }
                    jobs = MOVED.wait(jobs).unwrap_or_else(|e| e.into_inner());
                }
            };
            // SAFETY: live fences and our event. (A removed device reads
            // every value as reached.)
            unsafe {
                if job.card.0.GetCompletedValue() < job.after {
                    match event {
                        Some(event) if job.card.0.SetEventOnCompletion(job.after, event).is_ok() => {
                            WaitForSingleObject(event, INFINITE);
                        }
                        _ => {
                            while job.card.0.GetCompletedValue() < job.after {
                                std::thread::yield_now();
                            }
                        }
                    }
                }
            }
            let fills = std::panic::AssertUnwindSafe(&job.fills);
            let done = std::panic::catch_unwind(|| {
                for &(dst, src, len) in fills.iter() {
                    crate::host::copy_mapped(dst as *mut u8, src as *const u8, len, false);
                }
            });
            if done.is_err() {
                tracing::warn!("a fill put off to the card's turn failed: the card runs its submission anyway");
            }
            // (Write-combined upload memory: out to memory before the card is
            // let go.)
            std::sync::atomic::fence(Ordering::SeqCst);
            // SAFETY: our fence. Always signalled: the queue waits for it.
            let _ = unsafe { signals.0.Signal(job.value) };
        }
    }
}

/// The descriptor slots a submission's steps on the card fill: each is
/// made a view of the bytes the list copies into the buffer between
/// ([`Own`]) for them (heap, index, address, bytes).
pub(super) struct Slots {
    ops: Vec<(usize, u32, u64, u32)>,
    between: ID3D12Resource,
    parts: usize,
}

// SAFETY: D3D12 objects are free-threaded; the slots are written by one
// thread, once.
unsafe impl Send for Slots {}

impl Slots {
    /// By the sender ([`crate::host::off_line`], from Biskwit/VIctory-reloaded
    /// 821867c), on the threads of the heaps' records, which it has just
    /// waited for, not on those the line's thread puts title bytes under
    /// flights' writes with: those were 1.4 ms a frame longer beside the
    /// sender's slots (split-now-off-1..3). (11,000 slots a frame in a
    /// street, two descriptors each: on several threads, a slot always on
    /// the same one, in the steps' order.)
    pub(super) fn write(self) {
        let Slots { ops, between, parts } = self;
        // SAFETY: a live buffer.
        let buffer_gpu = unsafe { between.GetGPUVirtualAddress() };
        crate::land::each_view(true, parts, &|part| {
            crate::descriptor::constant_slots_batch(
                &between,
                buffer_gpu,
                ops.iter()
                    .copied()
                    .filter(|&(_, index, _, _)| index as usize / 4 % parts == part),
            );
        });
    }
}

impl Taken {
    pub(super) fn list(&self) -> &HostList {
        &self.own.list
    }

    /// The slots left for later, to write before the submission's lists go
    /// to the queue.
    pub(super) fn slots(&mut self) -> Option<Slots> {
        self.slots.take()
    }

    /// Whether step `i` of `list` is done by this.
    pub(super) fn takes(&self, list: &HostList, i: usize) -> bool {
        self.steps.contains(&(std::ptr::from_ref(list) as usize, i))
    }

    /// The fills done when the card gets to the submission ([`put_off`]).
    pub(super) fn put_off(&self) -> Vec<(usize, usize, usize)> {
        self.put_off.clone()
    }

    fn copied(&self) -> impl Iterator<Item = Writer> {
        let pools = self.pool_copied.iter().map(|&(from, to)| Writer { shadow: None, from, to, copy: true });
        self.copied
            .iter()
            .map(|(shadow, from, to)| Writer {
                shadow: Some(shadow.clone()),
                from: *from,
                to: *to,
                copy: true,
            })
            .chain(pools)
    }

    /// The submission has run and landed: the list and its buffer are free.
    pub(super) fn landed(self) {
        if late::on() {
            if let Some(back) = &self.own.back {
                late::landed(&self.sent, back);
            }
            late::landed_cpu(&self.cpu);
        }
        // The host copies its steps held go; its commands stay until the
        // next use resets it.
        self.own.list.deferred().clear();
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        if pool.len() < pool_kept() {
            pool.push(self.own);
        } else {
            // Past the cap: it has run and landed, nothing reads its buffer.
            drop(pool);
            drop(self.own);
        }
    }
}

impl Host {
    /// With flights in the air: if what keeps `runs` from being prepared
    /// now is reads of title memory that can all be done on the card
    /// ([`stage`]), the list that does them. `None` if nothing is in the
    /// way or the old wait is due. Under the submission lock. With `later`
    /// the slots it fills are not written here but kept in it
    /// ([`Taken::slots`]).
    pub(super) fn card_steps(&self, runs: &[&HostList], later: bool) -> Option<Taken> {
        said("steps on the card are off (DARNER_CARD_STEPS)");
        if stage() == 0 || !relay_exact() {
            return None;
        }
        said("nothing held the submission up, and no step asked to be looked at");
        // ([`three`]: a buffer copy left to submission is reason enough to look.)
        let copying = three() && runs.iter().any(|l| l.deferred().copies.iter().any(|s| matches!(s, Step::Copy(..))));
        // (`DARNER_REBAR_POOLS=1`: so is a fill of the card's bytes out of a pool, [`fills_in_pools`].)
        let pool_n = fills_in_pools(runs);
        let pooled = pool_n > 0;
        let (written, copies) = {
            let line = line();
            if line.blocking().is_empty() && !copying && !pooled {
                return None;
            }
            (line.blocking().clone(), copies(&line))
        };
        let blocked = blocked_by(&written, runs, false).is_some();
        let mut forwards = Vec::new();
        let how = Forwarding::current();
        let seen = copied_reads(&copies, runs, how.any().then_some(&mut forwards), how);
        if let Some(seen) = seen {
            COPIED[usize::from(seen.host)].fetch_add(1, Ordering::Relaxed);
        }
        let stage2 = blocked || seen.is_some() || !forwards.is_empty();
        if !stage2 && !copying && !pooled {
            return None;
        }
        // Title buffer copies into pools: those the plan drags in are done on the card.
        let copy_n = copies_in_pools(runs);
        crate::rebar_pool::copies_seen(copy_n as u64);
        let taken = match seen {
            Some(seen) => Err(seen.why()),
            None => self.take_steps(&written, runs, forwards, later, stage2, pool_n),
        };
        match &taken {
            Ok(taken) => {
                let got = taken.as_ref().map_or(0, |t| t.pool_copies);
                crate::rebar_pool::copies_lost(POOL_NOT_ASKED, copy_n.saturating_sub(got) as u64);
            }
            Err(why) => crate::rebar_pool::copies_lost(*why, copy_n as u64),
        }
        said(match &taken {
            Ok(Some(_)) => "not among the steps taken",
            Ok(None) => "nothing chosen",
            Err(why) => *why,
        });
        match taken {
            Ok(taken) => {
                // The pool's fills left to the CPU, by why (`crate::rebar_pool`).
                if pooled {
                    let got = taken.as_ref().map_or(0, |t| t.pool_fills);
                    let why = taken.as_ref().and_then(|t| t.pool_why).unwrap_or("not asked, or nothing chosen");
                    crate::rebar_pool::fills_lost(why, pool_n.saturating_sub(got) as u64);
                }
                taken
            }
            // Only [`three`]'s copies, or the pool's fills, were looked at: nothing waits for it.
            Err(why) if !stage2 => {
                if pooled {
                    crate::rebar_pool::fills_lost(why, pool_n as u64);
                }
                count3(why);
                None
            }
            Err(why) => {
                if pooled {
                    crate::rebar_pool::fills_lost(why, pool_n as u64);
                }
                DONE[3].fetch_add(1, Ordering::Relaxed);
                count_refusal(why);
                #[cfg(feature = "diagnostics")]
                refused(seen.map_or(why, |seen| seen.named()));
                let _ = why;
                None
            }
        }
    }

    /// `stage2`: flights hold the submission up (what stage 1 and 2 do); without, only
    /// [`three`]'s copies are looked at. `pool_n`: how many fills out of a pool are asked for
    /// ([`fills_in_pools`]), flights or not.
    fn take_steps(
        &self,
        written: &[(usize, usize)],
        runs: &[&HostList],
        forwards: Vec<Forward>,
        later: bool,
        stage2: bool,
        pool_n: usize,
    ) -> Result<Option<Taken>, &'static str> {
        let pooled = pool_n > 0;
        // Why some of the pool's fills are not among the steps taken, if so.
        let mut pool_why: Option<&'static str> = None;
        let mut spent = crate::timeline::span("steps on the card: chosen");
        let (mut does, steps) = does_of(written, runs, pooled);
        // Taken steps skip the submission's other waits (`Host::submit` asks `late_blocked`
        // only when none are), and a copy at its place is never asked for: refused here when
        // it would take its source on the CPU under a flight's writes, or leave title memory
        // without its bytes for a step that reads them there. The old wait covers both.
        let guard = stage2 && placed_source_guard();
        if guard && placed_source_written(written, runs) {
            return Err(PLACED_SOURCE);
        }
        let serve = placed_fills();
        let by_source = stage2 && !serve && placed_reads() && read_behind_placed(&mut does, written) > 0;
        if (by_source || guard && !serve) && placed_read_on_cpu(&does, written) {
            return Err(PLACED_READER);
        }
        let mut served = Vec::new();
        let chosen = if stage2 || pooled {
            match plan_with(&does, stage(), placed_order() || by_source || serve, serve, &mut None, &mut served) {
                // Flights hold the submission up, and asking for the pool's fills too made the plan
                // fail (a title copy into what they read cannot be done on the card): the plan as
                // it was, without them. They are then done on the CPU, as before.
                Err(why) if stage2 && pooled => {
                    pool_why = Some(why);
                    (does, _) = does_of(written, runs, false);
                    if by_source {
                        read_behind_placed(&mut does, written);
                    }
                    served.clear();
                    plan_with(&does, stage(), placed_order() || by_source || serve, serve, &mut None, &mut served)?
                }
                // Nothing holds the submission up and the plan failed (a step of ours runs, a copy
                // cannot be done on the card, ...): the pool's fills that stand alone, as many as
                // are safe ([`pool_fills_alone`]); the rest stay with the CPU.
                // (`DARNER_REBAR_FILLS_ALONE=1` only: run `rebar-8` with it on every submission
                // had frames of 100 to 180 ms every 0.4 s and 1.9 ms a frame waiting on the card,
                // `rebar-7` without it none: not understood yet.)
                Err(why) if pooled && crate::asked_for!("DARNER_REBAR_FILLS_ALONE") => {
                    let alone = pool_fills_alone(&does);
                    if alone.is_empty() || alone.len() > MOST {
                        return Err(why);
                    }
                    pool_why = Some(why);
                    served.clear();
                    alone
                }
                planned => planned?,
            }
        } else {
            Vec::new()
        };
        // [`three`]: the copies stage 2 left, that no flight holds up.
        let mut copies3: Vec<(usize, Arc<Shadow>, Arc<Shadow>)> = Vec::new();
        if three() {
            let mut by2 = vec![false; does.len()];
            for i in chosen.iter().map(|&(i, _)| i).chain(served.iter().map(|&(i, _)| i)) {
                by2[i] = true;
            }
            let mut room = HashMap::default();
            let mut cands = Vec::new();
            let mut sides = Vec::new();
            for (i, d) in does.iter().enumerate() {
                let Does::Copy { dst, src, len, asked: false } = *d else {
                    continue;
                };
                if by2[i] {
                    continue;
                }
                THREE[2].fetch_add(1, Ordering::Relaxed);
                let (from, to) = (side3(src, len), side3(dst, len));
                let card = from.0 == Side::Card && to.0 == Side::Card;
                let (s, t) = (from.1.clone(), to.1.clone());
                let flights = card
                    && (s.as_ref().is_some_and(|s| s.writes_pending_in(src, src + len))
                        || t.as_ref().is_some_and(|t| t.writes_pending_in(dst, dst + len)));
                cands.push(Cand {
                    i,
                    src: from.0,
                    dst: to.0,
                    dst_copy: t.as_ref().map_or(0, |t| Arc::as_ptr(t) as usize),
                    src_buf: s.as_ref().map_or(0, |s| s.buffer.as_raw() as usize),
                    dst_buf: t.as_ref().map_or(0, |t| t.buffer.as_raw() as usize),
                    lands: t.as_ref().is_some_and(|t| t.declared_writes_land()),
                    flights,
                    heap: card && crate::descriptor::in_shader_heap(dst, len),
                    mapped: !card || mapped(src, src + len, &mut room) && mapped(dst, dst + len, &mut room),
                });
                sides.push((s, t));
            }
            let picked = pick3(&does, &cands, |dst, len| {
                crate::resource::placed_texture_over(dst as u64, (dst + len) as u64)
            });
            for ((c, why), (s, t)) in cands.iter().zip(picked).zip(sides) {
                match (why, s, t) {
                    (Ok(()), Some(s), Some(t)) => copies3.push((c.i, s, t)),
                    (Err(why), ..) => count3(why),
                    (Ok(()), ..) => count3(R3_NONE),
                }
            }
        }
        // Every fill of the submission, taken or not: one done on the CPU is
        // done now too, not after the wait ([`late`]).
        let mut learned = Vec::new();
        if stage2 && late::on() {
            learned = (0..does.len())
                .filter(|&i| matches!(does[i], Does::Fill { src, len, .. } if late::written(src, src + len)))
                .collect();
        }
        // ([`put_off`]: unless one is read on the card, or reads what a flight
        // writes.)
        if !learned.is_empty()
            && (!put_off::on()
                || learned.iter().any(|&i| {
                    matches!(does[i], Does::Fill { asked: true, .. }) || chosen.iter().any(|&(c, _)| c == i)
                }))
        {
            late::COUNTS[2].fetch_add(1, Ordering::Relaxed);
            if late::forget() > 0 {
                for d in &does {
                    if let Does::Fill { src, len, .. } = *d
                        && late::written(src, src + len)
                    {
                        late::hold(src, len);
                    }
                }
            }
            return Err(WRITTEN_LATE);
        }
        if chosen.is_empty() && served.is_empty() && forwards.is_empty() && copies3.is_empty() {
            return Ok(None);
        }
        // The fills given a copy at its place's bytes: the slot, and where in
        // that copy's host copy on the card they are. Checked before anything
        // is recorded or written.
        let shown = show_placed(written, runs, &does, &steps, &served)?;
        spent.next("steps on the card: what holds their bytes");
        let mut writers = {
            let line = line();
            let mut all = writers(&line.line);
            all.extend(line.landing.iter().map(|w| Writer {
                shadow: w.shadow.clone(),
                ..*w
            }));
            all
        };
        let mut ops: Vec<Op> = Vec::with_capacity(chosen.len());
        // The places read (host copy, address, bytes, level), by their number
        // in `read_at`: where in the buffer between their bytes are is laid
        // out once all are known ([`lay_out`]), and `Op::at` holds the number
        // until then.
        let mut places: HashMap<(usize, usize, usize, u32), usize> = HashMap::default();
        let mut read_at: Vec<Place> = Vec::new();
        // What each of `read_at` reads: a host copy, or a pool's buffer.
        let mut read_from: Vec<Src> = Vec::new();
        // Some 2,800 fills a frame, of a few hundred places: what holds each
        // is looked for once, as long as no copy is added to the writers.
        let mut held: HashMap<(usize, usize), Arc<Shadow>> = HashMap::default();
        let mut room = HashMap::default();
        for &(i, level) in &chosen {
            let Some(((src, _), (dst, _))) = reads_writes(&does[i]) else {
                continue;
            };
            let (Does::Copy { len, .. } | Does::Fill { len, .. }) = does[i] else {
                continue;
            };
            if len == 0 {
                return Err("nothing to read");
            }
            // A title copy into a pool of card memory the CPU maps (`DARNER_REBAR_POOLS=1`) is a
            // copy on the card into the pool's destination buffer: no host copy of the
            // destination to ask for ([`holder`] would refuse, the pool being in place), and no
            // write declared (nothing to compare: the pool is the title's memory itself). One
            // across a pool's edge is left as it was, refused.
            //
            // Why the pool holds what the CPU copy would have left. The CPU copied at submission,
            // our list copies when it runs, in front of the submission's lists and after
            // every earlier submission of the queue; the title reads those bytes only after its
            // fence, which the relay signals when the card is done with them (the console's
            // semantics, where the GPU does the copy), and anything of this submission that reads
            // them is behind the copy by the plan's levels. A step left to the CPU that reads
            // them is refused by the "reads what it writes" rule of [`plan_with`], and a later
            // submission's CPU read of them by [`Taken::copied`] (writers with no host copy).
            let pool_dst = matches!(does[i], Does::Copy { .. }) && crate::rebar_pool::overlaps(dst, len);
            if pool_dst && !crate::rebar_pool::contains(dst as u64, len as u64) {
                return Err(POOL_EDGE);
            }
            // A fill out of a pool of card memory the CPU maps reads the pool itself, which holds
            // the title's bytes where it wrote them (and what flights wrote there through their
            // placed buffers, ahead of this list on the queue): no host copy, no refresh. So does
            // a copy into a pool out of one: no CPU read of either.
            // With [`in_place_sources`], a copy out of a pool into a host copy too.
            let pool_src = matches!(does[i], Does::Fill { .. }) || pool_dst || in_place_sources();
            let pool = (pool_src && crate::rebar_pool::contains(src as u64, len as u64))
                .then(|| crate::rebar_pool::buffer_of(src, len))
                .flatten()
                .map(|(buffer, base)| Src::Pool(buffer, base));
            let from = match pool {
                Some(from) => from,
                None => Src::Copy(match held.get(&(src, len)) {
                    Some(from) => from.clone(),
                    None => {
                        let from = holder(&writers, src, src + len, true)?;
                        held.insert((src, len), from.clone());
                        from
                    }
                }),
            };
            let to = match does[i] {
                Does::Copy { .. } if pool_dst => {
                    let (buffer, base) = crate::rebar_pool::dest_buffer_of(dst, len).ok_or(POOL_GONE)?;
                    // (Later steps of the submission that read these bytes through a host copy
                    // find a writer with none and are refused; fills out of the pool read it.)
                    writers.push(Writer { shadow: None, from: dst, to: dst + len, copy: true });
                    held.clear();
                    To::Pool(buffer, (dst - base) as u64, dst)
                }
                Does::Copy { .. } => {
                    let to = holder(&writers, dst, dst + len, false)?;
                    if elsewhere(&does, Arc::as_ptr(&to) as usize, dst, dst + len) {
                        return Err("another host copy of what it writes is read");
                    }
                    if !mapped(dst, dst + len, &mut room) {
                        return Err("not all of what it writes is mapped");
                    }
                    // What the steps behind it read of it is in that host
                    // copy, or nowhere.
                    writers.push(Writer {
                        shadow: Some(to.clone()),
                        from: dst,
                        to: dst + len,
                        copy: true,
                    });
                    held.clear();
                    To::Copy(to, dst)
                }
                _ => match fill_to(runs, steps[i]) {
                    Some(FillTo::Slot(heap, index)) => To::Slot(heap, index),
                    Some(FillTo::Buffer(buffer, offset)) => To::Buffer(buffer, offset),
                    None => continue,
                },
            };
            let place = (from.key(), src, len, level);
            let number = match places.get(&place) {
                Some(&number) => number,
                None => {
                    // (A pool is all there: no page of it to ask about, which would read it.)
                    if !from.pool() && !mapped(src, src + len, &mut room) {
                        return Err("not all of what it reads is mapped");
                    }
                    let number = read_at.len();
                    read_at.push(Place { from: place.0, src, len, level, slot: false, at: 0 });
                    read_from.push(from.clone());
                    places.insert(place, number);
                    number
                }
            };
            // A constant buffer view must be on 256 bytes in the buffer.
            read_at[number].slot |= matches!(to, To::Slot(..));
            ops.push(Op {
                from: (from, src),
                len,
                at: number as u64,
                level,
                to,
            });
        }
        let read_spans = lay_out(&mut read_at, join_gap());
        let end = read_spans.iter().map(|s| s.at + s.len as u64).max().unwrap_or(0);
        if end > BETWEEN {
            return Err("too much at once");
        }
        for op in &mut ops {
            op.at = read_at[op.at as usize].at;
        }
        // A level that reads pool bytes and writes the same ones is not recorded (the plan's
        // levels keep them apart, so this stays a check; before anything is recorded).
        if ops.iter().any(|op| matches!(op.to, To::Pool(..))) {
            // (A forward out of a pool reads at level 0.)
            let reads: Vec<(u32, usize, usize)> = read_spans
                .iter()
                .filter(|s| read_from[s.first].pool())
                .map(|s| (s.level, s.src, s.src + s.len))
                .chain(forwards.iter().filter(|f| f.from.pool()).map(|f| (0, f.at, f.end)))
                .collect();
            let writes: Vec<(u32, usize, usize)> = ops
                .iter()
                .filter_map(|op| match op.to {
                    To::Pool(_, _, dst) => Some((op.level, dst, dst + op.len)),
                    _ => None,
                })
                .collect();
            if pool_clash(&reads, &writes) {
                return Err(POOL_CLASH);
            }
        }
        // Copies of earlier flights brought into another host copy
        // ([`forward_on`]): their places in the buffer between, after the
        // reads (on 256 bytes, as the reads' own places are laid out).
        let mut end = end.next_multiple_of(256);
        let mut forwarded = Vec::with_capacity(forwards.len());
        for f in &forwards {
            let len = (f.end - f.at) as u64;
            if end + len > BETWEEN {
                return Err("too much at once");
            }
            forwarded.push(end);
            end = (end + len).next_multiple_of(256);
        }
        spent.next("steps on the card: the list");
        let Some(own) = self.own_list() else {
            return Err("no host list or buffer for it");
        };
        // First every refresh, then the writes: the bytes compared with are
        // the title's. (One step for each host copy, over all that is read of
        // it: a flush brings a copy up to date from the first range asked for
        // to the last, whatever the steps.)
        let mut spans: ByCopy<(Arc<Shadow>, usize, usize)> = ByCopy::default();
        for op in &ops {
            let to = match &op.to {
                To::Copy(to, dst) => Some((to, *dst)),
                _ => None,
            };
            // (A pool is read live: nothing to bring up to date.)
            let from = match &op.from.0 {
                Src::Copy(shadow) => Some((shadow, op.from.1)),
                Src::Pool(..) => None,
            };
            for (shadow, at) in from.into_iter().chain(to) {
                let span = spans.entry(Arc::as_ptr(shadow) as usize).or_insert_with(|| (shadow.clone(), at, at + op.len));
                (span.1, span.2) = (span.1.min(at), span.2.max(at + op.len));
            }
        }
        // [`three`]'s copies the same: what the title's CPU wrote at the source goes up with the
        // submission's sends, ahead of this list.
        for (i, s, t) in &copies3 {
            let Does::Copy { dst, src, len, .. } = does[*i] else {
                continue;
            };
            for (shadow, at) in [(s, src), (t, dst)] {
                let span = spans.entry(Arc::as_ptr(shadow) as usize).or_insert_with(|| (shadow.clone(), at, at + len));
                (span.1, span.2) = (span.1.min(at), span.2.max(at + len));
            }
        }
        let naming = crate::winused::naming(crate::winused::Namer::Copy);
        for (shadow, from, to) in spans.into_values() {
            shadow.refresh(&own.list, from as u64, (to - from) as u64);
        }
        drop(naming);
        let mut copied = Vec::new();
        for op in &ops {
            if let To::Copy(to, dst) = &op.to {
                to.gpu_writes(&own.list, *dst as u64, op.len as u64);
                copied.push((to.clone(), *dst, *dst + op.len));
            }
        }
        // (Their destinations declared written: compared and put into title memory at the
        // landing.)
        let mut direct = Vec::with_capacity(copies3.len());
        let mut bytes3 = 0u64;
        for (i, s, t) in &copies3 {
            let Does::Copy { dst, src, len, .. } = does[*i] else {
                continue;
            };
            t.gpu_writes(&own.list, dst as u64, len as u64);
            copied.push((t.clone(), dst, dst + len));
            direct.push((&t.buffer, t.offset(dst as u64), &s.buffer, s.offset(src as u64), len as u64));
            bytes3 += len as u64;
        }
        #[cfg(feature = "diagnostics")]
        own.list.note_op(|| {
            format!(
                "{} copies of title memory done on the card and {} brought into other host copies, {end} bytes (DARNER_CARD_STEPS)",
                ops.len(),
                forwards.len()
            )
        });
        // (No level when every taken fill is shown a copy at its place and
        // nothing is brought into another host copy: our list then goes to
        // the card empty.)
        let levels = match ops.iter().map(|op| op.level).max() {
            Some(level) => level + 1,
            None => u32::from(!forwards.is_empty()),
        };
        // Collect buffers touched only by later levels so level 0 emits one
        // deduplicated resource-scoped UAV barrier batch covering all levels.
        let mut later_uav: Vec<&ID3D12Resource> = Vec::new();
        if levels > 1 {
            for s in read_spans.iter().filter(|s| s.level > 0) {
                later_uav.push(read_from[s.first].buffer());
            }
            for op in ops.iter().filter(|op| op.level > 0) {
                match &op.to {
                    To::Copy(to, _) => later_uav.push(&to.buffer),
                    To::Buffer(buffer, _) => later_uav.push(buffer),
                    To::Slot(..) | To::Pool(..) => {}
                }
            }
        }
        // A pool read or written by any level (the all-resources UAV barrier is once, first), and
        // whether an earlier level wrote it through its destination buffer and no barrier since
        // orders that against the levels behind.
        // (A forward out of a pool ([`pool_forward_on`]) reads one like a fill does.)
        let pool_used = read_spans.iter().any(|s| read_from[s.first].pool())
            || ops.iter().any(|op| matches!(op.to, To::Pool(..)))
            || forwards.iter().any(|f| f.from.pool());
        // A read through a buffer placed in the graphics heap's twin ([`in_place_sources`]): what
        // earlier lists' shaders wrote through other buffers placed over the same heap is waited
        // for the same way, by the UAV barrier on all resources first.
        let twin_read = read_from.iter().any(Src::in_twin);
        let mut pool_dirty = false;
        for level in 0..levels {
            // One copy for each span of places of this level.
            let mut reads: Vec<(&ID3D12Resource, u64, u64, u64)> = read_spans
                .iter()
                .filter(|s| s.level == level)
                .map(|s| {
                    let from = &read_from[s.first];
                    (from.buffer(), from.offset(s.src as u64), s.at, s.len as u64)
                })
                .collect();
            let mut writes = Vec::new();
            // Those first: what the submission's copies write over them
            // comes after.
            for (f, &at) in forwards.iter().zip(&forwarded).filter(|_| level == 0) {
                let len = (f.end - f.at) as u64;
                reads.push((f.from.buffer(), f.from.offset(f.at as u64), at, len));
                writes.push((&f.to.buffer, f.to.offset(f.at as u64), at, len));
            }
            for op in ops.iter().filter(|op| op.level == level) {
                let len = op.len as u64;
                match &op.to {
                    To::Copy(to, dst) => writes.push((&to.buffer, to.offset(*dst as u64), op.at, len)),
                    To::Buffer(buffer, offset) => writes.push((buffer, *offset, op.at, len)),
                    To::Pool(buffer, offset, _) => writes.push((buffer, *offset, op.at, len)),
                    To::Slot(..) => {}
                }
            }
            let first_uav = (level == 0).then_some(later_uav.as_slice());
            let (reads_pool, writes_pool) = if pool_used { pool_touched(&reads, &writes) } else { (false, false) };
            let pool = PoolSteps { all: level == 0 && (pool_used || twin_read), alias_before: pool_dirty && (reads_pool || writes_pool) };
            let _m = crate::marks::event_n(&own.list.list, "card steps: level, copies", (reads.len() + writes.len()) as u64);
            record(first_uav, &own.list.list, &own.between, &reads, &writes, pool);
            pool_dirty = (pool_dirty && !pool.alias_before) || writes_pool;
        }
        // The submission's lists read what was written into the pool through the other buffers
        // placed over it.
        if pool_dirty {
            let _m = crate::marks::event(&own.list.list, "card steps: pool written, wait");
            pool_done(&own.list.list);
        }
        // [`three`]'s, behind stage 2's (whose steps ahead of them that read a destination read
        // it before), card copy to card copy.
        if !direct.is_empty() {
            let _m = crate::marks::event_n(&own.list.list, "card steps: direct copies", direct.len() as u64);
            record3(&own.list.list, &direct);
        }
        // What the fills read, read back ([`late`]): each place once, and
        // where its bytes are in the buffer between.
        let mut sent: Vec<(usize, usize, u64)> = Vec::new();
        if let Some(back) = own.back.as_ref().filter(|_| late::on() && end > 0) {
            // (The buffer between is readable as constants and as a copy
            // source after the last level.)
            // SAFETY: an open list; both buffers live and `BETWEEN` long.
            { let _m = crate::marks::copy(&*own.list.list, "ours: card steps, back"); unsafe { own.list.list.CopyBufferRegion(back, 0, &own.between, 0, end) }; }
            let mut seen: HashMap<(usize, usize), ()> = HashMap::default();
            for op in ops.iter().filter(|op| !matches!(op.to, To::Copy(..) | To::Pool(..))) {
                if seen.insert((op.from.1, op.len), ()).is_none() {
                    sent.push((op.from.1, op.len, op.at));
                }
            }
        }
        own.list.close();
        // SAFETY: a live buffer.
        let gpu = unsafe { own.between.GetGPUVirtualAddress() };
        spent.next("steps on the card: the slots");
        let parts = if ops.len() < 256 { 1 } else { 8 };
        // With `later` (`DARNER_OFF_LINE`): kept for the thread that sends
        // the submission ([`Slots::write`]); else written here, as always.
        let slots = if later {
            Some(Slots {
                ops: ops
                    .iter()
                    .filter_map(|op| match op.to {
                        To::Slot(heap, index) => Some((heap, index, gpu + op.at, op.len as u32)),
                        _ => None,
                    })
                    .collect(),
                between: own.between.clone(),
                parts,
            })
        } else {
            // (11,000 slots a frame in a street, two descriptors each: on
            // several threads, a slot always on the same one, in the steps'
            // order.)
            crate::land::each_under(parts, &|part| {
                crate::descriptor::constant_slots_batch(
                    &own.between,
                    gpu,
                    ops.iter().filter_map(|op| match op.to {
                        To::Slot(heap, index) if index as usize / 4 % parts == part => {
                            Some((heap, index, gpu + op.at, op.len as u32))
                        }
                        _ => None,
                    }),
                );
            });
            None
        };
        // The fills shown a copy at its place are written here in both
        // cases: they are not among `ops`, so no slot is written twice.
        for s in &shown {
            crate::descriptor::constant_slot(s.heap, s.index, &s.shadow.buffer, s.gpu, s.len);
        }
        let copies = ops.iter().filter(|op| matches!(op.to, To::Copy(..) | To::Pool(..))).count();
        // Fills out of pools: counted, and their buffers held until the list has run (those of
        // copies into pools too, and the pools' destination buffers).
        let mut pools_read: Vec<ID3D12Resource> = Vec::new();
        let (mut pool_fills, mut pool_bytes) = (0u64, 0u64);
        let (mut pool_copies, mut pool_copy_bytes) = (0usize, 0u64);
        let mut pool_copied = Vec::new();
        let mut hold = |buffer: &ID3D12Resource| {
            if !pools_read.iter().any(|b| b.as_raw() == buffer.as_raw()) {
                pools_read.push(buffer.clone());
            }
        };
        for op in &ops {
            if let To::Pool(buffer, _, dst) = &op.to {
                pool_copies += 1;
                pool_copy_bytes += op.len as u64;
                pool_copied.push((*dst, *dst + op.len));
                hold(buffer);
            } else if op.from.0.pool() && !matches!(op.to, To::Copy(..)) {
                // (A copy out of a pool into a host copy, [`in_place_sources`], is no fill.)
                pool_fills += 1;
                pool_bytes += op.len as u64;
            }
            // (A buffer placed in the twin too: its host copy asks for no refresh, so our list
            // does not keep it alive, and a remap may drop it before the list has run.)
            if op.from.0.pool() || op.from.0.in_twin() {
                hold(op.from.0.buffer());
            }
        }
        // (And the pools forwards come out of.)
        for f in forwards.iter().filter(|f| f.from.pool()) {
            hold(f.from.buffer());
        }
        if pool_fills > 0 {
            crate::rebar_pool::fills_taken(pool_fills, pool_bytes);
        }
        if pool_copies > 0 {
            crate::rebar_pool::copies_taken(pool_copies as u64, pool_copy_bytes);
        }
        DONE[0].fetch_add((ops.len() - copies) as u64, Ordering::Relaxed);
        DONE[1].fetch_add(copies as u64, Ordering::Relaxed);
        DONE[2].fetch_add(ops.iter().map(|op| op.len as u64).sum(), Ordering::Relaxed);
        SERVED.fetch_add(shown.len() as u64, Ordering::Relaxed);
        READS.fetch_add(read_spans.len() as u64, Ordering::Relaxed);
        // (From host copies at 2 and 3, from pools at 4 and 5.)
        for (pooled, n, bytes) in [(false, 2, 3), (true, 4, 5)] {
            let of = || forwards.iter().filter(|f| f.from.pool() == pooled);
            COPIED[n].fetch_add(of().count() as u64, Ordering::Relaxed);
            COPIED[bytes].fetch_add(of().map(|f| (f.end - f.at) as u64).sum(), Ordering::Relaxed);
        }
        THREE[0].fetch_add(direct.len() as u64, Ordering::Relaxed);
        THREE[1].fetch_add(bytes3, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        noted(&ops);
        spent.end();
        let put_off: std::collections::HashSet<(usize, usize), std::hash::BuildHasherDefault<AddressHash>> =
            learned.iter().map(|&i| steps[i]).collect();
        let steps: std::collections::HashSet<(usize, usize), std::hash::BuildHasherDefault<AddressHash>> = chosen
            .iter()
            .map(|&(i, _)| steps[i])
            .chain(served.iter().map(|&(i, _)| steps[i]))
            .chain(copies3.iter().map(|&(i, ..)| steps[i]))
            .collect();
        // The fills left to the CPU: done when the submission is prepared,
        // now, into upload memory that holds them until its lists are reset.
        let mut cpu = Vec::new();
        let mut later = Vec::new();
        if stage2 && late::on() {
            for list in runs {
                let at = std::ptr::from_ref::<HostList>(list) as usize;
                for (i, step) in list.deferred().copies.iter().enumerate() {
                    if let &Step::Fill(dst, src, len, _) = step
                        && !steps.contains(&(at, i))
                    {
                        cpu.push((dst, src, len));
                        if put_off.contains(&(at, i)) {
                            later.push((dst, src, len));
                        }
                    }
                }
            }
        }
        let mut steps = steps;
        steps.extend(put_off);
        Ok(Some(Taken {
            own,
            steps,
            copied,
            _forwards: forwards,
            _pools: pools_read,
            pool_fills: pool_fills as usize,
            pool_why,
            pool_copies,
            pool_copied,
            sent,
            cpu,
            put_off: later,
            slots,
        }))
    }

    /// A list of ours open for recording, and its buffer.
    fn own_list(&self) -> Option<Own> {
        let pooled = POOL.lock().unwrap_or_else(|e| e.into_inner()).pop();
        if let Some(own) = pooled {
            own.list.reset();
            return Some(own);
        }
        let between = self.uav_buffer(BETWEEN)?;
        name(&between, || "copies of title memory on the card".into());
        crate::cardledger::retag(&between, crate::cardledger::Kind::Scratch);
        let list = self.new_list_of(crate::marks::ListKind::CardSteps).ok()?;
        let back = if late::on() { self.read_back_buffer(BETWEEN) } else { None };
        Some(Own { list, between, back })
    }
}

/// Diagnostics: the copies and fills done on the card since the last
/// frame-rate line, by bytes, host copy read and host copy written (start
/// and length; zeros for a fill): how many, and the last title addresses.
#[cfg(feature = "diagnostics")]
type Noted = std::collections::HashMap<(usize, (u64, u64), (u64, u64)), (u64, usize, usize)>;
#[cfg(feature = "diagnostics")]
static NOTED: Mutex<Option<Noted>> = Mutex::new(None);

#[cfg(feature = "diagnostics")]
fn noted(ops: &[Op]) {
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let noted = noted.get_or_insert_with(Default::default);
    for op in ops {
        let (to, dst) = match &op.to {
            To::Copy(to, dst) => (to.span(), *dst),
            To::Slot(..) | To::Buffer(..) | To::Pool(..) => ((0, 0), 0),
        };
        let e = noted.entry((op.len, op.from.0.span(), to)).or_default();
        *e = (e.0 + 1, op.from.1, dst);
    }
}

/// Why submissions were refused since the last line, and how often (few a frame: a list is enough).
static REFUSALS: std::sync::Mutex<Vec<(&'static str, u32)>> = std::sync::Mutex::new(Vec::new());

fn count_refusal(why: &'static str) {
    let mut all = REFUSALS.lock().unwrap_or_else(|e| e.into_inner());
    match all.iter_mut().find(|(w, _)| std::ptr::eq(*w, why)) {
        Some((_, n)) => *n += 1,
        None => all.push((why, 1)),
    }
}

/// For the frame-rate line.
pub(super) fn log(frames: f64) {
    if stage() == 0 {
        return;
    }
    if three() {
        log3(frames);
    }
    let refusals = std::mem::take(&mut *REFUSALS.lock().unwrap_or_else(|e| e.into_inner()));
    if !refusals.is_empty() {
        let all: Vec<String> = refusals.iter().map(|(why, n)| format!("{:.2} {why}", f64::from(*n) / frames)).collect();
        tracing::info!("submissions refused for the card's steps, per frame: {}", all.join("; "));
    }
    let d: Vec<f64> = DONE.iter().map(|d| d.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "steps done on the card instead of waiting for flights, per frame (DARNER_CARD_STEPS={}): {:.2} fills, {:.2} buffer \
         copies, {:.1} KB in {:.1} copies into the buffer between (DARNER_CARD_STEPS_JOIN={}); {:.2} submissions refused \
         and waited; {:.2} fills read where a copy at its place takes its bytes from (DARNER_PLACED_READS)",
        stage(),
        d[0],
        d[1],
        d[2] / 1024.0,
        READS.swap(0, Ordering::Relaxed) as f64 / frames,
        join_gap(),
        d[3],
        d[4],
    );
    let c: Vec<f64> = COPIED.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    if stage() >= 2 {
        tracing::info!(
            "card steps, copies done on the card read before they landed, per frame (DARNER_CARD_FORWARD={}): {:.2}              submissions refused for a refresh of another host copy, {:.2} for a read on the CPU; {:.2} brought into the              other host copy on the card, {:.1} KB; {:.2} brought from a pool (DARNER_POOL_FORWARD={}), {:.1} KB",
            u8::from(forward_on()),
            c[0],
            c[1],
            c[2],
            c[3] / 1024.0,
            c[4],
            u8::from(pool_forward_on()),
            c[5] / 1024.0,
        );
        let r: Vec<f64> = REFUSED_WHY.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        tracing::info!(
            "card steps, refreshes of another host copy over a copy done on the card, per frame: {:.2} of a copy in place in the pool \
             (nothing to do, DARNER_POOL_FORWARD); not brought on the card, by why: {:.2} the copy has a host copy of its own \
             (DARNER_CARD_FORWARD), {:.2} no copy (a read-back or value), {:.2} not all in a pool, {:.2} the refreshed copy is in the card's memory, \
             {:.2} it is in place, {:.2} a flight's shaders may write it there, {:.2} switched off, {:.2} the pool's buffer not found",
            POOL_IN_PLACE.swap(0, Ordering::Relaxed) as f64 / frames,
            r[0],
            r[1],
            r[2],
            r[3],
            r[4],
            r[5],
            r[6],
            r[7],
        );
    }
    let served = SERVED.swap(0, Ordering::Relaxed) as f64 / frames;
    if placed_fills() {
        tracing::info!(
            "fills behind a copy at its place shown that copy's bytes on the card, per frame (DARNER_PLACED_FILLS=1): {served:.2}"
        );
    }
    if late::on() {
        // (Index 3 counts in all, the others since the last line.)
        let c: Vec<f64> = late::COUNTS
            .iter()
            .enumerate()
            .map(|(i, c)| if matches!(i, 3 | 10 | 11) { 0.0 } else { c.swap(0, Ordering::Relaxed) as f64 / frames })
            .collect();
        tracing::info!(
            "card steps, places the title writes after sending (DARNER_CARD_STEPS_LEARN), per frame: {:.1} fills on the card \
             and {:.1} on the CPU compared at landing, {:.2} and {:.2} found written again, {:.2} submissions waited for a \
             learned page; {} pages learned; {:.1} fills in {:.2} submissions done when the card got to them \
             (DARNER_LATE_FILLS)",
            c[0],
            c[4],
            c[1],
            c[5],
            c[2],
            late::COUNTS[3].load(Ordering::Relaxed),
            c[6],
            c[7]
        );
        if late::forget() > 0 {
            tracing::info!(
                "card steps, learned pages let go (DARNER_LEARN_FORGET={}), per frame: {:.2} fills of learned pages \
                 compared after their wait, {:.2} found written; in all {} pages forgotten, {} learned again",
                late::forget(),
                c[8],
                c[9],
                late::COUNTS[10].load(Ordering::Relaxed),
                late::COUNTS[11].load(Ordering::Relaxed)
            );
        }
    }
    #[cfg(feature = "diagnostics")]
    {
        let noted = NOTED.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
        let mut noted: Vec<_> = noted.into_iter().collect();
        noted.sort_unstable_by_key(|(_, e)| std::cmp::Reverse(e.0));
        for ((len, from, to), (n, src, dst)) in noted.into_iter().take(5) {
            let n = n as f64 / frames;
            if to.1 == 0 {
                tracing::info!("done on the card, per frame: {n:.2} fills of {len:#x} bytes from the host copy of {:#x}+{:#x} (last {src:#x})", from.0, from.1);
            } else {
                tracing::info!(
                    "done on the card, per frame: {n:.2} copies of {len:#x} bytes from the host copy of {:#x}+{:#x} (last {src:#x}) \
                     to that of {:#x}+{:#x} (last {dst:#x})",
                    from.0,
                    from.1,
                    to.0,
                    to.1
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(from: usize, src: usize, len: usize, level: u32, slot: bool) -> Place {
        Place { from, src, len, level, slot, at: 0 }
    }

    /// A refresh of another host copy over a pool copy's bytes is brought from the pool with the
    /// pool switch alone, and refused with it off; a writer that is no copy done here is refused
    /// whatever is on; a target that cannot be written on the card is refused; the existing forward
    /// is unchanged and does not follow the pool switch.
    #[test]
    fn forward_from_pools() {
        let (off, copies, pools, both) = (
            Forwarding { copies: false, pools: false },
            Forwarding { copies: true, pools: false },
            Forwarding { copies: false, pools: true },
            Forwarding { copies: true, pools: true },
        );
        assert!(!off.any() && copies.any() && pools.any() && both.any());
        // A pool copy: no host copy, a copy done here, in a pool.
        for how in [off, copies] {
            assert_eq!(forward_from(how, true, false, true, || true), None);
        }
        for how in [pools, both] {
            assert_eq!(forward_from(how, true, false, true, || true), Some(Brought::Pool));
        }
        // Not in a pool: refused.
        assert_eq!(forward_from(pools, true, false, true, || false), None);
        // A read-back or a value (no host copy, no copy done here): refused whatever is on, and
        // the pool is not even looked at.
        for how in [off, copies, pools, both] {
            assert_eq!(forward_from(how, true, false, false, || panic!("looked at a pool")), None);
        }
        // The other host copy cannot be written on the card.
        for how in [copies, pools, both] {
            assert_eq!(forward_from(how, false, false, true, || true), None);
            assert_eq!(forward_from(how, false, true, false, || true), None);
        }
        // A copy through a host copy: only the old switch.
        assert_eq!(forward_from(off, true, true, false, || true), None);
        assert_eq!(forward_from(pools, true, true, false, || true), None);
        assert_eq!(forward_from(copies, true, true, false, || true), Some(Brought::Copy));
        assert_eq!(forward_from(both, true, true, true, || true), Some(Brought::Copy));
    }

    /// Every place's bytes lie in a span of its host copy and level, as far
    /// from the span's start in the buffer as in title memory; spans do not
    /// meet; slots are on 256 bytes.
    fn laid_out_right(places: &[Place], spans: &[Span]) {
        for p in places {
            assert!(!p.slot || p.at.is_multiple_of(256), "{p:?}");
            spans
                .iter()
                .find(|s| {
                    places[s.first].from == p.from
                        && s.level == p.level
                        && s.src <= p.src
                        && p.src + p.len <= s.src + s.len
                        && s.at + (p.src - s.src) as u64 == p.at
                })
                .unwrap_or_else(|| panic!("no span holds {p:?}: {spans:?}"));
        }
        let mut by_at: Vec<(u64, u64)> = spans.iter().map(|s| (s.at, s.at + s.len as u64)).collect();
        by_at.sort_unstable();
        assert!(by_at.windows(2).all(|w| w[0].1 <= w[1].0), "{by_at:?}");
    }

    /// The fills of one frame's constant buffers, one after the other in the
    /// title's ring: one copy instead of one each.
    #[test]
    fn places_next_to_each_other_are_one_copy() {
        let mut places: Vec<Place> =
            (0..40).map(|n| place(7, 0x1000 + n * 0x300, if n % 2 == 0 { 0x290 } else { 0x1e0 }, 0, true)).collect();
        let spans = lay_out(&mut places, 4096);
        assert_eq!(spans.len(), 1);
        laid_out_right(&places, &spans);
    }

    /// Gaps over the limit, other host copies and other levels are copies of
    /// their own.
    #[test]
    fn far_places_other_copies_and_levels_are_apart() {
        let mut places = vec![
            place(7, 0x1000, 0x100, 0, true),
            place(7, 0x1100, 0x100, 0, true),
            place(7, 0x1200 + 8192, 0x100, 0, true),
            place(9, 0x1300, 0x100, 0, true),
            place(7, 0x1400, 0x100, 1, false),
        ];
        let spans = lay_out(&mut places, 4096);
        assert_eq!(spans.len(), 4);
        laid_out_right(&places, &spans);
    }

    /// A slot place not on 256 bytes in title memory gets a copy of its own
    /// on 256 bytes here; other places off 256 bytes keep their offset.
    #[test]
    fn slots_stay_on_256_bytes() {
        let mut places = vec![
            place(7, 0x1000, 0x100, 0, true),
            place(7, 0x1110, 0x40, 0, true),
            place(7, 0x1150, 0x40, 0, false),
            place(7, 0x1200, 0x100, 0, true),
        ];
        let spans = lay_out(&mut places, 4096);
        laid_out_right(&places, &spans);
        assert_eq!(places[1].at % 256, 0);
        assert_eq!(places[2].at % 256, 0x50);
        assert!(spans.len() <= 3, "{spans:?}");
    }

    /// No joining: every place its own copy on 256 bytes, as before.
    #[test]
    fn no_gap_is_a_copy_for_each_place() {
        let mut places: Vec<Place> = (0..5).rev().map(|n| place(7, 0x1010 + n * 0x100, 0x80, 0, n % 2 == 0)).collect();
        let spans = lay_out(&mut places, 0);
        assert_eq!(spans.len(), 5);
        assert!(places.iter().enumerate().all(|(i, p)| p.at == i as u64 * 256));
        laid_out_right(&places, &spans);
    }

    /// Places that overlap or repeat share the bytes.
    #[test]
    fn overlapping_places_share_bytes() {
        let mut places = vec![place(7, 0x2000, 0x200, 0, true), place(7, 0x2100, 0x200, 0, false), place(7, 0x2000, 0x40, 0, true)];
        let spans = lay_out(&mut places, 4096);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].len, 0x300);
        laid_out_right(&places, &spans);
    }

    #[test]
    fn largest_join_gap_does_not_wrap() {
        let mut places = vec![place(7, 0x1000, 0x100, 0, true), place(7, 0x4000, 0x100, 0, true)];
        let spans = lay_out(&mut places, usize::MAX);
        assert_eq!(spans.len(), 1);
        laid_out_right(&places, &spans);
    }

    fn copy(dst: usize, src: usize, len: usize, asked: bool) -> Does {
        Does::Copy { dst, src, len, asked }
    }

    fn fill(src: usize, len: usize, asked: bool) -> Does {
        Does::Fill { src, len, asked, to: true, slot: true }
    }

    fn stuck(src: usize, len: usize) -> Does {
        Does::Fill { src, len, asked: false, to: false, slot: false }
    }

    /// [`plan_with`] without fills served by copies at their place.
    fn plan(does: &[Does], stage: u32, by_order: bool, behind: &mut Option<(usize, usize)>) -> Result<Vec<(usize, u32)>, &'static str> {
        plan_with(does, stage, by_order, false, behind, &mut Vec::new())
    }

    /// What is done on the card, as (place, level), in stage 2.
    fn planned(does: &[Does]) -> Vec<(usize, u32)> {
        plan(does, 2, true, &mut None).unwrap()
    }

    /// The tests of the learned pages run one at a time, the registry
    /// forgotten between them: the pages are global, and heap reuse gives
    /// one test's leftovers to the next.
    fn learned_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        late::reset();
        guard
    }

    /// A place written between sending and landing is learned, page by page;
    /// one left alone is not.
    #[test]
    fn places_written_after_sending_are_learned() {
        let _guard = learned_test_lock();
        // Two pages of memory of our own, page-aligned, as title memory.
        let memory = vec![0u8; 4 * 4096];
        let page = (memory.as_ptr() as usize).next_multiple_of(4096);
        late::forget_pages(page, page + 2 * 4096);
        let (kept, changed) = (page, page + 4096 + 64);
        // What the card read: the bytes as they were, at 0 and 256 of the
        // buffer between.
        let sent = [(kept, 32, 0), (changed, 240, 256)];
        let card = vec![0u8; 512];
        // SAFETY: inside `memory`.
        unsafe { *(changed as *mut u8).add(88) = 1 };
        assert!(!late::written(kept, kept + 32) && !late::written(changed, changed + 240));
        late::compare(&sent, &card);
        assert!(!late::written(kept, kept + 32));
        assert!(late::written(changed, changed + 240));
        // The whole page: another constant buffer in it waits too.
        assert!(late::written(page + 4096, page + 4096 + 16));
        drop(memory);
    }

    /// A fill the CPU did into upload memory, whose place the title wrote
    /// again before landing, is learned; one that still matches is not.
    #[test]
    fn fills_done_on_the_cpu_are_learned_too() {
        let _guard = learned_test_lock();
        let memory = vec![0u8; 4 * 4096];
        let page = (memory.as_ptr() as usize).next_multiple_of(4096);
        late::forget_pages(page, page + 2 * 4096);
        let (kept, changed) = (page + 16, page + 4096 + 0xbd0);
        // The upload memory each was filled into: the bytes as they were.
        let upload = vec![0u8; 1024];
        let up = upload.as_ptr() as usize;
        let cpu = [(up, kept, 32), (up + 512, changed, 0x220)];
        // SAFETY: inside `memory`.
        unsafe { *(changed as *mut u8).add(0x100) = 7 };
        late::landed_cpu(&cpu);
        assert!(!late::written(kept, kept + 32));
        assert!(late::written(changed, changed + 0x220));
        drop((memory, upload));
    }

    /// Only what is asked for is taken, all of it, and a step that stands
    /// in none of their ways stays where it is.
    #[test]
    fn steps_apart_from_one_another_are_taken() {
        let does = [
            copy(1000, 5000, 100, false),
            fill(2000, 64, true),
            Does::Refresh { shadow: 1, from: 0, to: 9000 },
            copy(3000, 6000, 100, true),
            fill(1000, 64, false),
            Does::Read { from: 3100, to: 4000, asked: false },
            stuck(3100, 5),
        ];
        assert_eq!(planned(&does), [(1, 0), (3, 0)]);
        // Two fills of the same bytes.
        assert_eq!(plan(&[fill(0, 64, true), fill(32, 64, true)], 1, true, &mut None), Ok(vec![(0, 0), (1, 0)]));
        assert_eq!(plan(&[fill(0, 64, false)], 1, true, &mut None), Ok(vec![]));
        // Ends that touch are apart.
        let does = [
            copy(1000, 5000, 100, true),
            copy(900, 9000, 100, false),
            copy(1100, 9000, 5, false),
            copy(4900, 9000, 100, false),
        ];
        assert_eq!(planned(&does), [(0, 0)]);
    }

    /// What depends on a taken step, or it on it, is taken too, on the level
    /// the order of the steps asks for.
    #[test]
    fn steps_that_depend_on_one_another_are_taken_in_order() {
        let taken = copy(1000, 5000, 100, true);
        // Reads what it writes, behind and ahead of it.
        assert_eq!(planned(&[taken, fill(1099, 64, false)]), [(0, 0), (1, 1)]);
        assert_eq!(planned(&[fill(1099, 64, false), taken]), [(0, 0), (1, 1)]);
        assert_eq!(planned(&[taken, copy(7000, 1050, 10, false)]), [(0, 0), (1, 1)]);
        // Writes what it reads, and what it writes.
        assert_eq!(planned(&[copy(5099, 9000, 1, false), taken]), [(0, 0), (1, 1)]);
        assert_eq!(planned(&[taken, copy(5099, 9000, 1, false)]), [(0, 0), (1, 1)]);
        assert_eq!(planned(&[taken, copy(999, 9000, 2, false)]), [(0, 0), (1, 1)]);
        // The same list twice.
        assert_eq!(planned(&[taken, taken]), [(0, 0), (1, 1)]);
        // A chain, with steps apart from it in between, and two fills of one
        // copy on one level.
        let does = [
            copy(8000, 7000, 50, false),
            taken,
            copy(2000, 1010, 20, false),
            fill(90_000, 10, false),
            fill(2000, 20, false),
            fill(2010, 20, true),
            copy(1000, 2005, 5, false),
            fill(1000, 100, false),
        ];
        assert_eq!(planned(&does), [(1, 0), (2, 1), (4, 2), (5, 2), (6, 2), (7, 3)]);
        // A fill is in nobody's way.
        assert_eq!(planned(&[taken, fill(5000, 100, false)]), [(0, 0)]);
        // A copy ahead that a taken one only shares its source with.
        assert_eq!(planned(&[copy(7000, 5000, 10, false), taken]), [(1, 0)]);
    }

    /// A copy at its place in a list is in the way of what reads or writes its
    /// bytes behind it, not of what did ahead of it.
    #[test]
    fn copies_at_their_place_stand_in_the_way_of_what_is_behind_them() {
        let placed = Does::Placed { dst: 2000, src: 3000, len: 64 };
        let behind = |does: &[Does]| {
            let mut found = None;
            let refused = plan(does, 2, true, &mut found);
            assert!(refused.is_ok() || found.is_some() && refused == Err(BEHIND_PLACED));
            assert_eq!(plan(does, 2, false, &mut None).is_err(), does.len() > 1 && !matches!(does, [_, Does::Fill { src: 5000, .. }]));
            found
        };
        assert_eq!(behind(&[fill(2032, 64, true), placed]), None);
        assert_eq!(behind(&[placed, fill(2032, 64, true)]), Some((0, 1)));
        assert_eq!(behind(&[placed, fill(5000, 64, true)]), None);
        assert_eq!(behind(&[fill(2000, 8, true), placed, fill(2000, 8, true)]), Some((1, 2)));
        // One that writes what it copies from, and one that writes over it.
        assert_eq!(behind(&[copy(3000, 5000, 8, true), placed]), None);
        assert_eq!(behind(&[placed, copy(3000, 5000, 8, true)]), Some((0, 1)));
        assert_eq!(behind(&[copy(2060, 5000, 8, true), placed]), None);
        assert_eq!(behind(&[placed, copy(2060, 5000, 8, true)]), Some((0, 1)));
    }

    /// With `DARNER_PLACED_FILLS`: (what is done in front, fills served by a
    /// copy at its place), or why not.
    fn serving(does: &[Does]) -> Result<(Vec<(usize, u32)>, Vec<(usize, usize)>), &'static str> {
        let mut served = Vec::new();
        plan_with(does, 2, true, true, &mut None, &mut served).map(|chosen| (chosen, served))
    }

    /// A fill behind a copy at its place that reads only what the copy writes
    /// is given the copy's bytes and stands in nobody's way; anything else
    /// behind the copy that touches its bytes refuses as before.
    #[test]
    fn fills_behind_a_copy_at_its_place_are_shown_its_bytes() {
        let placed = Does::Placed { dst: 2000, src: 3000, len: 64 };
        // Inside it, at its ends, and twice.
        assert_eq!(serving(&[placed, fill(2032, 32, true)]), Ok((vec![], vec![(1, 0)])));
        assert_eq!(serving(&[placed, fill(2000, 64, true), fill(2000, 8, true)]), Ok((vec![], vec![(1, 0), (2, 0)])));
        // Beside it, the others are still done in front; ahead of it, it
        // reads what was there before.
        assert_eq!(serving(&[placed, fill(2000, 8, true), fill(5000, 8, true)]), Ok((vec![(2, 0)], vec![(1, 0)])));
        assert_eq!(serving(&[fill(2000, 8, true), placed]), Ok((vec![(0, 0)], vec![])));
        // Without the switch, refused as before.
        assert_eq!(plan(&[placed, fill(2032, 32, true)], 2, true, &mut None), Err(BEHIND_PLACED));
        // Past its end: part of it is not the copy's.
        assert_eq!(serving(&[placed, fill(2032, 64, true)]), Err(BEHIND_PLACED));
        // A later copy at its place over part of it decides, and does not
        // hold all of it.
        let over = Does::Placed { dst: 2040, src: 4000, len: 8 };
        assert_eq!(serving(&[placed, over, fill(2000, 64, true)]), Err(BEHIND_PLACED));
        assert_eq!(serving(&[placed, over, fill(2040, 8, true)]), Ok((vec![], vec![(2, 1)])));
        // Something behind it reads its bytes on the CPU: title memory, where
        // they are only once the flights have landed.
        assert_eq!(serving(&[placed, fill(2000, 8, true), Does::Read { from: 2010, to: 2012, asked: false }]), Err(BEHIND_PLACED));
        assert_eq!(serving(&[placed, fill(2000, 8, true), fill(2050, 4, false)]), Err(BEHIND_PLACED));
        assert_eq!(serving(&[placed, fill(2000, 8, true), Does::Placed { dst: 6000, src: 2010, len: 8 }]), Err(BEHIND_PLACED));
        // A copy behind it in its way still refuses.
        assert_eq!(serving(&[placed, fill(2000, 8, true), copy(2000, 5000, 8, true)]), Err(BEHIND_PLACED));
    }

    /// Whatever the steps, done level by level (in a level every read
    /// before every write) they read and leave what they read and leave one
    /// after the other, the CPU's steps ahead of all of them.
    #[test]
    fn levels_do_what_the_order_does() {
        let mut seed = 12345u32;
        let mut random = move |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 16) % n
        };
        let (mut done, mut refused) = (0, 0);
        for _ in 0..4000 {
            let does: Vec<Does> = (0..2 + random(9))
                .map(|_| {
                    let (at, other, len) = (random(60) as usize, random(60) as usize, 1 + random(8) as usize);
                    let asked = random(4) == 0;
                    match random(8) {
                        0..4 => copy(at, other, len, asked),
                        4..6 => fill(at, len, asked),
                        6 => stuck(at, len),
                        _ => Does::Read { from: at, to: at + len, asked: false },
                    }
                })
                .collect();
            let Ok(chosen) = plan(&does, 2, true, &mut None) else {
                refused += 1;
                continue;
            };
            done += 1;
            let start: Vec<u32> = (0..80).collect();
            // One after the other: what each reads, and what is left.
            let mut memory = start.clone();
            let mut wanted = Vec::new();
            for d in &does {
                let (from, to) = match *d {
                    Does::Read { from, to, .. } => (from, to),
                    _ => reads_writes(d).unwrap().0,
                };
                wanted.push(memory[from..to].to_vec());
                if let Does::Copy { dst, src, len, .. } = *d {
                    memory.copy_within(src..src + len, dst);
                }
            }
            // The CPU's, then the card's.
            let mut cpu = start.clone();
            let taken = |i: usize| chosen.iter().any(|c| c.0 == i);
            for (i, d) in does.iter().enumerate().filter(|&(i, _)| !taken(i)) {
                let (from, to) = match *d {
                    Does::Read { from, to, .. } => (from, to),
                    _ => reads_writes(d).unwrap().0,
                };
                assert_eq!(cpu[from..to], wanted[i][..], "step {i} of {does:?}");
                if let Does::Copy { dst, src, len, .. } = *d {
                    cpu.copy_within(src..src + len, dst);
                }
            }
            let mut card = cpu.clone();
            for level in 0..=chosen.iter().map(|c| c.1).max().unwrap_or(0) {
                let of: Vec<usize> = chosen.iter().filter(|c| c.1 == level).map(|c| c.0).collect();
                let before = card.clone();
                for i in of {
                    let ((from, to), (dst, _)) = reads_writes(&does[i]).unwrap();
                    assert_eq!(before[from..to], wanted[i][..], "step {i} of {does:?}: {chosen:?}");
                    if matches!(does[i], Does::Copy { .. }) {
                        card[dst..dst + to - from].copy_from_slice(&before[from..to]);
                    }
                }
            }
            assert_eq!(card, memory, "{does:?}: {chosen:?}");
        }
        assert!(done > 500 && refused > 100, "{done} {refused}");
    }

    /// What cannot be done on the card refuses the lot, where it stands in
    /// the way.
    #[test]
    fn a_fill_behind_a_copy_at_its_place_reads_where_the_copy_does() {
        let fill = |src| Does::Fill { src, len: 0x100, asked: true, to: true, slot: true };
        let mut does = vec![
            fill(0x1000),
            Does::Placed { dst: 0x1000, src: 0x9000, len: 0x200 },
            fill(0x1080),
            fill(0x1180),
        ];
        // Ahead of the copy: as it was. Behind it and inside: from the source. Partly outside: as it was.
        assert_eq!(read_behind_placed(&mut does, &[(0x1000, 0x1200)]), 1);
        assert!(matches!(does[0], Does::Fill { src: 0x1000, .. }));
        assert!(matches!(does[2], Does::Fill { src: 0x9080, .. }));
        assert!(matches!(does[3], Does::Fill { src: 0x1180, .. }));
        // The one partly outside is still in the copy's way; without it nothing is.
        assert_eq!(plan(&does, 2, true, &mut None), Err(BEHIND_PLACED));
        does.pop();
        assert!(plan(&does, 2, true, &mut None).is_ok());
        // A buffer copy between them that writes what the fill reads: left alone.
        let mut does = vec![
            Does::Placed { dst: 0x1000, src: 0x9000, len: 0x200 },
            Does::Copy { dst: 0x1040, src: 0x5000, len: 0x80, asked: false },
            fill(0x1080),
        ];
        assert_eq!(read_behind_placed(&mut does, &[(0x1000, 0x1200)]), 0);
        // Nothing in the air writes any of it: the CPU's fill is right.
        let mut does = vec![Does::Placed { dst: 0x1000, src: 0x9000, len: 0x200 }, Does::Fill { src: 0x1080, len: 0x100, asked: false, to: true, slot: true }];
        assert_eq!(read_behind_placed(&mut does, &[(0x4000, 0x5000)]), 0);
        // Two copies in a row: the bytes are followed back through both.
        let mut does = vec![
            Does::Placed { dst: 0x9000, src: 0x7000, len: 0x200 },
            Does::Placed { dst: 0x1000, src: 0x9000, len: 0x200 },
            fill(0x1080),
        ];
        assert_eq!(read_behind_placed(&mut does, &[(0x1000, 0x1200)]), 1);
        assert!(matches!(does[2], Does::Fill { src: 0x7080, .. }));
    }

    /// A copy of `does[i]` for [`pick3`] with both sides host copies in the card's memory,
    /// buffers `src_buf` and `dst_buf`, the destination's host copy 7, and nothing in the way.
    fn cand(i: usize, src_buf: usize, dst_buf: usize) -> Cand {
        Cand {
            i,
            src: Side::Card,
            dst: Side::Card,
            dst_copy: 7,
            src_buf,
            dst_buf,
            lands: true,
            flights: false,
            heap: false,
            mapped: true,
        }
    }

    /// [`pick3`] with no placed texture anywhere.
    fn picked3(does: &[Does], cands: &[Cand]) -> Vec<Result<(), &'static str>> {
        pick3(does, cands, |_, _| false)
    }

    #[test]
    fn three_takes_copies_apart_from_everything() {
        let does = [
            copy(0x10_000, 0x20_000, 0x1000, false),
            fill(0x50_000, 64, false),
            Does::Read { from: 0x60_000, to: 0x61_000, asked: false },
            // Reads only what the first copy reads.
            copy(0x30_000, 0x20_800, 0x100, false),
        ];
        assert_eq!(picked3(&does, &[cand(0, 1, 2), cand(3, 1, 2)]), vec![Ok(()), Ok(())]);
    }

    #[test]
    fn three_refuses_a_side_not_in_the_cards_memory() {
        let does = [copy(0x10_000, 0x20_000, 0x100, false)];
        for (side, why) in [(Side::None, R3_NONE), (Side::InPlace, R3_IN_PLACE), (Side::Pc, R3_PC), (Side::System, R3_SYSTEM)] {
            let mut src = cand(0, 1, 2);
            src.src = side;
            let mut dst = cand(0, 1, 2);
            dst.dst = side;
            assert_eq!(picked3(&does, &[src]), vec![Err(why)], "source {side:?}");
            assert_eq!(picked3(&does, &[dst]), vec![Err(why)], "destination {side:?}");
        }
    }

    #[test]
    fn three_refuses_each_check_of_the_copy_itself() {
        let does = [copy(0x10_000, 0x20_000, 0x100, false), copy(0x10_000, 0x10_080, 0x100, false), copy(0x40_000, 0x50_000, 0, false)];
        let with = |f: fn(&mut Cand)| {
            let mut c = cand(0, 1, 2);
            f(&mut c);
            picked3(&does[..1], &[c])
        };
        assert_eq!(with(|c| c.lands = false), vec![Err(R3_STAYS)]);
        assert_eq!(with(|c| c.flights = true), vec![Err(R3_FLIGHTS)]);
        assert_eq!(with(|c| c.heap = true), vec![Err(R3_HEAP)]);
        assert_eq!(with(|c| c.mapped = false), vec![Err(R3_MAPPED)]);
        assert_eq!(with(|c| c.dst_buf = c.src_buf), vec![Err(R3_ONE_BUFFER)]);
        assert_eq!(picked3(&does[1..2], &[cand(0, 1, 2)]), vec![Err(R3_SELF)]);
        assert_eq!(picked3(&does[2..], &[cand(0, 1, 2)]), vec![Err(R3_EMPTY)]);
        assert_eq!(pick3(&does[..1], &[cand(0, 1, 2)], |at, len| (at, len) == (0x10_000, 0x100)), vec![Err(R3_TEXTURE)]);
    }

    #[test]
    fn three_refuses_all_when_a_step_of_ours_runs() {
        let does = [copy(0x10_000, 0x20_000, 0x100, false), Does::Run, copy(0x30_000, 0x40_000, 0x100, false)];
        assert_eq!(picked3(&does, &[cand(0, 1, 2), cand(2, 1, 2)]), vec![Err(R3_RUN), Err(R3_RUN)]);
    }

    #[test]
    fn three_refuses_overlapping_copies() {
        // The second reads what the first writes: each is in the other's way.
        let chain = [copy(0x10_000, 0x20_000, 0x100, false), copy(0x30_000, 0x10_080, 0x100, false)];
        assert_eq!(picked3(&chain, &[cand(0, 1, 2), cand(1, 3, 4)]), vec![Err(R3_OVERLAP), Err(R3_OVERLAP)]);
        // Two writes of the same bytes.
        let twice = [copy(0x10_000, 0x20_000, 0x100, false), copy(0x10_040, 0x40_000, 0x100, false)];
        assert_eq!(picked3(&twice, &[cand(0, 1, 2), cand(1, 3, 2)]), vec![Err(R3_OVERLAP), Err(R3_OVERLAP)]);
        // A copy that stays on the CPU (flights hold it up, stage 2 did not take it) and writes
        // the source.
        let stayed = [copy(0x20_000, 0x70_000, 0x10, true), copy(0x10_000, 0x20_000, 0x100, false)];
        assert_eq!(picked3(&stayed, &[cand(1, 1, 2)]), vec![Err(R3_OVERLAP)]);
    }

    /// What the title's CPU writes at a source reaches the card with the submission's sends,
    /// ahead of our list, so the copy reads it; CPU writes the submission itself makes while it
    /// is prepared do not, ahead of the copy or behind it: the copy is left to the CPU, where
    /// it reads title memory in the steps' order.
    #[test]
    fn three_leaves_a_source_the_submission_writes_on_the_cpu() {
        let ahead = [
            Does::Placed { dst: 0x20_000, src: 0x90_000, len: 0x40 },
            copy(0x10_000, 0x20_000, 0x100, false),
        ];
        assert_eq!(picked3(&ahead, &[cand(1, 1, 2)]), vec![Err(R3_WRITTEN)]);
        let behind = [
            copy(0x10_000, 0x20_000, 0x100, false),
            copy(0x20_0f0, 0x90_000, 0x40, false),
        ];
        assert_eq!(picked3(&behind, &[cand(0, 1, 2)]), vec![Err(R3_OVERLAP)]);
        // Read where it is (title memory as the title left it, sent ahead): taken.
        let alone = [fill(0x20_000, 0x100, false), copy(0x10_000, 0x20_000, 0x100, false)];
        assert_eq!(picked3(&alone, &[cand(1, 1, 2)]), vec![Ok(())]);
    }

    #[test]
    fn three_refuses_a_destination_read_behind_it_only() {
        let copied = copy(0x10_000, 0x20_000, 0x100, false);
        let texture = Does::Read { from: 0x10_080, to: 0x10_200, asked: false };
        let refresh_other = Does::Refresh { shadow: 9, from: 0x10_000, to: 0x10_100 };
        let refresh_same = Does::Refresh { shadow: 7, from: 0x10_000, to: 0x10_100 };
        let placed = Does::Placed { dst: 0x80_000, src: 0x10_010, len: 0x10 };
        for (step, why) in [
            (texture, R3_READ_BEHIND),
            (stuck(0x10_0f0, 0x20), R3_READ_BEHIND),
            (fill(0x10_0f0, 0x20, false), R3_READ_BEHIND),
            (placed, R3_READ_BEHIND),
            (refresh_other, R3_REFRESHED),
        ] {
            assert_eq!(picked3(&[copied, step], &[cand(0, 1, 2)]), vec![Err(why)], "{step:?} behind");
            assert_eq!(picked3(&[step, copied], &[cand(1, 1, 2)]), vec![Ok(())], "{step:?} ahead");
        }
        assert_eq!(picked3(&[copied, refresh_same], &[cand(0, 1, 2)]), vec![Ok(())]);
    }

    #[test]
    fn three_refuses_a_buffer_read_by_one_copy_and_written_by_another() {
        let does = [copy(0x10_000, 0x20_000, 0x100, false), copy(0x30_000, 0x40_000, 0x100, false)];
        // The second reads buffer 2, which the first writes (other bytes of it).
        assert_eq!(picked3(&does, &[cand(0, 1, 2), cand(1, 2, 3)]), vec![Ok(()), Err(R3_BUFFERS)]);
        // The second writes buffer 1, which the first reads.
        assert_eq!(picked3(&does, &[cand(0, 1, 2), cand(1, 4, 1)]), vec![Ok(()), Err(R3_BUFFERS)]);
        // Read by both, written by both: one state each.
        assert_eq!(picked3(&does, &[cand(0, 1, 2), cand(1, 1, 2)]), vec![Ok(()), Ok(())]);
        // A refused copy does not hold its buffers.
        let mut refused = cand(0, 1, 2);
        refused.lands = false;
        assert_eq!(picked3(&does, &[refused, cand(1, 2, 1)]), vec![Err(R3_STAYS), Ok(())]);
    }

    #[test]
    fn steps_in_the_way_are_refused() {
        let taken = copy(1000, 5000, 100, true);
        assert!(plan(&[taken, Does::Run], 2, true, &mut None).is_err());
        // A texture that itself waits for flights; a fill that cannot be
        // taken but waits.
        assert!(plan(&[taken, Does::Read { from: 1, to: 2, asked: true }], 2, true, &mut None).is_err());
        assert!(plan(&[Does::Fill { src: 1, len: 1, asked: true, to: false, slot: false }], 2, true, &mut None).is_err());
        // Reads on the CPU of what it writes: behind it, not ahead of it.
        for read in [Does::Read { from: 900, to: 1001, asked: false }, stuck(1050, 3)] {
            assert!(plan(&[taken, read], 2, true, &mut None).is_err(), "{read:?} behind");
            assert_eq!(planned(&[read, taken]), [(1, 0)], "{read:?} ahead");
        }
        // Also of what is taken along.
        assert!(plan(&[taken, copy(3000, 1000, 10, false), stuck(3005, 1)], 2, true, &mut None).is_err());
        // Into itself, and copies without stage 2.
        assert!(plan(&[copy(1000, 1050, 100, true)], 2, true, &mut None).is_err());
        assert!(plan(&[taken], 1, true, &mut None).is_err());
        assert!(plan(&[fill(1000, 4, true), copy(1000, 5000, 100, false)], 1, true, &mut None).is_err());
    }

    #[test]
    fn a_refresh_of_another_host_copy_is_seen() {
        let does = [Does::Refresh { shadow: 7, from: 100, to: 200 }];
        assert!(!elsewhere(&does, 7, 100, 200));
        assert!(elsewhere(&does, 8, 199, 300));
        assert!(!elsewhere(&does, 8, 200, 300));
    }

    /// A value written behind a flight, or a read-back, is in no host copy
    /// before it lands.
    #[test]
    fn what_no_host_copy_holds_is_refused() {
        let writers = [Writer { shadow: None, from: 100, to: 108, copy: false }];
        assert!(holder(&writers, 104, 120, true).is_err());
    }

    /// A flight's `texture_back_ranges` reach title memory only when `texback::land`
    /// runs at landing: `writers` records `Writer { shadow: None }` for them so
    /// `holder` refuses to serve stale `Shadow` bytes over `[from, to)`.
    #[test]
    fn flight_texture_back_ranges_refuse_stale_shadow_holder() {
        use crate::memcalls::sys::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        const LEN: usize = 64 << 10;
        // SAFETY: private committed test pages kept alive for the registered Shadow.
        let start = unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
        assert_ne!(start, 0);
        crate::shadow::register(start, start as u64, LEN as u64);
        let shadow = crate::shadow::find(start as u64, 64).expect("registered shadow");
        // Without an in-flight texture readback, the registered Shadow holds `[start + 256, start + 320)`.
        assert!(holder(&[], start + 256, start + 320, true).is_ok());

        let items = [Late::Run(Flight {
            number: 1,
            fence: 1,
            lists: Vec::new(),
            order: Vec::new(),
            card: None,
            back: vec![(shadow.clone(), vec![(start, start + 4096)])],
            own: None,
            texture_back_ranges: vec![(start + 256, start + 512)],
        })];
        let active = writers(&items);
        assert!(
            active.iter().any(|w| w.shadow.is_none() && (w.from, w.to) == (start + 256, start + 512) && !w.copy),
            "writers must record Writer {{ shadow: None }} for flight.texture_back_ranges"
        );
        // Overlapping the pending texture readback refuses the stale Shadow copy.
        assert_eq!(holder(&active, start + 300, start + 364, true).err(), Some("a read-back or a value behind a flight is written there"));
        // Non-overlapping bytes in the same Shadow remain accessible.
        assert!(holder(&active, start + 1024, start + 1088, true).is_ok());
    }

    /// A step left to the CPU that reads, or writes, what a copy into a pool not landed writes
    /// holds the submission up; a copy with a host copy, a read-back, or bytes beside it do not.
    #[test]
    fn steps_on_the_cpu_wait_for_copies_into_pools() {
        let Some(host) = host() else {
            return; // no host GPU
        };
        let pool = [Writer { shadow: None, from: 0x1000, to: 0x1100, copy: true }];
        let list = host.new_list().unwrap();
        list.deferred().copies.push(Step::Fill(0x9000, 0x2000, 0x10, None));
        assert!(!pool_copy_read(&pool, &[&list], None), "beside it");
        assert!(!pool_copy_read(&[], &[&list], None), "no copy in the air");
        // A read-back (no copy) and a texture read-back's range are not pool copies.
        let other = [Writer { shadow: None, from: 0x2000, to: 0x2010, copy: false }];
        assert!(!pool_copy_read(&other, &[&list], None));
        for step in [
            Step::Fill(0x9000, 0x10f0, 0x20, None),
            Step::Copy(0x5000, 0x1080, 0x10),
            Step::Copy(0x10ff, 0x5000, 0x10),
        ] {
            let list = host.new_list().unwrap();
            list.deferred().copies.push(step);
            assert!(pool_copy_read(&pool, &[&list], None));
        }
        // Empty ranges meet nothing.
        let list = host.new_list().unwrap();
        list.deferred().copies.push(Step::Copy(0x1000, 0x5000, 0));
        assert!(!pool_copy_read(&pool, &[&list], None));
    }

    /// Reads are all before writes, between two buffers and within one, and
    /// the buffers are usable in the lists that follow in the same call.
    #[test]
    fn the_card_copies_what_is_recorded() {
        let _one = crate::watch::one_view_test();
        let Some(host) = host() else {
            return; // no host GPU
        };
        let (a, a_data) = host.shared_buffer(1 << 16).unwrap();
        let (b, b_data) = host.shared_buffer(1 << 16).unwrap();
        // SAFETY: mappings of 64 KiB.
        let (a_bytes, b_bytes) =
            unsafe { (std::slice::from_raw_parts_mut(a_data, 1 << 16), std::slice::from_raw_parts_mut(b_data, 1 << 16)) };
        for (i, (x, y)) in a_bytes.iter_mut().zip(b_bytes.iter_mut()).enumerate() {
            (*x, *y) = (i as u8 ^ (i >> 8) as u8, 0xee);
        }
        let was = a_bytes.to_vec();
        let own = host.own_list().unwrap();
        // Within `a` (there and back), from `a` to `b`, and a read alone.
        record(
            Some(&[]),
            &own.list.list,
            &own.between,
            &[(&a, 33, 0, 100), (&a, 2000, 256, 100), (&a, 5001, 512, 7), (&a, 9, 1024, 4)],
            &[(&a, 2000, 0, 100), (&a, 33, 256, 100), (&b, 77, 512, 7)],
            PoolSteps::default(),
        );
        // A level behind it, of what it wrote.
        record(None, &own.list.list, &own.between, &[(&b, 77, 2048, 7)], &[(&b, 1077, 2048, 7)], PoolSteps::default());
        own.list.close();
        // A list behind it that uses the buffers in other ways.
        let next = host.new_list().unwrap();
        let (out, out_data) = host.shared_buffer(1 << 16).unwrap();
        // SAFETY: an open list; live buffers.
        unsafe {
            next.list.CopyBufferRegion(&out, 0, &own.between, 1024, 4);
            next.list.CopyBufferRegion(&b, 4096, &a, 33, 100);
        }
        next.close();
        host.execute(&[&own.list, &next]);
        // With the debug layer (`DARNER_D3D12_DEBUG=1`, diagnostics).
        assert_eq!(host.log_messages(), None);
        assert_eq!(a_bytes[2000..2100], was[33..133]);
        assert_eq!(a_bytes[33..133], was[2000..2100]);
        assert_eq!(b_bytes[77..84], was[5001..5008]);
        assert_eq!(b_bytes[1077..1084], was[5001..5008]);
        assert_eq!(b_bytes[4096..4196], was[2000..2100]);
        // SAFETY: a mapping of 64 KiB.
        assert_eq!(unsafe { std::slice::from_raw_parts(out_data, 4) }, &was[9..13]);
        assert!(b_bytes[..77].iter().all(|&x| x == 0xee));
        a_bytes[2000..2100].copy_from_slice(&was[2000..2100]);
        a_bytes[33..133].copy_from_slice(&was[33..133]);
        assert_eq!(a_bytes, &was[..]);
        // As the landing does: its next use records anew.
        POOL.lock().unwrap().push(own);
        let own = host.own_list().unwrap();
        own.list.close();
    }

    /// A fill out of a pool (asked for whatever the flights do) is taken alone: no other fill, no
    /// copy elsewhere comes with it, nor a fill the card cannot be given the bytes of. A title
    /// copy into what it reads does, behind it, at stage 2, and at stage 1 the plan fails (the
    /// caller then plans again without the pool's fills).
    #[test]
    fn a_fill_out_of_a_pool_is_taken_alone() {
        let pool = Does::Fill { src: 0x1000, len: 0x100, asked: true, to: true, slot: true };
        let other = Does::Fill { src: 0x9000, len: 0x100, asked: false, to: true, slot: true };
        let cpu = Does::Fill { src: 0x5000, len: 0x100, asked: false, to: false, slot: false };
        let elsewhere = Does::Copy { dst: 0x2_0000, src: 0x3_0000, len: 0x100, asked: false };
        let at = |does: &[Does], stage| plan(does, stage, false, &mut None).map(|p| p.into_iter().map(|(i, _)| i).collect::<Vec<_>>());
        assert_eq!(at(&[other, pool, cpu, elsewhere], 2), Ok(vec![1]));
        assert_eq!(at(&[other, pool, cpu, elsewhere], 1), Ok(vec![1]));
        let into = Does::Copy { dst: 0x1040, src: 0x3_0000, len: 0x20, asked: false };
        assert_eq!(plan(&[pool, into], 2, false, &mut None), Ok(vec![(0, 0), (1, 1)]));
        assert!(plan(&[pool, into], 1, false, &mut None).is_err());
    }

    /// A fill out of a pool of card memory the CPU maps is done by card steps, with no flight in
    /// the air and no CPU read: the pool's bytes land in the fill's buffer. In a process of its
    /// own with the relay on: `DARNER_RELAY=2 DARNER_CARD_STEPS=2 cargo test --release --locked
    /// --offline -p darner-gpu --lib card_steps::tests::a_fill_out_of_a_pool_is_done_on_the_card
    /// -- --ignored --test-threads=1` (the game must not be running).
    #[test]
    #[ignore = "wants DARNER_RELAY=2 DARNER_CARD_STEPS=2, the card, and a process of its own"]
    fn a_fill_out_of_a_pool_is_done_on_the_card() {
        let Some(host) = host() else {
            return;
        };
        assert!(relay_exact() && stage() == 2, "set DARNER_RELAY=2 DARNER_CARD_STEPS=2");
        const POOL: usize = 64 << 20;
        let base = crate::rebar_pool::make_on(&host.device, 4usize << 30, (1usize << 37) - 1, POOL, 0).expect("a pool");
        // What the title's CPU wrote: two places of the constants' ring.
        let pattern = |at: usize, i: usize| (at * 31 + i * 7 + i / 13) as u8;
        let places = [(0x1234usize, 480usize), (0x4_0000 + 8, 96)];
        for &(at, len) in &places {
            let bytes: Vec<u8> = (0..len).map(|i| pattern(at, i)).collect();
            // SAFETY: inside the pool's mapping; written, not read.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), (base + at) as *mut u8, len) };
        }
        let (buffer, data) = host.shared_buffer(1 << 16).unwrap();
        // SAFETY: a mapping of 64 KiB.
        unsafe { std::ptr::write_bytes(data, 0xee, 1 << 16) };
        let dst = vec![0xddu8; 1024];
        let list = host.new_list().unwrap();
        for (k, &(at, len)) in places.iter().enumerate() {
            list.deferred().copies.push(Step::Fill(dst.as_ptr() as usize + k * 512, base + at, len, Some(FillTo::Buffer(buffer.clone(), 256 + 1024 * k as u64))));
        }
        // One into plain upload memory: the card cannot take it, the CPU does it.
        list.deferred().copies.push(Step::Fill(dst.as_ptr() as usize + 900, base + 0x8000, 16, None));
        let before = DONE[0].load(Ordering::Relaxed);
        let taken = host.card_steps(&[&list], false).expect("steps on the card, nothing in the air");
        assert!(taken.takes(&list, 0) && taken.takes(&list, 1), "both fills with a target are taken");
        assert!(!taken.takes(&list, 2), "the one with none is left to the CPU");
        assert_eq!(DONE[0].load(Ordering::Relaxed) - before, 2);
        host.execute(&[taken.list()]);
        assert_eq!(host.log_messages(), None);
        // SAFETY: the mapping, which the list wrote and has run.
        let got = unsafe { std::slice::from_raw_parts(data, 1 << 16) };
        for (k, &(at, len)) in places.iter().enumerate() {
            let from = 256 + 1024 * k;
            let want: Vec<u8> = (0..len).map(|i| pattern(at, i)).collect();
            assert!(got[from..from + len] == want[..], "the bytes of place {k}");
            assert!(got[from + len..from + 1024].iter().all(|&b| b == 0xee), "nothing past them, place {k}");
        }
        taken.landed();
        // A step of ours runs before the fill: the plan fails, the fill still stands alone.
        let b = host.new_list().unwrap();
        b.deferred().copies.push(Step::Run(Box::new(|| {})));
        b.deferred().copies.push(Step::Fill(dst.as_ptr() as usize + 600, base + places[0].0, places[0].1, Some(FillTo::Buffer(buffer.clone(), 4096))));
        let taken = host.card_steps(&[&b], false).expect("the fill alone, a step of ours before it");
        assert!(taken.takes(&b, 1) && !taken.takes(&b, 0));
        host.execute(&[taken.list()]);
        assert_eq!(host.log_messages(), None);
        let want: Vec<u8> = (0..places[0].1).map(|i| pattern(places[0].0, i)).collect();
        // SAFETY: the mapping, which the list wrote and has run.
        assert!(unsafe { std::slice::from_raw_parts(data.add(4096), want.len()) } == &want[..], "the fill behind a step of ours");
        taken.landed();
        // After the fill the step may write what it reads: left to the CPU.
        let c = host.new_list().unwrap();
        c.deferred().copies.push(Step::Fill(dst.as_ptr() as usize + 600, base + places[0].0, places[0].1, Some(FillTo::Buffer(buffer.clone(), 8192))));
        c.deferred().copies.push(Step::Run(Box::new(|| {})));
        assert!(host.card_steps(&[&c], false).is_none(), "a step of ours behind the fill may write its bytes");
        assert!(crate::rebar_pool::free(base));
    }

    /// A title copy into a pool and a fill reading the copied bytes out of the pool are planned
    /// on the card, the copy first: a fill asked for drags in the copy that writes what it reads
    /// (at stage 2), a copy out of what another copy wrote waits for it, and nothing unrelated
    /// comes along. At stage 1 the plan fails (copies are not done on the card there).
    #[test]
    fn a_title_copy_into_a_pool_is_planned_before_the_fill_that_reads_it() {
        let fill = |src| Does::Fill { src, len: 0x20, asked: true, to: true, slot: false };
        let copy = |dst, src| Does::Copy { dst, src, len: 0x100, asked: false };
        let at = |does: &[Does], stage| plan(does, stage, false, &mut None);
        // Into the pool, then read out of it: copy at level 0, fill at 1.
        assert_eq!(at(&[copy(0x1000, 0x9_0000), fill(0x1040)], 2), Ok(vec![(0, 0), (1, 1)]));
        // A copy elsewhere does not come along.
        assert_eq!(at(&[copy(0x7_0000, 0x9_0000), copy(0x1000, 0x9_0000), fill(0x1040)], 2), Ok(vec![(1, 0), (2, 1)]));
        // A chain: A to B, B to C, C read: three levels.
        assert_eq!(at(&[copy(0x2000, 0x1000), copy(0x3000, 0x2000), fill(0x3040)], 2), Ok(vec![(0, 0), (1, 1), (2, 2)]));
        // A fill ahead of the copy reads the old bytes: the copy stands behind it.
        assert_eq!(at(&[fill(0x1040), copy(0x1000, 0x9_0000)], 2), Ok(vec![(0, 0), (1, 1)]));
        assert!(at(&[copy(0x1000, 0x9_0000), fill(0x1040)], 1).is_err());
    }

    /// A level that reads pool bytes it also writes is a clash; other levels, other bytes, are not.
    #[test]
    fn a_level_that_reads_and_writes_the_same_pool_bytes_clashes() {
        assert!(pool_clash(&[(0, 100, 200)], &[(0, 150, 160)]));
        assert!(pool_clash(&[(1, 100, 200)], &[(1, 199, 300)]));
        assert!(!pool_clash(&[(0, 100, 200)], &[(1, 150, 160)]));
        assert!(!pool_clash(&[(0, 100, 200)], &[(0, 200, 300)]));
        assert!(!pool_clash(&[], &[(0, 0, 10)]));
        assert!(!pool_clash(&[(0, 0, 10)], &[]));
    }

    /// A title copy into a pool of card memory the CPU maps is done on the card, in front of the
    /// submission's lists, with no CPU read or write of the pool: a copy out of the pool into it,
    /// a copy of that, and a fill that reads the last one's bytes (three levels, the pool written
    /// through its destination buffer and read through its whole buffer in turn). The fill's
    /// buffer, and the pool as the CPU's mapping shows it, hold the copied bytes; the debug
    /// layer is silent. A copy across the pool's edge is left to the CPU. In a process of its own
    /// with the relay on: `DARNER_RELAY=2 DARNER_CARD_STEPS=2 cargo test --release --locked
    /// --offline -p darner-gpu --lib card_steps::tests::a_title_copy_into_a_pool_is_done_on_the_card
    /// -- --ignored --nocapture --test-threads=1` (the game must not be running).
    #[test]
    #[ignore = "wants DARNER_RELAY=2 DARNER_CARD_STEPS=2, the card, and a process of its own"]
    fn a_title_copy_into_a_pool_is_done_on_the_card() {
        let Some(host) = host() else {
            return;
        };
        assert!(relay_exact() && stage() == 2, "set DARNER_RELAY=2 DARNER_CARD_STEPS=2");
        const POOL: usize = 64 << 20;
        let base = crate::rebar_pool::make_on(&host.device, 4usize << 30, (1usize << 37) - 1, POOL, 0).expect("a pool");
        let pattern = |i: usize| (i * 29 + i / 7 + 3) as u8;
        // What the title's CPU wrote (it never reads the pool here).
        const LEN: usize = 1000;
        let bytes: Vec<u8> = (0..LEN).map(pattern).collect();
        // SAFETY: inside the pool's mapping; written, not read.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), (base + 0x2000) as *mut u8, LEN) };
        let (buffer, data) = host.shared_buffer(1 << 16).unwrap();
        // SAFETY: a mapping of 64 KiB.
        unsafe { std::ptr::write_bytes(data, 0xee, 1 << 16) };
        let cpu = vec![0xddu8; 1024];
        let list = host.new_list().unwrap();
        {
            let mut steps = list.deferred();
            // (Destination, source, bytes.) A, B, C at 0x2000, 0x5003, 0x9000 (B off the 16).
            steps.copies.push(Step::Copy(base + 0x5003, base + 0x2000, LEN));
            steps.copies.push(Step::Copy(base + 0x9000, base + 0x5003, LEN));
            steps.copies.push(Step::Fill(cpu.as_ptr() as usize, base + 0x9000 + 8, 480, Some(FillTo::Buffer(buffer.clone(), 256))));
        }
        let before = DONE[1].load(Ordering::Relaxed);
        let taken = host.card_steps(&[&list], false).expect("steps on the card, nothing in the air");
        assert!(taken.takes(&list, 0) && taken.takes(&list, 1) && taken.takes(&list, 2), "both copies and the fill are taken");
        assert_eq!(taken.pool_copies, 2);
        assert_eq!(DONE[1].load(Ordering::Relaxed) - before, 2);
        host.execute(&[taken.list()]);
        assert_eq!(host.log_messages(), None);
        // SAFETY: the mapping, which the list wrote and has run.
        let got = unsafe { std::slice::from_raw_parts(data, 1 << 16) };
        assert!(got[256..256 + 480] == bytes[8..488], "the fill read what the copies wrote");
        assert!(got[256 + 480..1024].iter().all(|&b| b == 0xee), "nothing past it");
        // The title's mapping shows what the card wrote (a few words: reads of it are slow).
        for (at, from) in [(0x5003usize, 0usize), (0x9000, 0), (0x9000 + LEN - 1, LEN - 1)] {
            // SAFETY: inside the pool, which the card wrote and has finished.
            assert_eq!(unsafe { ((base + at) as *const u8).read_volatile() }, bytes[from], "the pool at {at:#x}");
        }
        taken.landed();
        // Across the pool's edge: the copy is not taken, and with it nothing is (the fill reads
        // what it writes).
        let edge = host.new_list().unwrap();
        {
            let mut steps = edge.deferred();
            steps.copies.push(Step::Copy(base + POOL - 8, base + 0x2000, 16));
            steps.copies.push(Step::Fill(cpu.as_ptr() as usize + 512, base + POOL - 8, 8, Some(FillTo::Buffer(buffer.clone(), 4096))));
        }
        assert!(host.card_steps(&[&edge], false).is_none(), "a copy across the pool's edge is left to the CPU");
        assert!(crate::rebar_pool::free(base));
    }

    /// Of the pool's fills a plan did not take, the ones that stand alone: a step of ours or a title
    /// copy onto the fill's bytes after it takes it out, before it does not.
    #[test]
    fn pool_fills_stand_alone_unless_something_behind_them_writes_their_bytes() {
        let fill = |src| Does::Fill { src, len: 0x100, asked: true, to: true, slot: true };
        let copy = |dst| Does::Copy { dst, src: 0x9_0000, len: 0x40, asked: false };
        let alone = |does: &[Does]| pool_fills_alone(does).into_iter().map(|(i, _)| i).collect::<Vec<_>>();
        assert_eq!(alone(&[Does::Run, fill(0x1000), fill(0x2000)]), vec![1, 2]);
        assert_eq!(alone(&[fill(0x1000), Does::Run, fill(0x2000)]), vec![2]);
        assert_eq!(alone(&[fill(0x1000), fill(0x2000), Does::Run]), Vec::<usize>::new());
        assert_eq!(alone(&[copy(0x1040), fill(0x1000)]), vec![1]);
        assert_eq!(alone(&[fill(0x1000), copy(0x1040), fill(0x3000)]), vec![2]);
        // Not asked (plain upload memory, or not a pool's): never.
        let other = Does::Fill { src: 0x1000, len: 0x100, asked: false, to: true, slot: true };
        let none = Does::Fill { src: 0x1000, len: 0x100, asked: true, to: false, slot: false };
        assert!(alone(&[other, none]).is_empty());
    }

    /// The whole way, in a process of its own with the relay on:
    /// `DARNER_RELAY=2 DARNER_CARD_STEPS=2 cargo test -p darner-gpu --lib
    /// card_steps -- --ignored --test-threads=1`. A flight's list writes
    /// part of what the next submission's copy reads, the title wrote the
    /// rest; the copy is done on the card behind the flight, and a second
    /// one reads what the first wrote. Title memory ends as on the CPU.
    #[test]
    #[ignore = "wants DARNER_RELAY=2 DARNER_CARD_STEPS=2 and a process of its own"]
    fn a_copy_behind_a_flight_reads_what_the_flight_wrote() {
        use crate::memcalls::sys::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        const LEN: usize = 4 << 20;
        // Without it (`TEST_UNWATCHED=1`) the title's bytes cannot be put in
        // under a flight's writes: the flights that declared them are waited
        // for.
        let write_watch = if std::env::var_os("TEST_UNWATCHED").is_some() { 0 } else { 0x20_0000 };
        let Some(host) = host() else {
            return;
        };
        assert!(relay_exact() && stage() == 2, "set DARNER_RELAY=2 DARNER_CARD_STEPS=2");
        // Two title buffers: in the first a copy within it, from it into the
        // second, and back.
        let (title, start) = {
            // SAFETY: memory of our own, never freed.
            let base = unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE | MEM_COMMIT | write_watch, PAGE_READWRITE) }.cast::<u8>();
            assert!(!base.is_null());
            // SAFETY: `LEN` bytes just committed.
            (unsafe { std::slice::from_raw_parts_mut(base, LEN) }, base as usize)
        };
        const HALF: usize = LEN / 2;
        crate::shadow::register(0x1111, start as u64, HALF as u64);
        crate::shadow::register(0x2222, (start + HALF) as u64, HALF as u64);
        let first = crate::shadow::find(start as u64, 64).unwrap();
        let (slow_from, slow_to) = (host.uav_buffer(64 << 20).unwrap(), host.uav_buffer(64 << 20).unwrap());
        let before = DONE[1].load(Ordering::Relaxed);
        let mut lists = Vec::new();
        for round in 0..8usize {
            // The title writes; then a "shader" of a flight writes 300 bytes
            // of what the copy reads, behind some work.
            let seed = |i: usize| (i * 7 + round * 13 + i / 251) as u8;
            for (i, b) in title[4000..6000].iter_mut().enumerate() {
                *b = seed(i);
            }
            let (upload, data) = host.upload_buffer(4096).unwrap();
            for i in 0..300 {
                // SAFETY: inside the mapping.
                unsafe { data.add(i).write(0x80 | (round * 31 + i) as u8) };
            }
            let a = host.new_list().unwrap();
            first.refresh(&a, start as u64, HALF as u64);
            first.gpu_writes(&a, start as u64, HALF as u64);
            // SAFETY: an open list; live buffers.
            unsafe {
                for _ in 0..24 {
                    a.list.CopyBufferRegion(&slow_to, 0, &slow_from, 0, 64 << 20);
                }
                a.list.CopyBufferRegion(&first.buffer, 4500, &upload, 0, 300);
                crate::barstat::rb(&a.list, &[transition(&first.buffer, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON)]);
            }
            a.close();
            host.execute_own(&a);
            // With the flight in the air, beside what it writes.
            for (i, b) in title[5300..5400].iter_mut().enumerate() {
                *b = seed(1300 + i) ^ 0x5c;
            }
            // Thousands of runs of bytes of its own.
            for b in title[1_700_000..1_708_000].iter_mut().step_by(2) {
                *b = 1 + round as u8;
            }
            // Into the second buffer, and within the first.
            let b = host.new_list().unwrap();
            b.defer_copy((start + HALF + 100) as *mut u8, (start + 4001) as *const u8, 1500);
            b.defer_copy((start + 900_001) as *mut u8, (start + 4400) as *const u8, 777);
            b.defer_copy((start + HALF + 10_000) as *mut u8, (start + 1_700_000) as *const u8, 8000);
            // What depends on them: a copy of the first copy, upload memory
            // filled from that, and the first one's bytes copied over.
            b.defer_copy((start + 1_500_000) as *mut u8, (start + HALF + 600) as *const u8, 700);
            let (staging, staged) = b.upload(host, 4096).unwrap();
            b.defer_fill_buffer(&staging, staged, (start + 1_500_100) as *const u8, 500);
            b.defer_copy((start + HALF + 300) as *mut u8, (start + 8000) as *const u8, 64);
            b.close();
            host.execute_own(&b);
            // What the first wrote, read by the next submission.
            let c = host.new_list().unwrap();
            c.defer_copy((start + 1_200_000) as *mut u8, (start + HALF + 100) as *const u8, 1500);
            c.close();
            let number = host.execute_own(&c);
            settle_now(WHY_SYNC);
            assert!(FINISHED.load(Ordering::Acquire) >= number);
            let wanted: Vec<u8> = (0..2000)
                .map(|i| match i {
                    500..800 => 0x80 | (round * 31 + i - 500) as u8,
                    1300..1400 => seed(i) ^ 0x5c,
                    _ => seed(i),
                })
                .collect();
            assert!(title[4000..6000] == wanted[..], "what the flight wrote, round {round}");
            // (The copy over the first one's bytes came last.)
            let mut over = wanted[1..1501].to_vec();
            over[200..264].fill(0);
            assert!(title[HALF + 100..HALF + 1600] == over[..], "the copy to the other buffer, round {round}");
            assert!(title[1_500_000..1_500_700] == wanted[501..1201], "the copy behind a copy, round {round}");
            // SAFETY: the mapping, which the flight wrote and has landed.
            let staged = unsafe { std::slice::from_raw_parts(staged, 500) };
            assert!(staged == &wanted[601..1101], "the fill behind it, round {round}");
            assert!(title[900_001..900_778] == wanted[400..1177], "the copy within the buffer, round {round}");
            assert!(title[1_200_000..1_201_500] == over[..], "the copy of the copy, round {round}");
            assert!(title[HALF..HALF + 100].iter().all(|&x| x == 0));
            assert!(title[HALF + 1600..HALF + 10_000].iter().all(|&x| x == 0));
            assert!(title[HALF + 18_000..].iter().all(|&x| x == 0));
            let runs = &title[HALF + 10_000..HALF + 18_000];
            assert!(runs.chunks(2).all(|b| b == [1 + round as u8, 0]), "the runs, round {round}");
            a.keep(&upload);
            lists.extend([a, b, c]);
        }
        assert_eq!(host.log_messages(), None);
        let done = DONE[1].load(Ordering::Relaxed) - before;
        eprintln!("{done} of 48 copies were done on the card, {} submissions waited", DONE[3].load(Ordering::Relaxed));
        eprintln!("settles for title memory under shader writes: {}", LATE_STATS[WHY_STALE].load(Ordering::Relaxed));
        assert!(done >= 20, "only {done} copies were done on the card");
    }

    const ROOT_CBV_SHADER: &str = r#"
#define RS "CBV(b0), CBV(b1), CBV(b2), UAV(u0)"
cbuffer A : register(b0) { uint4 a0; uint4 a1; };
cbuffer B : register(b1) { uint4 b0; uint4 b1; };
cbuffer C : register(b2) { uint4 c0; uint4 c1; };
RWByteAddressBuffer out_buf : register(u0);
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
    out_buf.Store4(0, a0);
    out_buf.Store4(16, a1);
    out_buf.Store4(32, b0);
    out_buf.Store4(48, b1);
    out_buf.Store4(64, c0);
    out_buf.Store4(80, c1);
}
"#;

    fn root_cbv_pipeline(host: &Host) -> (ID3D12RootSignature, ID3D12PipelineState) {
        let code = compile(ROOT_CBV_SHADER, windows::core::s!("main"), windows::core::s!("cs_5_1")).unwrap();
        // SAFETY: valid compiled bytecode with embedded root signature.
        unsafe {
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &code).unwrap();
            let pso: ID3D12PipelineState = host
                .device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: code.as_ptr().cast(),
                        BytecodeLength: code.len(),
                    },
                    ..Default::default()
                })
                .unwrap();
            (root, pso)
        }
    }

    /// Unaligned root constant buffers in `shared_scratch` (two overlapping an
    /// in-flight UAV buffer at `+0x10` and `+0x50` across one or two levels,
    /// plus a CPU-filled slot in the middle of the same chunk) are accepted by
    /// `plan` with zero refusals, copied into their exact 256-byte-aligned
    /// offsets without clobbering adjacent bytes, and read back through
    /// `SetComputeRootConstantBufferView` on the host GPU.
    #[test]
    fn shared_scratch_root_constants_plan_and_record_on_gpu() {
        let _one = crate::watch::one_view_test();
        let Some(host) = host() else {
            return;
        };
        let (root, pso) = root_cbv_pipeline(host);
        let uav_title = vec![0x11u8; 4096];
        let mut cpu_title = vec![0x22u8; 4096];
        for i in 0..0x20usize {
            cpu_title[0x30 + i] = 0x40 + i as u8;
        }
        let (uav_base, cpu_base) = (uav_title.as_ptr() as usize, cpu_title.as_ptr() as usize);

        let list = host.new_list().unwrap();
        let src0 = (uav_base + 0x10) as *const u8;
        let src_cpu = (cpu_base + 0x30) as *const u8;
        let src1 = (uav_base + 0x50) as *const u8;

        let gpu0 = list.fill_scratch_shared((src0 as usize, 0x20), src0, 0x20).unwrap();
        let gpu0_dup = list.fill_scratch(src0, 0x20).unwrap();
        assert_eq!(gpu0_dup, gpu0, "duplicate fill_scratch must reuse the first slot");
        let gpu_cpu = list.fill_scratch_shared((src_cpu as usize, 0x20), src_cpu, 0x20).unwrap();
        let gpu1 = list.fill_scratch_shared((src1 as usize, 0x20), src1, 0x20).unwrap();

        assert_eq!(gpu0 % 256, 0);
        assert_eq!(gpu_cpu, gpu0 + 256);
        assert_eq!(gpu1, gpu0 + 512);
        assert_eq!(list.scratch_kept(), SCRATCH_FIRST);

        // Plan check: stage 1 takes the two UAV-overlapping fills (0 and 2)
        // with 0 refusals and leaves the middle CPU-filled slot (1) on CPU.
        let written = [(uav_base, uav_base + uav_title.len())];
        let (does, steps) = does_of(&written, &[&list], false);
        assert_eq!(does.len(), 3);
        assert_eq!(plan(&does, 1, true, &mut None), Ok(vec![(0, 0), (2, 0)]));
        // A buffer fill (`slot: false`) behind a `Placed` copy must report `BEHIND_PLACED`
        // under `DARNER_PLACED_FILLS` so `cut_for` can split multi-list submissions.
        assert_eq!(
            serving(&[Does::Placed { dst: uav_base, src: uav_base + 0x400, len: 0x100 }, does[0]]),
            Err(BEHIND_PLACED)
        );

        let Some(FillTo::Buffer(chunk0, 0)) = fill_to(&[&list], steps[0]) else {
            panic!("expected FillTo::Buffer(_, 0)");
        };
        let Some(FillTo::Buffer(chunk_cpu, 256)) = fill_to(&[&list], steps[1]) else {
            panic!("expected FillTo::Buffer(_, 256)");
        };
        let Some(FillTo::Buffer(chunk1, 512)) = fill_to(&[&list], steps[2]) else {
            panic!("expected FillTo::Buffer(_, 512)");
        };
        assert_eq!(chunk0.as_raw(), chunk_cpu.as_raw());
        assert_eq!(chunk0.as_raw(), chunk1.as_raw());

        // Verify the middle step's CPU destination is `chunk_ptr + 256`,
        // populate it directly (avoiding `ReadProcessMemory` / `watch` global
        // state in the shared unit-test process; the isolated child-process
        // test below exercises full `run_deferred` + `card_steps` end-to-end),
        // and poison all surrounding bytes of the `shared_scratch` chunk.
        let chunk_ptr = list.shared_scratch.lock().unwrap().chunks[0].0.data as *mut u8;
        assert!(matches!(
            list.deferred().copies[1],
            Step::Fill(dst, src, 0x20, Some(FillTo::Buffer(_, 256)))
                if dst == chunk_ptr as usize + 256 && src == cpu_base + 0x30
        ));
        list.deferred().copies.clear();
        // SAFETY: `chunk_ptr` maps `SCRATCH_FIRST` bytes of the shared chunk.
        let chunk_slice = unsafe { std::slice::from_raw_parts_mut(chunk_ptr, 1024) };
        chunk_slice.fill(0xa5);
        chunk_slice[256..256 + 0x20].copy_from_slice(&cpu_title[0x30..0x50]);

        // Simulated Shadow buffer written by an earlier GPU pass, then read at
        // +0x10 (level 0) and +0x50 (level 1, after an intra-buffer GPU copy)
        // into the same shared_scratch chunk.
        let (uav_buf, uav_data) = host.shared_buffer(4096).unwrap();
        // SAFETY: 4096-byte mapping.
        let uav_bytes = unsafe { std::slice::from_raw_parts_mut(uav_data, 4096) };
        for (i, b) in uav_bytes.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(3) ^ 0x11;
        }
        let writer = host.new_list().unwrap();
        let (patch, patch_data) = host.upload_buffer(256).unwrap();
        for i in 0..0x20usize {
            // SAFETY: inside 256-byte mapping.
            unsafe {
                patch_data.add(i).write(0x80 + i as u8);
                patch_data.add(0x40 + i).write(0xc0 + i as u8);
            }
        }
        // SAFETY: open list, live buffers.
        unsafe {
            writer.list.CopyBufferRegion(&uav_buf, 0x10, &patch, 0, 0x20);
            writer.list.CopyBufferRegion(&uav_buf, 0x200, &patch, 0x40, 0x20);
            writer
                .list
                .ResourceBarrier(&[transition(&uav_buf, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON)]);
        }
        writer.close();

        let own = host.own_list().unwrap();
        // Level 0: fill slot 0 (`+0`) from `+0x10`, and copy `+0x200 -> +0x50` in `uav_buf`.
        record(
            Some(&[]),
            &own.list.list,
            &own.between,
            &[(&uav_buf, 0x10, 0, 0x20), (&uav_buf, 0x200, 256, 0x20)],
            &[(&chunk0, 0, 0, 0x20), (&uav_buf, 0x50, 256, 0x20)],
            PoolSteps::default(),
        );
        // Level 1: fill slot 2 (`+512`) in the SAME shared_scratch chunk from `+0x50`.
        record(None, &own.list.list, &own.between, &[(&uav_buf, 0x50, 512, 0x20)], &[(&chunk1, 512, 512, 0x20)], PoolSteps::default());
        own.list.close();

        let (out_buf, out_data) = host.shared_buffer(256).unwrap();
        // SAFETY: open list, live root signature, PSO, and 256B-aligned buffers.
        unsafe {
            std::ptr::write_bytes(out_data, 0, 256);
            list.list.SetComputeRootSignature(&root);
            list.list.SetPipelineState(&pso);
            list.list.SetComputeRootConstantBufferView(0, gpu0);
            list.list.SetComputeRootConstantBufferView(1, gpu_cpu);
            list.list.SetComputeRootConstantBufferView(2, gpu1);
            list.list.SetComputeRootUnorderedAccessView(3, out_buf.GetGPUVirtualAddress());
            list.list.Dispatch(1, 1, 1);
        }
        list.close();
        host.execute(&[&writer, &own.list, &list]);
        assert_eq!(host.log_messages(), None);

        // SAFETY: GPU execution finished (`host.execute` waits).
        let got = unsafe { std::slice::from_raw_parts(out_data.cast_const(), 96) };
        let want0: Vec<u8> = (0..0x20u8).map(|i| 0x80 + i).collect();
        let want_cpu: Vec<u8> = (0..0x20u8).map(|i| 0x40 + i).collect();
        let want1: Vec<u8> = (0..0x20u8).map(|i| 0xc0 + i).collect();
        assert_eq!(&got[0..32], &want0[..], "b0 from +0x10");
        assert_eq!(&got[32..64], &want_cpu[..], "b1 CPU-filled slot in same chunk");
        assert_eq!(&got[64..96], &want1[..], "b2 from +0x50 at level 1");
        assert!(chunk_slice[0x20..256].iter().all(|&x| x == 0xa5), "padding after slot 0 clobbered");
        assert!(chunk_slice[256 + 0x20..512].iter().all(|&x| x == 0xa5), "padding after CPU slot clobbered");
        assert!(chunk_slice[512 + 0x20..768].iter().all(|&x| x == 0xa5), "padding after slot 2 clobbered");

        // Pooling & oversized allocation checks on `shared_scratch`.
        let raw_chunk = chunk0.as_raw();
        drop((chunk0, chunk_cpu, chunk1));
        POOL.lock().unwrap().push(own);
        list.reset();
        let list2 = host.new_list().unwrap();
        let _ = list2.fill_scratch_shared((src0 as usize, 0x20), src0, 0x20).unwrap();
        let reused_raw = list2.shared_scratch.lock().unwrap().chunks[0].0.buffer.as_raw();
        assert_eq!(reused_raw, raw_chunk, "SPARE_SHARED must recycle reset shared_scratch chunks");
        let (big_buf, big_gpu, big_at, _) = list2.scratch_alloc_from(&list2.shared_scratch, SCRATCH_CHUNK + 256, true).unwrap();
        let big_buf = big_buf.unwrap();
        assert_eq!(big_at, 0);
        assert_eq!(big_gpu % 256, 0);
        // SAFETY: live oversized buffer.
        assert_eq!(unsafe { big_buf.GetGPUVirtualAddress() }, big_gpu);
        list2.close();
        list2.reset();
        trim_spare_chunks();
    }

    /// End-to-end submission benchmark & verification on the host GPU: compares
    /// `DARNER_SCRATCH_SHARED=1` (`card_steps` zero-wait GPU handoff) against
    /// `DARNER_SCRATCH_SHARED=0` (upload `scratch`, forcing a flight settle)
    /// under `DARNER_RELAY=2 DARNER_CARD_STEPS=2`.
    #[test]
    fn shared_scratch_eliminates_flight_settle_end_to_end() {
        use crate::memcalls::sys::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        const ENV_MODE: &str = "DARNER_SCRATCH_E2E_CHILD";
        let Ok(mode) = std::env::var(ENV_MODE) else {
            let Some(_) = host() else {
                return;
            };
            let exe = std::env::current_exe().unwrap();
            for (mode, shared) in [("upload", "0"), ("shared", "1")] {
                let out = std::process::Command::new(&exe)
                    .args([
                        "--exact",
                        "host::card_steps::tests::shared_scratch_eliminates_flight_settle_end_to_end",
                        "--nocapture",
                    ])
                    .env(ENV_MODE, mode)
                    .env("DARNER_RELAY", "2")
                    .env("DARNER_CARD_STEPS", "2")
                    .env("DARNER_SCRATCH_SHARED", shared)
                    .output()
                    .unwrap();
                let stderr = String::from_utf8_lossy(&out.stderr);
                let stdout = String::from_utf8_lossy(&out.stdout);
                eprint!("{stderr}");
                assert!(out.status.success(), "child ({mode}) failed:\nstdout:\n{stdout}\nstderr:\n{stderr}");
            }
            return;
        };

        let Some(host) = host() else {
            return;
        };
        assert!(relay_exact() && stage() == 2);
        let shared_on = mode == "shared";
        assert_eq!(scratch_shared(), shared_on);

        const LEN: usize = 4 << 20;
        const HALF: usize = LEN / 2;
        const ROUNDS: usize = 8;
        let (title, start) = {
            // SAFETY: private test allocation, kept for child process lifetime.
            let base = unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE | MEM_COMMIT | 0x20_0000, PAGE_READWRITE) }.cast::<u8>();
            assert!(!base.is_null());
            // SAFETY: `LEN` committed bytes.
            (unsafe { std::slice::from_raw_parts_mut(base, LEN) }, base as usize)
        };
        crate::shadow::register(0x3333, start as u64, HALF as u64);
        crate::shadow::register(0x4444, (start + HALF) as u64, HALF as u64);
        let uav_shadow = crate::shadow::find(start as u64, 64).unwrap();
        let (root, pso) = root_cbv_pipeline(host);
        let (slow_from, slow_to) = (host.uav_buffer(64 << 20).unwrap(), host.uav_buffer(64 << 20).unwrap());

        let fills_before = DONE[0].load(Ordering::Relaxed);
        let refused_before = DONE[3].load(Ordering::Relaxed);
        let read_wait_before = LATE_WAITED[WHY_READ].load(Ordering::Relaxed);
        let mut submit_us = Vec::with_capacity(ROUNDS);
        let mut kept = Vec::new();

        for round in 0..ROUNDS {
            for i in 0..0x100usize {
                title[i] = (round * 17 + i * 5 + 3) as u8;
            }
            let (patch, patch_data) = host.upload_buffer(256).unwrap();
            for i in 0..0x10usize {
                // SAFETY: within 256-byte upload buffer.
                unsafe {
                    patch_data.add(i).write(0xa0 ^ (round * 29 + i) as u8);
                    patch_data.add(0x40 + i).write(0xd0 ^ (round * 37 + i) as u8);
                }
            }
            let flight = host.new_list().unwrap();
            uav_shadow.refresh(&flight, start as u64, HALF as u64);
            uav_shadow.gpu_writes(&flight, start as u64, HALF as u64);
            // SAFETY: open list, live buffers.
            unsafe {
                for _ in 0..24 {
                    flight.list.CopyBufferRegion(&slow_to, 0, &slow_from, 0, 64 << 20);
                }
                flight.list.CopyBufferRegion(&uav_shadow.buffer, 0x18, &patch, 0, 0x10);
                flight.list.CopyBufferRegion(&uav_shadow.buffer, 0x50, &patch, 0x40, 0x10);
                flight.list.ResourceBarrier(&[transition(
                    &uav_shadow.buffer,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COMMON,
                )]);
            }
            flight.keep(&patch);
            flight.close();
            host.execute_own(&flight);

            // While `flight` is executing on the GPU, update the separate CPU
            // buffer and submit a compute pass binding two UAV-overlapping
            // unaligned Root CBVs (`+0x10`, `+0x50`) plus one CPU-filled slot.
            for i in 0..0x20usize {
                title[HALF + 0x30 + i] = 0x60 ^ (round * 11 + i) as u8;
            }
            let (out_buf, out_data) = host.shared_buffer(256).unwrap();
            let pass = host.new_list().unwrap();
            let gpu0 = pass.fill_scratch((start + 0x10) as *const u8, 0x20).unwrap();
            let gpu_cpu = pass.fill_scratch((start + HALF + 0x30) as *const u8, 0x20).unwrap();
            let gpu1 = pass.fill_scratch((start + 0x50) as *const u8, 0x20).unwrap();
            // SAFETY: open list, live buffers and pipeline.
            unsafe {
                std::ptr::write_bytes(out_data, 0, 256);
                pass.list.SetComputeRootSignature(&root);
                pass.list.SetPipelineState(&pso);
                pass.list.SetComputeRootConstantBufferView(0, gpu0);
                pass.list.SetComputeRootConstantBufferView(1, gpu_cpu);
                pass.list.SetComputeRootConstantBufferView(2, gpu1);
                pass.list.SetComputeRootUnorderedAccessView(3, out_buf.GetGPUVirtualAddress());
                pass.list.Dispatch(1, 1, 1);
            }
            pass.keep(&out_buf);
            pass.close();

            let t0 = std::time::Instant::now();
            let num = host.execute_own(&pass);
            submit_us.push(t0.elapsed().as_micros() as u64);

            settle_now(WHY_SYNC);
            assert!(FINISHED.load(Ordering::Acquire) >= num);
            // SAFETY: flight and pass have landed.
            let got = unsafe { std::slice::from_raw_parts(out_data.cast_const(), 96) };
            let want0: Vec<u8> = (0..0x20usize)
                .map(|i| {
                    if (0x08..0x18).contains(&i) {
                        0xa0 ^ (round * 29 + (i - 0x08)) as u8
                    } else {
                        (round * 17 + (0x10 + i) * 5 + 3) as u8
                    }
                })
                .collect();
            let want_cpu: Vec<u8> = (0..0x20usize).map(|i| 0x60 ^ (round * 11 + i) as u8).collect();
            let want1: Vec<u8> = (0..0x20usize)
                .map(|i| {
                    if i < 0x10 {
                        0xd0 ^ (round * 37 + i) as u8
                    } else {
                        (round * 17 + (0x50 + i) * 5 + 3) as u8
                    }
                })
                .collect();
            assert_eq!(&got[0..32], &want0[..], "round {round} b0 (+0x10)");
            assert_eq!(&got[32..64], &want_cpu[..], "round {round} b1 (CPU slot)");
            assert_eq!(&got[64..96], &want1[..], "round {round} b2 (+0x50)");
            kept.extend([flight, pass]);
        }

        assert_eq!(host.log_messages(), None);
        let fills_done = DONE[0].load(Ordering::Relaxed) - fills_before;
        let refused = DONE[3].load(Ordering::Relaxed) - refused_before;
        let read_wait_us = LATE_WAITED[WHY_READ].load(Ordering::Relaxed) - read_wait_before;
        submit_us.sort_unstable();
        let median_us = submit_us[ROUNDS / 2];
        let total_us: u64 = submit_us.iter().sum();
        eprintln!(
            "[RTX bench mode={mode}] rounds={ROUNDS} median_submit={median_us} us total_submit={total_us} us \
             card_fills={fills_done} refused={refused} read_wait={read_wait_us} us samples_us={submit_us:?}"
        );
        if shared_on {
            assert_eq!(refused, 0, "expected 0 refusals with DARNER_SCRATCH_SHARED=1");
            assert_eq!(fills_done, (ROUNDS * 2) as u64, "expected 2 GPU fills per round");
            assert_eq!(read_wait_us, 0, "expected 0 us WHY_READ wait with DARNER_SCRATCH_SHARED=1");
        } else {
            assert_eq!(refused, ROUNDS as u64, "expected 1 refusal per round with DARNER_SCRATCH_SHARED=0");
            assert_eq!(fills_done, 0);
        }
    }

    #[test]
    fn scoped_uav_barriers_sync_multilevel_uav_writes_on_gpu() {
        let _one = crate::watch::one_view_test();
        let Some(host) = host() else {
            return;
        };
        // A compute shader writes two distinct UAV buffers: `src_l0` (read at
        // level 0) and `src_l1` (read ONLY at level 1). Level 0 passes `src_l1`
        // via `extra_uav` so its single resource-scoped UAV barrier batch
        // synchronizes both buffers before any copy runs.
        const UAV_WRITER: &str = r#"
#define RS "UAV(u0), UAV(u1)"
RWByteAddressBuffer a : register(u0);
RWByteAddressBuffer b : register(u1);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    uint acc = tid.x + 1u;
    [loop]
    for (uint i = 0u; i < 4000u; ++i) {
        acc = acc * 1664525u + 1013904223u;
    }
    if (tid.x == 0u && (acc | 1u) != 0u) {
        a.Store4(0, uint4(0x11223344u, 0x55667788u, 0x99aabbccu, 0xddeeff00u));
        b.Store4(0, uint4(0x01020304u, 0x05060708u, 0x090a0b0cu, 0x0d0e0f10u));
    }
}
"#;
        let code = compile(UAV_WRITER, windows::core::s!("main"), windows::core::s!("cs_5_1")).unwrap();
        // SAFETY: valid compiled bytecode with embedded root signature.
        let (root, pso) = unsafe {
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &code).unwrap();
            let pso: ID3D12PipelineState = host
                .device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                    ..Default::default()
                })
                .unwrap();
            (root, pso)
        };

        let (src_l0, src_l0_ptr) = host.shared_buffer(4096).unwrap();
        let (src_l1, src_l1_ptr) = host.shared_buffer(4096).unwrap();
        let (dst_l0, dst_l0_ptr) = host.shared_buffer(4096).unwrap();
        let (dst_l1, dst_l1_ptr) = host.shared_buffer(4096).unwrap();
        // SAFETY: 4096-byte mappings.
        unsafe {
            for ptr in [src_l0_ptr, src_l1_ptr, dst_l0_ptr, dst_l1_ptr] {
                std::ptr::write_bytes(ptr, 0, 4096);
            }
        }

        let writer = host.new_list().unwrap();
        // SAFETY: open list, live root signature, PSO, and UAV buffers.
        unsafe {
            writer.list.SetComputeRootSignature(&root);
            writer.list.SetPipelineState(&pso);
            writer.list.SetComputeRootUnorderedAccessView(0, src_l0.GetGPUVirtualAddress());
            writer.list.SetComputeRootUnorderedAccessView(1, src_l1.GetGPUVirtualAddress());
            writer.list.Dispatch(256, 1, 1);
        }
        writer.close();

        let own = host.own_list().unwrap();
        // Level 0 touches only `src_l0`/`dst_l0`, passing `src_l1`/`dst_l1` as later-level targets.
        record(
            Some(&[&src_l1, &dst_l1]),
            &own.list.list,
            &own.between,
            &[(&src_l0, 0, 0, 16)],
            &[(&dst_l0, 0, 0, 16)],
            PoolSteps::default(),
        );
        // Level 1 reads `src_l1` (not in level 0's reads/writes) into `dst_l1`.
        record(None, &own.list.list, &own.between, &[(&src_l1, 0, 256, 16)], &[(&dst_l1, 0, 256, 16)], PoolSteps::default());
        own.list.close();

        // Submit `writer` and `own.list` in back-to-back `ExecuteCommandLists`
        // without a CPU wait, matching how `card_steps` runs as the first list
        // of submission N+1 behind submission N's shader UAV writes.
        // SAFETY: live command lists on `host.queue`.
        unsafe {
            let w_cl: ID3D12CommandList = writer.list.cast().unwrap();
            let o_cl: ID3D12CommandList = own.list.list.cast().unwrap();
            let _cq = crate::host::compute_queue::to_queue(&host.queue);
            host.queue.ExecuteCommandLists(&[Some(w_cl)]);
            drop(_cq);
            let _cq = crate::host::compute_queue::to_queue(&host.queue);
            host.queue.ExecuteCommandLists(&[Some(o_cl)]);
            drop(_cq);
        }
        let drain = host.new_list().unwrap();
        drain.close();
        host.execute(&[&drain]);
        assert_eq!(host.log_messages(), None);

        // SAFETY: GPU execution finished (`host.execute` waited).
        let got_l0 = unsafe { std::slice::from_raw_parts(dst_l0_ptr.cast::<u32>(), 4) };
        let got_l1 = unsafe { std::slice::from_raw_parts(dst_l1_ptr.cast::<u32>(), 4) };
        assert_eq!(got_l0, &[0x1122_3344, 0x5566_7788, 0x99aa_bbcc, 0xddee_ff00]);
        assert_eq!(got_l1, &[0x0102_0304, 0x0506_0708, 0x090a_0b0c, 0x0d0e_0f10]);
        POOL.lock().unwrap().push(own);
    }
}
