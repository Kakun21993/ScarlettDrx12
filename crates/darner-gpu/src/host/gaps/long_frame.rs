//! `DARNER_LONG_FRAMES=1` (off by default): a log line for every frame of 50 ms or more, with what
//! its own time went to, so the lines around a hitch say what it was (a new pipeline, a texture
//! refresh, a move of pages). The once-a-second lines average a hitch away.
//!
//! Port of lobomfz/VIctory-xmem PR #258 (author Jojonobody2). Differences: a switch, the run totals
//! (`total`, which a once-a-second swap does not zero) instead of the live counters, and a pure
//! decision ([`due`], [`spent`]) that is tested.
//!
//! Here, under `gaps`, only because the counters are private to `host.rs` (over the policy's size
//! limit, so it cannot take a new line): a descendant of `host` can read them.
//!
//! Cost with the switch off: one relaxed load. On: twelve relaxed loads and an uncontended lock per
//! frame, no allocation; a line only for a long frame.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::host::{PREPARING, PREPARING_TAKEN, SUBMISSION_TAKEN, SUBMISSION_US, total};

/// A frame at least this long gets a line.
const LONG_MS: f32 = 50.0;
/// At most this many lines in a run.
const MAX_LINES: u64 = 5000;
/// Counters read: submission preparing and GPU wait (microseconds), title copies (microseconds,
/// bytes), texture refreshes (microseconds, bytes hashed).
const N: usize = 6;

/// A frame of `ms` gets a line when it is long and `told` lines were written before it.
fn due(ms: f32, told: u64) -> bool {
    ms >= LONG_MS && told < MAX_LINES
}

/// What a counter's total grew by. The totals wrap, and submitting threads take time back from
/// `PREPARING[0]` and `[2]`, so a total can go down between two frames: that reads as 0.
fn spent(now: u64, before: u64) -> u64 {
    let d = now.wrapping_sub(before);
    if d > u64::MAX / 2 { 0 } else { d }
}

fn totals() -> [u64; N] {
    [
        total(&SUBMISSION_US[0], &SUBMISSION_TAKEN[0]),
        total(&SUBMISSION_US[1], &SUBMISSION_TAKEN[1]),
        total(&PREPARING[0], &PREPARING_TAKEN[0]),
        total(&PREPARING[1], &PREPARING_TAKEN[1]),
        total(&PREPARING[2], &PREPARING_TAKEN[2]),
        total(&PREPARING[3], &PREPARING_TAKEN[3]),
    ]
}

fn round(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// A frame was presented, `interval_ms` after the one before.
pub(crate) fn frame(interval_ms: f32) {
    if !crate::asked_for!("DARNER_LONG_FRAMES") {
        return;
    }
    static LAST: Mutex<Option<[u64; N]>> = Mutex::new(None);
    static TOLD: AtomicU64 = AtomicU64::new(0);
    let now = totals();
    let before = LAST.lock().unwrap_or_else(|e| e.into_inner()).replace(now);
    let Some(before) = before else { return };
    if !due(interval_ms, TOLD.load(Ordering::Relaxed)) {
        return;
    }
    TOLD.fetch_add(1, Ordering::Relaxed);
    let d: [u64; N] = std::array::from_fn(|i| spent(now[i], before[i]));
    tracing::info!(
        ms = round(f64::from(interval_ms)),
        preparing_ms = round(d[0] as f64 / 1e3),
        gpu_wait_ms = round(d[1] as f64 / 1e3),
        copy_ms = round(d[2] as f64 / 1e3),
        copy_mb = round(d[3] as f64 / 1e6),
        texture_ms = round(d[4] as f64 / 1e3),
        texture_mb = round(d[5] as f64 / 1e6),
        "long frame"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_is_long_from_fifty_ms() {
        assert!(!due(49.9, 0));
        assert!(due(50.0, 0));
        assert!(due(400.0, 0));
    }

    #[test]
    fn the_cap_stops_the_lines() {
        assert!(due(60.0, MAX_LINES - 1));
        assert!(!due(60.0, MAX_LINES));
    }

    #[test]
    fn a_total_that_went_back_or_wrapped_reads_right() {
        assert_eq!(spent(130, 100), 30);
        assert_eq!(spent(100, 130), 0);
        assert_eq!(spent(5, u64::MAX - 4), 10);
    }
}
