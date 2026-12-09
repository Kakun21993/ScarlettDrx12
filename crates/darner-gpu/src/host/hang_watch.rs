//! Which of our queues stood still before the host device went, and how much
//! of the streaming allocator's arena reached the generic path (the hang with
//! the port source's pager on; read by the "when the host device went" report
//! and the once-a-second line).
//!
//! With the pager on the device is removed as hung (no page fault, no list of
//! the breadcrumbs stopped part-way) while the drawing queue's submissions
//! were still landing a few hundred milliseconds before. Whether one of our
//! queues held work it did not run for seconds (a timeout: a list that never
//! ends, or a wait on a fence that is not signalled) or all of them moved up
//! to the loss (a fault the card raised at once) was not in the log. Here a
//! thread of ours reads the fences of the drawing queue, the copy-queue relay
//! (`super::ported_core_upload`) and the pieces' tile mappings
//! (`super::ported_core_pieces`) every [`EVERY`] and keeps, for each, the
//! last value signalled, the last value reached, when it last moved, and how
//! long it had work and reached nothing new. Once a fence reads `u64::MAX`
//! (the device is gone) it stops, so the figures stand as they were at the
//! loss, and the time the sampler first saw it is kept.
//!
//! Beside it, counts of the arena reaching the generic path: an address of
//! the arena asked of `crate::shadow::find` with no piece behind it (served as
//! any title memory: a window copy), and a generic read of title memory in
//! the arena that failed (the pager had given the pages back).
//!
//! Started with the relay (`DARNER_PORTED_CORE_UPLOAD=1`) or with
//! `DARNER_HANG_WATCH=1`; otherwise nothing here runs or is said.
use super::*;

/// How often the fences are read.
const EVERY: Duration = Duration::from_millis(10);

pub(super) const DRAWING: usize = 0;
pub(super) const COPY: usize = 1;
pub(super) const TILES: usize = 2;
const QUEUES: usize = 3;
const NAMES: [&str; QUEUES] = ["the drawing queue", "the copy-queue relay", "the pieces' tile mappings (drawing queue)"];

/// A fence, free-threaded.
struct Fence(ID3D12Fence);
// SAFETY: a fence is free-threaded.
unsafe impl Send for Fence {}
// SAFETY: as above.
unsafe impl Sync for Fence {}

struct Slot {
    fence: OnceLock<Fence>,
    /// The last value signalled (as told by the sender).
    sent: AtomicU64,
    /// The last value read as reached, and when it last changed.
    reached: AtomicU64,
    moved_us: AtomicU64,
    /// Since when the fence has stood below `sent` with no new value (0:
    /// caught up).
    behind_since_us: AtomicU64,
    /// The longest such stand since the last line, and since the start.
    stood_line_us: AtomicU64,
    stood_ever_us: AtomicU64,
}

impl Slot {
    const fn new() -> Self {
        Slot {
            fence: OnceLock::new(),
            sent: AtomicU64::new(0),
            reached: AtomicU64::new(0),
            moved_us: AtomicU64::new(0),
            behind_since_us: AtomicU64::new(0),
            stood_line_us: AtomicU64::new(0),
            stood_ever_us: AtomicU64::new(0),
        }
    }
}

static SLOTS: [Slot; QUEUES] = [const { Slot::new() }; QUEUES];

/// When the sampler first read a fence as `u64::MAX` (0: not seen).
static GONE_US: AtomicU64 = AtomicU64::new(0);
/// When the sampler last read the fences.
static SAMPLED_US: AtomicU64 = AtomicU64::new(0);
static STARTED: OnceLock<bool> = OnceLock::new();

/// The latest wait put: [0] the drawing queue's on the copy-queue relay's
/// fence, [1] the copy queue's on the tile mappings' fence; (value, when).
static WAITS: [[AtomicU64; 2]; 2] = [const { [const { AtomicU64::new(0) }; 2] }; 2];

/// The arena on the generic path, since the last line and up to the last
/// line: asks with no piece (count, bytes asked), generic reads that failed
/// (count, bytes).
static ARENA_LINE: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static ARENA_EVER: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn asked() -> bool {
    std::env::var_os("DARNER_HANG_WATCH").is_some_and(|v| v == "1")
}

fn started() -> bool {
    STARTED.get().copied().unwrap_or(false)
}

