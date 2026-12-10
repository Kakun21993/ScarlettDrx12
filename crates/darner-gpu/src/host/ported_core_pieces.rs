//! Streamed geometry's pieces on the copy queue (`DARNER_PORTED_CORE_PIECES=1`)
//! and the reserved buffers' tile mappings (`DARNER_PORTED_CORE_SPARSE`); both
//! off by default, and nothing here is reached when they are off.
//!
//! Ported from the port source's `host.rs`: `Host::pieces_send`,
//! `Host::tiles_send`, `Host::geometry_tiles_sent` and
//! `Host::copies_behind_tiles`, on the relay of `super::ported_core_upload`.
//!
//! **Pieces** (`crate::pieces`). A buffer object the title makes over memory
//! of the streaming allocator's arena is read by the card in a piece of a
//! buffer of the layer's own; its bytes are taken once, at its making (and at
//! each fill of a vertex copy), into upload memory. Ahead of every host
//! submission ([`ahead`]) the copies taken so far go to the copy queue
//! (`CopyClass::Pieces`), and the submission's lists run behind them
//! (`super::ported_core_upload::behind_copies`). Nothing of a piece is found by
//! a write watch, snapshotted, compared or copied back.
//!
//! The switch needs the relay (`DARNER_PORTED_CORE_UPLOAD=1`) and the title
//! hooks that make pieces: the port source's streaming allocator with the
//! range of the pieces' addresses beside its arena, and the replacement of
//! the title's buffer creation (`DARNER_PORTED_CORE_HOOKS` part `pieces`).
//! Without the hooks no piece is ever made and the switch changes nothing.
//!
//! **Reserved buffers** (`crate::sparse`). `DARNER_PORTED_CORE_SPARSE=geometry`
//! makes the pieces' large buffers reserved ones, their memory mapped in
//! chunks where pieces lie; `=1` does so for every class (ray tracing's
//! structure memory and positions' pool of `crate::rt` too). Without it every
//! such buffer is made whole, as before. The mappings go to the drawing queue
//! ahead of the submission's lists ([`tiles_send`]); those taken out go behind
//! every submission published so far. A send that maps a chunk of a pieces'
//! buffer is followed by a signal of a fence of its own there
//! ([`geometry_tiles_sent`]), and the copy queue waits for it before the
//! pieces' copies ([`copies_behind_tiles`]): a copy into a piece runs with
//! the piece's chunks mapped.
//!
//! Darner has one drawing queue where the port source has a graphics and a
//! compute queue. With `DARNER_COMPUTE_QUEUE=1` the drawing queue waits for
//! every submission sent to the second queue before what follows it, so a
//! mapping taken out on the drawing queue is behind the compute flights in the
//! air as the port source's is, and the send is marked for the second queue
//! (`compute_queue::to_queue`) as every other send of ours.
use super::*;
use std::sync::atomic::AtomicBool;

/// `DARNER_PORTED_CORE_PIECES=1` with the relay on, read once.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let asked = std::env::var_os("DARNER_PORTED_CORE_PIECES").is_some_and(|v| v == "1");
        let on = asked && ported_core_upload::on();
        if on {
            tracing::info!(
                "DARNER_PORTED_CORE_PIECES=1: buffers over streamed memory are pieces of the layer's own buffers on the \
                 card; their bytes go up once on the copy queue ahead of each submission (needs the title hooks of \
                 DARNER_PORTED_CORE_HOOKS part pieces: without them no piece is made)"
            );
        } else if asked {
            tracing::warn!("DARNER_PORTED_CORE_PIECES=1 without DARNER_PORTED_CORE_UPLOAD=1: no copy queue, so no pieces");
        }
        on
    })
}

/// Which classes of `crate::sparse` are reserved buffers
/// (`DARNER_PORTED_CORE_SPARSE`, read once): 0 none, 1 the pieces' buffers
/// only (`geometry`), 2 every class (`1`).
fn sparse_asked() -> u8 {
    static ASKED: OnceLock<u8> = OnceLock::new();
    *ASKED.get_or_init(|| {
        let value = std::env::var("DARNER_PORTED_CORE_SPARSE").unwrap_or_default();
        let asked = match value.trim().to_ascii_lowercase().as_str() {
            "geometry" => 1,
            "1" => 2,
            _ => 0,
        };
        match asked {
            1 => tracing::info!(
                "DARNER_PORTED_CORE_SPARSE=geometry: the pieces' large buffers are reserved buffers, their memory mapped \
                 in chunks where pieces lie; ray tracing's buffers are made whole as before"
            ),
            2 => tracing::info!(
                "DARNER_PORTED_CORE_SPARSE=1: the pieces' large buffers, ray tracing's structure memory and positions' \
                 pool are reserved buffers, their memory mapped in chunks where it is used"
            ),
            _ => {}
        }
        asked
    })
}

/// Whether any class is made a reserved buffer.
pub(crate) fn sparse_any() -> bool {
    sparse_asked() != 0
}

