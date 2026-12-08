//! Working-set eviction of backing read for a completed background texture upload.

use std::cell::RefCell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};

use crate::memcalls::ps::PSAPI_WORKING_SET_EX_INFORMATION;

const MAX_RANGES: usize = 2048;
const SLICE_BYTES: u64 = 4 << 20;

type Trim = Box<dyn FnOnce(&mut Vec<PSAPI_WORKING_SET_EX_INFORMATION>) -> u64 + Send>;

thread_local! {
    static READING: RefCell<Option<Vec<Trim>>> = const { RefCell::new(None) };
}

static QUEUED: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static TAKEN: AtomicU64 = AtomicU64::new(0);
static LAST_LOG: AtomicU64 = AtomicU64::new(0);

pub fn enabled() -> bool {
    crate::asked_for!("DARNER_STREAM_TEXTURE_TRIM")
}

pub fn collecting() -> bool {
    enabled() && READING.with(|r| r.borrow().as_ref().is_some_and(|r| r.len() < MAX_RANGES))
}

pub fn remember(
    trim: impl FnOnce(&mut Vec<PSAPI_WORKING_SET_EX_INFORMATION>) -> u64 + Send + 'static,
) {
    READING.with(|r| {
        if let Some(ranges) = r.borrow_mut().as_mut()
            && ranges.len() < MAX_RANGES
        {
            ranges.push(Box::new(trim));
        }
    });
}

pub(crate) fn collect(read: impl FnOnce()) -> Vec<Trim> {
    let active = enabled();
    if active {
        READING.with(|r| *r.borrow_mut() = Some(Vec::new()));
    }
    read();
    if active {
        READING.with(|r| r.borrow_mut().take().unwrap_or_default())
    } else {
        Vec::new()
    }
}

/// Called only after the copy queue's fence is confirmed complete.
pub(crate) fn completed(ranges: Vec<Trim>) {
    if ranges.is_empty() {
        return;
    }
    let count = ranges.len() as u64;
    match worker().map(|to| to.try_send(ranges)) {
        Some(Ok(())) => {
            QUEUED.fetch_add(count, Relaxed);
        }
        Some(Err(TrySendError::Full(_) | TrySendError::Disconnected(_))) | None => {
            DROPPED.fetch_add(count, Relaxed);
        }
    }
}

fn worker() -> Option<&'static SyncSender<Vec<Trim>>> {
    static WORKER: OnceLock<Option<SyncSender<Vec<Trim>>>> = OnceLock::new();
    WORKER
        .get_or_init(|| {
            let (to, from) = sync_channel::<Vec<Trim>>(8);
            std::thread::Builder::new()
                .name("darner-stream-texture-trim".into())
                .spawn(move || {
                    crate::cores::keep_off_the_frames_cores("stream texture trim");
                    let mut query = Vec::new();
                    let mut bytes = 0;
                    let mut since = std::time::Instant::now();
                    for batch in from {
                        for trim in batch {
                            if bytes >= SLICE_BYTES || since.elapsed().as_millis() >= 2 {
                                std::thread::sleep(std::time::Duration::from_millis(16));
                                since = std::time::Instant::now();
                                bytes = 0;
                            }
                            let taken = trim(&mut query);
                            bytes += taken;
                            TAKEN.fetch_add(taken, Relaxed);
                        }
                    }
                })
                .ok()?;
            Some(to)
        })
        .as_ref()
}

/// Trim an unlocked pageable part of an owned section window. The caller
/// keeps that exact window alive for the call.
pub fn take_range(
    base: usize,
    len: usize,
    query: &mut Vec<PSAPI_WORKING_SET_EX_INFORMATION>,
) -> u64 {
    crate::ramtrim::take_range(base, len, query)
}

pub(crate) fn log() {
    if !enabled() {
        return;
    }
    let now = crate::host::now_ms();
    let previous = LAST_LOG.load(Relaxed);
    if now.saturating_sub(previous) >= 15_000
        && LAST_LOG
            .compare_exchange(previous, now, Relaxed, Relaxed)
            .is_ok()
    {
        tracing::info!(
            queued_ranges = QUEUED.load(Relaxed),
            dropped_ranges = DROPPED.load(Relaxed),
            trim_requested_mib = TAKEN.load(Relaxed) as f64 / (1 << 20) as f64,
            "stream texture working set (DARNER_STREAM_TEXTURE_TRIM=1)"
        );
    }
}