/// Starts the sampler (once): with the relay, or asked for.
pub(super) fn start() {
    STARTED.get_or_init(|| {
        let spawned = std::thread::Builder::new()
            .name("hang watch".into())
            .spawn(|| {
                while sample() {
                    std::thread::sleep(EVERY);
                }
            })
            .is_ok();
        if spawned {
            tracing::info!(
                "hang watch: the drawing queue's, the copy-queue relay's and the tile mappings' fences are read every \
                 {} ms; the report at the device's loss says when each last moved",
                EVERY.as_millis()
            );
        }
        spawned
    });
}

/// `slot`'s fence (once) and a value signalled on it.
pub(super) fn sent(slot: usize, fence: &ID3D12Fence, value: u64) {
    if !started() {
        return;
    }
    let s = &SLOTS[slot];
    let _ = s.fence.get_or_init(|| Fence(fence.clone()));
    s.sent.fetch_max(value, Ordering::Relaxed);
}

/// A wait was put: `which` 0 the drawing queue on the relay's fence, 1 the
/// copy queue on the tile mappings' fence.
pub(super) fn waited(which: usize, value: u64) {
    if !started() {
        return;
    }
    WAITS[which][0].store(value, Ordering::Relaxed);
    WAITS[which][1].store(now_us(), Ordering::Relaxed);
}

/// `crate::shadow::find` was asked for `len` bytes at an address of the arena
/// that no piece holds.
pub(crate) fn arena_asked(len: u64) {
    ARENA_LINE[0].fetch_add(1, Ordering::Relaxed);
    ARENA_LINE[1].fetch_add(len, Ordering::Relaxed);
}

/// A generic read of `len` bytes of title memory at `at` failed: counted if
/// it lies in the arena.
pub(super) fn read_failed(at: usize, len: usize) {
    if !crate::pager::in_arena(at, 1) {
        return;
    }
    ARENA_LINE[2].fetch_add(1, Ordering::Relaxed);
    ARENA_LINE[3].fetch_add(len as u64, Ordering::Relaxed);
}

/// One reading of the fences; false once the device is gone.
fn sample() -> bool {
    let now = now_us();
    // The drawing queue: its fence and the last value signalled on it (the
    // submission lock's; skipped while another thread holds it).
    if let Some(host) = super::host() {
        let s = &SLOTS[DRAWING];
        let _ = s.fence.get_or_init(|| Fence(host.fence.clone()));
        if let Ok(submitted) = host.submitted.try_lock() {
            s.sent.fetch_max(*submitted, Ordering::Relaxed);
        }
    }
    for s in &SLOTS {
        let Some(fence) = s.fence.get() else { continue };
        // SAFETY: a plain query of a live fence.
        let value = unsafe { fence.0.GetCompletedValue() };
        if value == u64::MAX {
            let _ = GONE_US.compare_exchange(0, now, Ordering::AcqRel, Ordering::Relaxed);
            return false;
        }
        let was = s.reached.swap(value, Ordering::Relaxed);
        if value != was {
            s.moved_us.store(now, Ordering::Relaxed);
        }
        if value >= s.sent.load(Ordering::Relaxed) {
            s.behind_since_us.store(0, Ordering::Relaxed);
            continue;
        }
        let since = s.behind_since_us.load(Ordering::Relaxed);
        if since == 0 || value != was {
            s.behind_since_us.store(now, Ordering::Relaxed);
        } else {
            let stood = now - since;
            s.stood_line_us.fetch_max(stood, Ordering::Relaxed);
            s.stood_ever_us.fetch_max(stood, Ordering::Relaxed);
        }
    }
    SAMPLED_US.store(now, Ordering::Relaxed);
    true
}

/// The counts of the last line (taken, and added to the run's) or of the run
/// (read, with those since the last line).
fn arena_text(counts: &[AtomicU64; 4], take: bool) -> String {
    let c: [u64; 4] = std::array::from_fn(|i| {
        if take {
            let n = counts[i].swap(0, Ordering::Relaxed);
            ARENA_EVER[i].fetch_add(n, Ordering::Relaxed);
            n
        } else {
            counts[i].load(Ordering::Relaxed) + ARENA_LINE[i].load(Ordering::Relaxed)
        }
    });
    format!(
        "{} asks of the streaming arena with no piece ({:.2} MB asked), {} generic reads in it that failed ({:.2} MB)",
        c[0],
        c[1] as f64 / 1e6,
        c[2],
        c[3] as f64 / 1e6
    )
}