/// Whether buffers of the pieces' class (`geometry`) or of the others are
/// made reserved buffers.
pub(crate) fn sparse(geometry: bool) -> bool {
    match sparse_asked() {
        0 => false,
        1 => geometry,
        _ => true,
    }
}

/// The fence signalled on the drawing queue behind tile mappings of the
/// pieces' buffers, the last value signalled, and the last the copy queue
/// was told to wait for.
struct Tiles {
    fence: ID3D12Fence,
    sent: u64,
    waited: u64,
}

// SAFETY: a free-threaded D3D12 object, used under TILES' lock.
unsafe impl Send for Tiles {}
static TILES: Mutex<Option<Tiles>> = Mutex::new(None);

/// Whether a mapping of a pieces' buffer was ever sent: until then the copy
/// queue has nothing to wait for.
static MAPPED: AtomicBool = AtomicBool::new(false);

/// Since the last frame line: sends of new mappings, sends of mappings taken
/// out, waits put on the copy queue for the mappings.
static COUNTS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Tile mappings of reserved buffers (`crate::sparse::send`, under the
/// submission lock) go to the drawing queue ahead of the submission's lists:
/// `send` puts them on the queue it is given. With `unmaps` (mappings taken
/// out) every submission published so far is sent first: a list that holds
/// nothing of the tiles may still run there. New mappings need no wait:
/// nothing sent before them reaches their tiles.
pub(crate) fn tiles_send(host: &Host, unmaps: bool, send: impl FnOnce(&ID3D12CommandQueue)) {
    if unmaps {
        wait_sent();
        ported_core_upload::behind_copies(&host.queue);
    }
    let _cq = compute_queue::to_queue(&host.queue);
    send(&host.queue);
    COUNTS[usize::from(unmaps)].fetch_add(1, Ordering::Relaxed);
}

/// A send mapped chunks of the pieces' buffers on the drawing queue: a fence
/// of their own is signalled behind them there, for the copy queue
/// ([`copies_behind_tiles`]).
pub(crate) fn geometry_tiles_sent(host: &Host) {
    let mut tiles = TILES.lock().unwrap_or_else(|e| e.into_inner());
    if tiles.is_none() {
        // SAFETY: a plain fence of our own.
        match unsafe { host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) } {
            Ok(fence) => *tiles = Some(Tiles { fence, sent: 0, waited: 0 }),
            Err(e) => fail(format_args!("no fence for the tile mappings of the pieces' buffers ({e})")),
        }
    }
    let Some(t) = tiles.as_mut() else { return };
    let value = t.sent + 1;
    let _cq = compute_queue::to_queue(&host.queue);
    // SAFETY: our queue and a fence of ours.
    if let Err(e) = unsafe { host.queue.Signal(&t.fence, value) } {
        fail(format_args!("the tile mappings' fence could not be signalled on the drawing queue ({e})"));
    }
    t.sent = value;
    hang_watch::sent(hang_watch::TILES, &t.fence, value);
    MAPPED.store(true, Ordering::Release);
}

/// The copy queue runs nothing sent to it from here on before the drawing
/// queue has mapped every chunk of the pieces' buffers whose mapping was sent
/// to it so far: a wait on the copy queue for the mappings' fence, unless it
/// waits for that much already or the fence has reached it. Under the
/// submission lock, as the sends are. No queue waits for what is sent after
/// its own wait: the fence's signal is on the drawing queue before this wait
/// is on the copy queue, and a host queue's wait for the copy queue
/// (`ported_core_upload::behind_copies`) is for a signal the copy queue got
/// before this wait or gets behind it (both are made under the relay's lock).
fn copies_behind_tiles(host: &Host) {
    if !MAPPED.load(Ordering::Acquire) {
        return;
    }
    let mut tiles = TILES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(t) = tiles.as_mut() else { return };
    if t.sent <= t.waited {
        return;
    }
    t.waited = t.sent;
    // SAFETY: a plain query.
    if unsafe { t.fence.GetCompletedValue() } >= t.sent {
        return;
    }
    ported_core_upload::copy_queue_wait(host, &t.fence, t.sent);
    COUNTS[2].fetch_add(1, Ordering::Relaxed);
    crate::pieces::copies_waited();
}

/// Ahead of a submission's lists and of everything else of it, under the
/// submission lock (the port source's `Host::pieces_send`): the pieces'
/// copies taken so far go to the copy queue.
///
/// A piece's memory is a chunk of a reserved buffer, mapped on the drawing
/// queue (`crate::sparse`): the mappings of every chunk taken so far go out
/// first here, which holds those of every copy taken (a piece takes its
/// chunks before its bytes are queued), and the copy queue goes behind them.
pub(super) fn ahead(host: &Host) {
    if !on() {
        return;
    }
    let copies = crate::pieces::take();
    if copies.is_empty() {
        return;
    }
    crate::sparse::send(host);
    copies_behind_tiles(host);
    let refs: Vec<ported_core_upload::CopyRef<'_>> = copies
        .iter()
        .map(|c| ported_core_upload::CopyRef {
            class: ported_core_upload::CopyClass::Pieces,
            to: &c.to,
            from: &c.from,
            offset: c.offset,
            at: c.at,
            len: c.len,
        })
        .collect();
    ported_core_upload::copy_send_refs(host, &refs);
    drop(refs);
    crate::pieces::sent(&copies);
    // Until this submission has finished (it is counted started), whose
    // queue runs behind the copies: the upload memory, and the buffer written
    // (a piece's own buffer is let go when its piece's release has settled,
    // which can be before the copy has run).
    for c in copies {
        retire(c.from);
        retire(c.to);
    }
}

