//! A submission's sends straight into the copies in the card's memory on a
//! copy queue of their own (`DARNER_HEAP_FEED=1`; off by default, and
//! nothing here is reached when it is off).
//!
//! Ported in part from the port source's heapfeed.rs (with its `Host::copy_send` and
//! `Host::behind_copies`): only the transport. There, hooks in the title say
//! which ranges of its graphics heap it wrote, the bytes are taken on the
//! caller's thread into upload memory, and the copy queue writes them into
//! the one buffer on the card; the drawing queue waits for the copy queue's
//! fence. Here the ranges and the upload memory are Darner's own: the dirty
//! ranges of the host copies (`crate::shadow` `card_dirty`) and the
//! submission's own memory they were taken into (`send::Own`). What changes
//! is who writes the card's copies: with this on, the copy queue does, with
//! no bounce buffer and no second copy on the drawing queue (as
//! `DARNER_UPLOAD_QUEUE` does), and the sync list on the drawing queue keeps
//! only the scatter pairs, the hot tiles and the hash passes.
//!
//! Order. the port source trusts the title's statements that nothing on the card still
//! reads a range it announces; Darner has no such statements, and its own
//! sends carry bytes of the title's buffer copies done at preparation, which
//! an earlier submission's shaders may still read. So the copy queue first
//! waits for everything already on the drawing queue (a fence of ours
//! signalled there), and the drawing queue then waits for the copy queue
//! before the submission's sync list: the copies stand exactly where the
//! drawing queue's own copies stood. Every caller of `Host::card_record` has
//! every earlier submission on the drawing queue by then (the relay's order,
//! the sending thread's order, or `wait_sent`).
//!
//! Buffers decay to the common state when the copy queue's list finishes,
//! and promote on the drawing queue from there: the sync list treats a
//! copy whose runs went this way as one with nothing copied.
use super::*;
use std::sync::atomic::AtomicU64;

pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("DARNER_HEAP_FEED").is_some_and(|v| v == "1");
        if on {
            tracing::info!("DARNER_HEAP_FEED=1: sends go into the card's copies on a copy queue of their own");
        }
        on
    })
}

struct Kept {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    /// The copy fence's value behind its last run.
    after: u64,
    held: Vec<ID3D12Resource>,
}

struct Feed {
    queue: ID3D12CommandQueue,
    /// Signalled on the copy queue behind each run of copies.
    copied: ID3D12Fence,
    copied_sent: u64,
    /// Signalled on the drawing queue ahead of each run of copies.
    drawn: ID3D12Fence,
    drawn_sent: u64,
    free: Vec<Kept>,
}

// SAFETY: free-threaded D3D12 objects, all used under FEED's lock.
unsafe impl Send for Feed {}
static FEED: Mutex<Option<Option<Feed>>> = Mutex::new(None);

/// Since the last frame line: runs sent, copies, bytes, runs that fell back
/// to the drawing queue.
static STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn make_feed(device: &ID3D12Device) -> Option<Feed> {
    // SAFETY: plain object creation.
    let made = unsafe {
        (|| -> windows::core::Result<Feed> {
            Ok(Feed {
                queue: device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_COPY,
                    ..Default::default()
                })?,
                copied: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
                copied_sent: 0,
                drawn: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
                drawn_sent: 0,
                free: Vec::new(),
            })
        })()
    };
    match made {
        Ok(feed) => {
            name(&feed.queue, || "ours: heap feed copy queue".into());
            Some(feed)
        }
        Err(e) => {
            tracing::warn!(error = %e, "DARNER_HEAP_FEED: no copy queue; sends stay on the drawing queue");
            None
        }
    }
}

/// A closed list of copies for the copy queue, not sent yet ([`Run::send`]).
pub(super) struct Run {
    kept: Kept,
    copies: u64,
    bytes: u64,
}

/// Records `copies` (destination, offset there, source, offset there,
/// bytes) into a list for the copy queue. None: nothing to copy, or no list
/// (counted); the caller then records them on the drawing queue as before.
///
/// # Safety
/// Live buffers, ranges inside them; the caller keeps them until the
/// submission whose sync list follows [`Run::send`] has finished.
pub(super) unsafe fn prepare<'a>(
    host: &Host,
    copies: impl Iterator<Item = (&'a ID3D12Resource, u64, &'a ID3D12Resource, u64, u64)>,
) -> Option<Run> {
    let mut copies = copies.filter(|c| c.4 != 0).peekable();
    copies.peek()?;
    let kept = {
        let mut guard = FEED.lock().unwrap_or_else(|e| e.into_inner());
        let feed = guard.get_or_insert_with(|| make_feed(&host.device)).as_mut()?;
        // SAFETY: a plain query.
        let done = unsafe { feed.copied.GetCompletedValue() };
        feed.free.iter().position(|k| k.after <= done).map(|i| feed.free.swap_remove(i))
    };
    // SAFETY: a kept list's last run finished (its value was reached); a new
    // one is closed until reset here. The caller's buffers are live.
    let made = unsafe {
        (|| -> windows::core::Result<Run> {
            let mut kept = match kept {
                Some(kept) => kept,
                None => {
                    let allocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
                    let list: ID3D12GraphicsCommandList =
                        host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
                    list.Close()?;
                    Kept { allocator, list, after: 0, held: Vec::new() }
                }
            };
            kept.held.clear();
            kept.allocator.Reset()?;
            kept.list.Reset(&kept.allocator, None)?;
            let (mut n, mut bytes) = (0, 0);
            {
                let _m = crate::marks::copy(&*kept.list, "ours: heap feed, buffer refresh");
                for (to, at, from, offset, len) in copies {
                    if !crate::gpuskip::skip(crate::gpuskip::Class::OursCopies) {
                        kept.held.push(to.clone());
                        kept.held.push(from.clone());
                        kept.list.CopyBufferRegion(to, at, from, offset, len);
                    }
                    n += 1;
                    bytes += len;
                }
            }
            kept.list.Close()?;
            Ok(Run { kept, copies: n, bytes })
        })()
    };
    match made {
        Ok(run) => Some(run),
        Err(e) => {
            tracing::warn!(error = %e, "DARNER_HEAP_FEED: no copy list; this send stays on the drawing queue");
            STATS[3].fetch_add(1, Ordering::Relaxed);
            None
        }
    }
}

