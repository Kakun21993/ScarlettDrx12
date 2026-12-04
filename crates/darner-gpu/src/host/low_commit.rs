//! A warning on the screen when Windows is almost out of commit: the memory it can
//! still promise, counted with what the page files may still grow by
//! (`crate::residency::available_commit`).
//!
//! Why: when commit runs out, allocations fail in the whole process. Reports in
//! v2026.12.02.01/.02 showed it as a crash with no card error (swap.free 0.86 GB of
//! 47.5 GB), and before that as pipelines put off by the memory guard
//! (`crate::memguard`, free_commit_mb=543): a black weapon-wheel background and a
//! broken map. Both PCs had a page file too small for the run; the start's own
//! check (`play::memory_warning`) only looks at a fixed page file and only says it
//! on the console.
//!
//! The figures are read every 5 s; under the floor (`DARNER_LOW_COMMIT_MB`, default
//! 2048; `0` off) it is said once a run, in the log and on the screen for 30 s.

use std::time::{Duration, Instant};

use super::panel::Notice;

/// How often the figures are read.
const EVERY: Duration = Duration::from_secs(5);
/// The floor, when no switch names one.
const FLOOR_MB: u64 = 2048;

const LINES: [&str; 4] = [
    "Windows is almost out of memory (commit)",
    "the game may crash, or menus and the map break",
    "make the page file larger (48-64 GB) or",
    "lower texture quality in F1",
];

/// The floor this run (0: not watched).
fn floor() -> u64 {
    static FLOOR: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *FLOOR.get_or_init(|| floor_of(std::env::var("DARNER_LOW_COMMIT_MB").ok().as_deref()))
}

/// The floor a switch's value names, in bytes; not a number: the default.
fn floor_of(mb: Option<&str>) -> u64 {
    mb.and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(FLOOR_MB).saturating_mul(1 << 20)
}

/// Whether `free_commit` is under `floor` (a floor of 0 is never reached).
fn low(free_commit: u64, floor: u64) -> bool {
    floor > 0 && free_commit < floor
}

/// What is watched, and the notice once it is due.
#[derive(Default)]
pub(super) struct Watch {
    last: Option<Instant>,
    said: bool,
    notice: Option<Notice>,
}

impl Watch {
    /// Reads the figures when they are due, and gives the notice while it is shown.
    pub(super) fn due(&mut self) -> Option<&mut Notice> {
        if !self.said {
            let now = Instant::now();
            if self.last.is_none_or(|t| now.duration_since(t) >= EVERY) {
                self.last = Some(now);
                let floor = floor();
                if floor == 0 {
                    self.said = true;
                } else if let Some(f) = crate::memguard::figures_now()
                    && low(f.free_commit, floor)
                {
                    self.said = true;
                    tracing::warn!(
                        free_commit_mb = f.free_commit >> 20,
                        free_physical_mb = f.free_physical >> 20,
                        floor_mb = floor >> 20,
                        "Windows is almost out of commit: allocations may fail and the process end; make the page file larger (DARNER_LOW_COMMIT_MB; 0 off)"
                    );
                    self.notice = Some(Notice::of(&LINES));
                }
            }
        }
        self.notice.as_mut().filter(|n| n.showing())
    }
}

#[cfg(test)]
mod tests {
    use super::{FLOOR_MB, LINES, floor_of, low};

    #[test]
    fn the_floor_is_the_switch_or_the_default() {
        assert_eq!(floor_of(None), FLOOR_MB << 20);
        assert_eq!(floor_of(Some("x")), FLOOR_MB << 20);
        assert_eq!(floor_of(Some(" 512 ")), 512 << 20);
        assert_eq!(floor_of(Some("0")), 0);
    }

    #[test]
    fn under_the_floor_is_low_and_zero_is_off() {
        assert!(low(1 << 30, 2 << 30));
        assert!(!low(3 << 30, 2 << 30));
        assert!(!low(0, 0));
    }

    /// The lines fit the notice's width.
    #[test]
    fn the_lines_fit() {
        assert!(LINES.iter().all(|l| l.len() <= 52));
    }
}