/// The frame line's part (once a second).
pub(super) fn line(frames: f64) {
    if !started() && (asked() || ported_core_upload::on()) {
        start();
    }
    if !started() {
        return;
    }
    let mut text = String::new();
    for (i, s) in SLOTS.iter().enumerate() {
        if s.fence.get().is_none() {
            continue;
        }
        use std::fmt::Write;
        let _ = write!(
            text,
            "{}{} {:.1} ms (signalled {}, reached {})",
            if text.is_empty() { "" } else { ", " },
            NAMES[i],
            s.stood_line_us.swap(0, Ordering::Relaxed) as f64 / 1000.0,
            s.sent.load(Ordering::Relaxed),
            s.reached.load(Ordering::Relaxed),
        );
    }
    tracing::info!(
        "hang watch, since the last line ({frames:.0} frames): the longest a queue had work and reached no new value: {}; {}",
        if text.is_empty() { "no fence read yet".to_owned() } else { text },
        arena_text(&ARENA_LINE, true)
    );
}

/// For the "when the host device went" report: each queue's fence as the
/// sampler last read it before the loss, and the arena's counts.
pub(crate) fn removal_note() -> String {
    use std::fmt::Write;
    if !started() {
        return String::new();
    }
    let now = now_us();
    let gone = GONE_US.load(Ordering::Acquire);
    // Times are counted back from the loss as the sampler saw it, else from now.
    let (at, from) = if gone != 0 { (gone, "the loss") } else { (now, "this report") };
    let back = |t: u64| at.saturating_sub(t) as f64 / 1000.0;
    let mut text = format!(
        "; hang watch (fences read every {} ms): {}, last read before it {:.1} ms",
        EVERY.as_millis(),
        if gone != 0 {
            format!("the sampler saw the fences gone {:.1} ms before this report", now.saturating_sub(gone) as f64 / 1000.0)
        } else {
            "the sampler did not see the fences gone".to_owned()
        },
        back(SAMPLED_US.load(Ordering::Relaxed)),
    );
    for (i, s) in SLOTS.iter().enumerate() {
        if s.fence.get().is_none() {
            continue;
        }
        let (sent, reached) = (s.sent.load(Ordering::Relaxed), s.reached.load(Ordering::Relaxed));
        let behind = s.behind_since_us.load(Ordering::Relaxed);
        let _ = write!(
            text,
            "; {}: signalled {sent}, reached {reached} ({} behind), its last new value {:.1} ms before {from}, {}, the longest such stand in the run {:.1} ms",
            NAMES[i],
            sent.saturating_sub(reached),
            back(s.moved_us.load(Ordering::Relaxed)),
            if behind == 0 {
                "caught up".to_owned()
            } else {
                format!("standing with work and no new value for {:.1} ms", back(behind))
            },
            s.stood_ever_us.load(Ordering::Relaxed) as f64 / 1000.0,
        );
    }
    for (which, what) in [(0, "the drawing queue's last wait on the relay"), (1, "the copy queue's last wait on the tile mappings")] {
        let when = WAITS[which][1].load(Ordering::Relaxed);
        if when != 0 {
            let _ = write!(text, "; {what}: value {} put {:.1} ms before {from}", WAITS[which][0].load(Ordering::Relaxed), back(when));
        }
    }
    let _ = write!(text, "; since the start {}", arena_text(&ARENA_EVER, false));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arena_counts_name_every_figure() {
        let set = [5u64, 1_000_000, 2, 3_000_000];
        let counts: [AtomicU64; 4] = std::array::from_fn(|i| AtomicU64::new(set[i]));
        let ever: [u64; 4] = std::array::from_fn(|i| ARENA_EVER[i].load(Ordering::Relaxed));
        let text = arena_text(&counts, true);
        // (Taken into the run's counts.)
        assert!((0..4).all(|i| ARENA_EVER[i].load(Ordering::Relaxed) >= ever[i] + set[i]));
        assert_eq!(text, "5 asks of the streaming arena with no piece (1.00 MB asked), 2 generic reads in it that failed (3.00 MB)");
        assert!(counts.iter().all(|c| c.load(Ordering::Relaxed) == 0));
    }

    #[test]
    fn nothing_is_said_before_the_watch_starts() {
        if !started() {
            assert!(removal_note().is_empty());
        }
    }
}