impl Run {
    /// Puts the copies on the copy queue behind everything on `drawing` so
    /// far, and `drawing` behind them. Called right before the sync list
    /// goes to `drawing`, with nothing sent to it in between.
    pub(super) fn send(self, drawing: &ID3D12CommandQueue) {
        let mut guard = FEED.lock().unwrap_or_else(|e| e.into_inner());
        let Some(Some(feed)) = guard.as_mut() else {
            fail(format_args!("DARNER_HEAP_FEED: a run of copies with no copy queue"));
        };
        let Run { mut kept, copies, bytes } = self;
        // SAFETY: our queues and fences; the list is closed and its buffers
        // are the caller's (kept until the submission has finished).
        let sent = unsafe {
            (|| -> windows::core::Result<()> {
                feed.drawn_sent += 1;
                drawing.Signal(&feed.drawn, feed.drawn_sent)?;
                if feed.drawn.GetCompletedValue() < feed.drawn_sent {
                    feed.queue.Wait(&feed.drawn, feed.drawn_sent)?;
                }
                feed.queue.ExecuteCommandLists(&[Some(kept.list.cast()?)]);
                feed.copied_sent += 1;
                feed.queue.Signal(&feed.copied, feed.copied_sent)?;
                drawing.Wait(&feed.copied, feed.copied_sent)?;
                Ok(())
            })()
        };
        if let Err(e) = sent {
            fail(format_args!("DARNER_HEAP_FEED: copies could not be ordered on the copy queue ({e})"));
        }
        kept.after = feed.copied_sent;
        feed.free.push(kept);
        // (A list per run in flight; a few frames' worth is plenty.)
        if feed.free.len() > 64 {
            // SAFETY: a plain query.
            let done = unsafe { feed.copied.GetCompletedValue() };
            feed.free.retain(|k| k.after > done);
        }
        STATS[0].fetch_add(1, Ordering::Relaxed);
        STATS[1].fetch_add(copies, Ordering::Relaxed);
        STATS[2].fetch_add(bytes, Ordering::Relaxed);
    }
}

/// A send that stayed on the drawing queue although the feed is on (the
/// upload check looks at it, or tiles are mapped for it).
pub(super) fn stayed() {
    STATS[3].fetch_add(1, Ordering::Relaxed);
}

pub(super) fn line(frames: f64) {
    if !on() {
        return;
    }
    let [runs, copies, bytes, stayed] = [0, 1, 2, 3].map(|i| STATS[i].swap(0, Ordering::Relaxed) as f64 / frames);
    tracing::info!(
        "DARNER_HEAP_FEED: {runs:.1} copy-queue runs/frame, {copies:.0} copies, {:.1} MB/frame; {stayed:.1} sends/frame stayed on the drawing queue",
        bytes / 1048576.0
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fed_copies_land_before_the_drawing_queue_reads_them() {
        let host = host().expect("D3D12 device required for the heap feed test");
        // SAFETY: test-owned buffers; every command finishes before reuse.
        unsafe {
            let (source, data) = host.upload_buffer(4096).unwrap();
            let (readback, result) = host.shared_buffer(4096).unwrap();
            let card = host.uav_buffer(4096).unwrap();
            let (allocator, list) = host.make_prelude().unwrap();
            let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            assert!(prepare(host, std::iter::empty()).is_none());
            for round in 1..=3u64 {
                let expected: Vec<u8> = (0..4096).map(|i| (i as u8).wrapping_mul(31).wrapping_add(round as u8)).collect();
                std::ptr::copy_nonoverlapping(expected.as_ptr(), data, 4096);
                // Ranges as a send makes them: separate, unaligned, one empty.
                let copies = [(0u64, 5u64, 13u64), (1000, 1000, 0), (2048, 100, 777)];
                let run = prepare(host, copies.iter().map(|&(at, from, n)| (&card, at, &source, from, n))).unwrap();
                assert_eq!((run.copies, run.bytes), (2, 790));
                allocator.Reset().unwrap();
                list.Reset(&allocator, None).unwrap();
                // The card's copy is in the common state at the list's start, as
                // the sync list finds a copy whose runs went on the copy queue.
                list.CopyBufferRegion(&readback, 0, &card, 0, 4096);
                list.Close().unwrap();
                run.send(&host.queue);
                host.queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                host.queue.Signal(&fence, round).unwrap();
                fence.SetEventOnCompletion(round, HANDLE::default()).unwrap();
                let bytes = std::slice::from_raw_parts(result, 4096);
                assert_eq!(&bytes[..13], &expected[5..18]);
                assert_eq!(&bytes[2048..2048 + 777], &expected[100..877]);
            }
        }
    }
}
