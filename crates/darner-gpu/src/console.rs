//! Which console the title runs on. Titles pick settings (resolution,
//! memory budgets) by it, so the user chooses; Series X unless told.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

const GIB: usize = 1 << 30;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Console {
    #[default]
    SeriesX,
    SeriesS,
}

impl Console {
    /// The GPU's pipes and packers, which the addresses of the XOR swizzle
    /// modes depend on.
    pub fn pipes(self) -> darner_formats::texture::PipeConfig {
        match self {
            Console::SeriesX => darner_formats::texture::PipeConfig::Pipes32Packers8,
            Console::SeriesS => darner_formats::texture::PipeConfig::Pipes8Packers4,
        }
    }

    /// Title memory in bytes: (GPU-optimal, standard). Series X in the
    /// advanced configuration; Series S has one range, counted as standard
    /// (7,776 MiB, the published console-mode figure). The optional
    /// title limit reduces the GPU-optimal range first.
    // shortcut: later system updates gave Series S titles more (amount not
    // published here); the title sizes nothing from this figure
    // (it goes by the device type), so update it if a title does.
    pub fn title_memory(self) -> (usize, usize) {
        static LIMIT: OnceLock<usize> = OnceLock::new();
        let limit = *LIMIT.get_or_init(|| {
            let Ok(value) = std::env::var("DARNER_TITLE_MEMORY_GIB") else {
                return usize::MAX;
            };
            match value.trim().parse::<f64>() {
                Ok(0.0) => usize::MAX,
                Ok(gib) if gib.is_finite() && gib >= 1.0 / 1024.0 => {
                    let mib = (gib * 1024.0).round() as usize;
                    mib.saturating_mul(1 << 20)
                }
                _ => {
                    tracing::warn!(%value, "ignoring invalid DARNER_TITLE_MEMORY_GIB");
                    usize::MAX
                }
            }
        });
        self.title_memory_with_limit(limit)
    }

    fn title_memory_with_limit(self, limit: usize) -> (usize, usize) {
        let (gpu_optimal, standard) = match self {
            Console::SeriesX => (10 * GIB, 7 * GIB / 2),
            Console::SeriesS => (0, 7_776 << 20),
        };
        let standard = standard.min(limit);
        (gpu_optimal.min(limit - standard), standard)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Console::SeriesX => "Xbox Series X",
            Console::SeriesS => "Xbox Series S",
        }
    }
}

static SERIES_S: AtomicBool = AtomicBool::new(false);

/// Set before the title starts.
pub fn set(console: Console) {
    SERIES_S.store(console == Console::SeriesS, Ordering::Relaxed);
}

pub fn current() -> Console {
    if SERIES_S.load(Ordering::Relaxed) {
        Console::SeriesS
    } else {
        Console::SeriesX
    }
}

#[cfg(test)]
mod tests {
    use super::{Console, GIB};

    #[test]
    fn title_memory_limit_reduces_the_gpu_optimal_range_first() {
        assert_eq!(Console::SeriesX.title_memory_with_limit(usize::MAX), (10 * GIB, 7 * GIB / 2));
        assert_eq!(Console::SeriesX.title_memory_with_limit(8 * GIB), (9 * GIB / 2, 7 * GIB / 2));
        assert_eq!(Console::SeriesX.title_memory_with_limit(3 * GIB), (0, 3 * GIB));
        assert_eq!(Console::SeriesS.title_memory_with_limit(8 * GIB), (0, 7_776 << 20));
        assert_eq!(Console::SeriesS.title_memory_with_limit(6 * GIB), (0, 6 * GIB));
    }
}
