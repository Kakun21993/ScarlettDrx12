//! What the layer holds of host pipelines, in one line every 30 s and one at
//! the end of the title's run (always on: a few atomics). Each pipeline
//! object alive holds the driver's code for it in the PC's memory (about
//! 0.19 MB measured); the makers let go of those made ahead that no draw
//! asked for (`make::release_ahead`), and whether that frees anything is
//! counted here, not assumed: [`let_go`] gives back the layer's reference
//! itself and reads the count COM returns.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::ID3D12PipelineState;
use windows::core::Interface;

/// Host pipelines alive (graphics, compute, mesh): one per [`Held`].
static LIVE: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// Pipelines let go whose last reference went with ours ([`let_go`]).
static FREED: AtomicU64 = AtomicU64::new(0);
/// Pipelines let go and made again for a draw that asked, and how long that
/// took: a count per bucket of [`BOUNDS_MS`], and the longest.
static AGAIN: AtomicU64 = AtomicU64::new(0);
static AGAIN_MS: [AtomicU64; BOUNDS_MS.len()] = [const { AtomicU64::new(0) }; BOUNDS_MS.len()];
static AGAIN_LONGEST_MS: AtomicU64 = AtomicU64::new(0);
/// Compute pipelines the host refused that were made again from the conservative translation
/// (`DARNER_PIPELINE_RETRY`, `super::host::retry_conservative`): tried, and made.
static RETRIED: AtomicU64 = AtomicU64::new(0);
static RETRY_MADE: AtomicU64 = AtomicU64::new(0);
/// When the line was last logged ([`tick`]).
static SAID_MS: AtomicU64 = AtomicU64::new(0);

/// Upper bounds of the time buckets, in milliseconds (about a quarter apart).
const BOUNDS_MS: [u64; 32] = [
    1, 2, 3, 4, 5, 6, 8, 10, 12, 16, 20, 25, 32, 40, 50, 64, 80, 100, 128, 160, 200, 256, 320, 400, 512, 640, 800,
    1024, 1280, 1600, 2048, u64::MAX,
];

const EVERY_MS: u64 = 30_000;

/// Counts a host pipeline alive while it lives (a field of `HostPipeline`).
pub(crate) struct Held(usize);

impl Held {
    pub(crate) fn new(compute: bool, mesh: bool) -> Held {
        let kind = if compute { 1 } else if mesh { 2 } else { 0 };
        LIVE[kind].fetch_add(1, Relaxed);
        Held(kind)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        LIVE[self.0].fetch_sub(1, Relaxed);
    }
}

/// Gives back the layer's reference to `pso`; true when it was the last one
/// (the object is freed). The count COM's `Release` returns is what is left:
/// any other holder (the rebuild's list, a command list not yet reset, the
/// host's library if it took one) keeps it above zero.
pub(crate) fn let_go(pso: ID3D12PipelineState) -> bool {
    let raw = pso.into_raw();
    // SAFETY: a COM object starts with its method table, whose first three
    // entries are IUnknown's; `into_raw` handed this call our reference,
    // which `Release` gives back once.
    let left = unsafe { ((**(raw as *mut *const windows::core::IUnknown_Vtbl)).Release)(raw) };
    if left == 0 {
        FREED.fetch_add(1, Relaxed);
    }
    left == 0
}

/// A pipeline let go before was made again for a draw in `ms`.
pub(crate) fn made_again(ms: u64) {
    AGAIN.fetch_add(1, Relaxed);
    AGAIN_MS[bucket(ms)].fetch_add(1, Relaxed);
    AGAIN_LONGEST_MS.fetch_max(ms, Relaxed);
}

/// A refused compute pipeline was tried again from its conservative translation; `made`:
/// the host took it.
pub(crate) fn retried(made: bool) {
    RETRIED.fetch_add(1, Relaxed);
    RETRY_MADE.fetch_add(u64::from(made), Relaxed);
}

fn bucket(ms: u64) -> usize {
    BOUNDS_MS.iter().position(|&b| ms < b).unwrap_or(BOUNDS_MS.len() - 1)
}

/// The bucket bound under which half of `counts` lie (0 with none).
fn median_under(counts: &[u64]) -> u64 {
    let all: u64 = counts.iter().sum();
    if all == 0 {
        return 0;
    }
    let mut seen = 0;
    for (n, &c) in counts.iter().enumerate() {
        seen += c;
        if seen * 2 >= all {
            return BOUNDS_MS[n];
        }
    }
    u64::MAX
}

/// Called once a second with the host's sweeps: the line every 30 s.
pub(crate) fn tick() {
    let now = crate::host::now_ms().max(1);
    let said = SAID_MS.load(Relaxed);
    if said == 0 {
        SAID_MS.store(now, Relaxed);
        return;
    }
    if now.saturating_sub(said) < EVERY_MS || SAID_MS.compare_exchange(said, now, Relaxed, Relaxed).is_err() {
        return;
    }
    say("");
}

/// The line at the end of the title's run.
pub(crate) fn at_exit() {
    say(" (at exit)");
}

fn say(when: &str) {
    let [g, c, m] = [0, 1, 2].map(|k| LIVE[k].load(Relaxed));
    let counts: Vec<u64> = AGAIN_MS.iter().map(|b| b.load(Relaxed)).collect();
    let median = median_under(&counts);
    tracing::info!(
        "pipelines{when}: live objects {} (graphics {g}, compute {c}, mesh {m}), made ahead and released {} (objects really freed {}: the last reference went), asked for again after a release {} (remade from the library in ms: median under {}, longest {}), kept for a rebuild {}, refused and retried without the wave-size pin {} (made {})",
        g + c + m,
        super::make::released(),
        FREED.load(Relaxed),
        AGAIN.load(Relaxed),
        if median == u64::MAX { "2048 or over".to_owned() } else { median.to_string() },
        AGAIN_LONGEST_MS.load(Relaxed),
        super::library::kept_objects(),
        RETRIED.load(Relaxed),
        RETRY_MADE.load(Relaxed),
    );
}