/// Whether the heaps buffers and tiles are cut from (`crate::heaps`) are counted in the card
/// ledger (`crate::cardledger::Kind::PieceHeaps`): with the pieces path or reserved buffers on,
/// where they hold the streamed geometry's memory. Off, the ledger is as before.
pub(crate) fn ledger_heaps() -> bool {
    on() || sparse_any()
}

/// The frame line's part: the tile mappings' sends since the last one, then the pieces' memory.
pub(super) fn line(frames: f64) {
    if !on() && !sparse_any() {
        return;
    }
    let c: [f64; 3] = std::array::from_fn(|i| COUNTS[i].swap(0, Ordering::Relaxed) as f64 / frames);
    tracing::info!(
        "DARNER_PORTED_CORE_PIECES: reserved buffers' tile mappings per frame: {:.2} sends of new mappings, {:.2} of \
         mappings taken out, {:.2} waits put on the copy queue for them (the pieces' copies are in the copy queue's line)",
        c[0],
        c[1],
        c[2],
    );
    let (heaps, tiles) = crate::heaps::card_figures();
    tracing::info!(
        "{}",
        memory_line(
            &crate::pieces::memory_figures(),
            &crate::sparse::held_now(crate::sparse::Class::Geometry),
            crate::sparse::held_all(),
            &heaps,
            tiles,
        )
    );
}

/// The pieces' memory line: what the pieces hold, what of the card the reserved buffers hold
/// for them, and the heaps that memory is cut from with what no tile or buffer takes of them.
/// "retired" is tiles let go by a reserved buffer and waiting for the submissions that may still
/// use them (`crate::host::retire`).
fn memory_line(p: &crate::pieces::Memory, g: &crate::sparse::Held, held_all: u64, h: &crate::heaps::Figures, tiles: u64) -> String {
    let mb = |b: u64| (b + (1 << 19)) >> 20;
    format!(
        "DARNER_PORTED_CORE_PIECES: the pieces' memory, MB: live pieces {} ({}), released and waiting for their \
         submissions {}; large buffers {} ({} reserved), own buffers {} ({} on the card, in the ledger as other-local); \
         chunks with memory {} (of them mapped with no user {}, {} chunks mapped); tiles alive {} (retired, waiting {}); \
         heaps on the card {} ({} MB, in the ledger as piece-heaps), taken {}, slack {} (of it in empty heaps {}); \
         heaps by fill <=1/4 {}, <=1/2 {}, <=3/4 {}, more {}",
        mb(p.live_bytes),
        p.live,
        mb(p.resting_bytes),
        p.large,
        mb(g.reserved),
        p.own,
        mb(p.own_bytes),
        mb(g.held),
        mb(g.idle),
        g.mapped,
        mb(tiles),
        mb(tiles.saturating_sub(held_all)),
        h.heaps,
        mb(h.bytes),
        mb(h.bytes - h.free),
        mb(h.free),
        mb(h.empty),
        h.by_fill[0],
        h.by_fill[1],
        h.by_fill[2],
        h.by_fill[3],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_memory_line_names_every_figure() {
        const MIB: u64 = 1 << 20;
        let p = crate::pieces::Memory {
            live: 1200,
            live_bytes: 956 * MIB,
            resting_bytes: 40 * MIB,
            large: 5,
            own: 2,
            own_bytes: 300 * MIB,
        };
        let g = crate::sparse::Held { buffers: 5, reserved: 1280 * MIB, held: 1100 * MIB, idle: 80 * MIB, mapped: 275 };
        let h = crate::heaps::Figures {
            heaps: 12,
            bytes: 12 * 128 * MIB,
            free: 336 * MIB,
            empty: 128 * MIB,
            by_fill: [2, 1, 3, 6],
        };
        let line = memory_line(&p, &g, 1100 * MIB, &h, 1200 * MIB);
        for part in [
            "live pieces 956 (1200)",
            "released and waiting for their submissions 40",
            "large buffers 5 (1280 reserved)",
            "own buffers 2 (300 on the card",
            "chunks with memory 1100 (of them mapped with no user 80, 275 chunks mapped)",
            "tiles alive 1200 (retired, waiting 100)",
            "heaps on the card 12 (1536 MB",
            "taken 1200, slack 336 (of it in empty heaps 128)",
            "<=1/4 2, <=1/2 1, <=3/4 3, more 6",
        ] {
            assert!(line.contains(part), "{part:?} not in {line}");
        }
    }
}
