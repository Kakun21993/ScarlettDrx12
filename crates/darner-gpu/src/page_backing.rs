//! Roadmap 5: plan one card tile per physical page in the card-facing XMem window.
//! The snapshot only plans mappings. Its backing indices and section identities
//! are local to that snapshot and must not be used by work queued on the GPU.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

mod live;

const PAGE: usize = 64 << 10;
pub(crate) const BASE: usize = 0x7_8027_0000;
const LENGTH: usize = 24 << 30;
const STEP_TILES: usize = (2 << 30) / PAGE;
const WINDOW_COUNT: usize = LENGTH / PAGE / STEP_TILES - 1;

#[derive(Debug, Default)]
pub(crate) struct MappingPlan {
    pub(crate) physical_pages: usize,
    mapped_pages: usize,
    /// Entries are (tile in the window, index in this plan's backing).
    pub(crate) windows: [Vec<(usize, usize)>; WINDOW_COUNT],
}

pub(crate) fn plan(views: &[(usize, usize, usize, usize)]) -> MappingPlan {
    let mut plan = MappingPlan::default();
    let mut backing_tiles = HashMap::new();
    for &(address, bytes, section, first_page) in views {
        let from = address.max(BASE);
        let to = address.saturating_add(bytes).min(BASE + LENGTH);
        if from >= to || address % PAGE != 0 || bytes % PAGE != 0 {
            continue;
        }
        for at in (from..to).step_by(PAGE) {
            let key = (section, first_page + (at - address) / PAGE);
            let next_tile = backing_tiles.len();
            let backing = *backing_tiles.entry(key).or_insert(next_tile);
            let page = (at - BASE) / PAGE;
            let window = page / STEP_TILES;
            for index in window.saturating_sub(1)..=window.min(WINDOW_COUNT - 1) {
                plan.windows[index].push((page - index * STEP_TILES, backing));
            }
            plan.mapped_pages += 1;
        }
    }
    plan.physical_pages = backing_tiles.len();
    plan
}

/// Enable live planning and logging for this title's card-facing window.
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_PAGE_BACKING_PLAN").is_some_and(|v| v == "1"))
}

/// A completed XMem alias operation. The diagnostic only samples the first
/// overlapping page of each destination range.
pub fn alias_completed(at: usize, len: usize) {
    let end = at
        .saturating_add(len)
        .min(BASE + LENGTH - STEP_TILES * PAGE);
    let first = at.max(BASE + STEP_TILES * PAGE);
    if first < end && first.next_multiple_of(PAGE) < end && on() {
        let first = first.next_multiple_of(PAGE);
        live::note_alias(first);
    }
}

/// Whether completed DirectStorage writes should feed the live backing probe.
pub fn capture_writes() -> bool {
    on() && live::enabled()
}

/// DirectStorage has finished writing this run of physical pages, including
/// pages that currently have no title virtual address.
pub fn physical_written(section: usize, first: usize, count: usize) {
    live::note_write(section, first, count);
}

pub(crate) fn tick() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    if !on() {
        return;
    }
    let Some(world) = crate::world_since() else {
        return;
    };
    let interval = world.elapsed().as_secs() / 15;
    let previous = LAST.load(Relaxed);
    if interval <= previous
        || LAST
            .compare_exchange(previous, interval, Relaxed, Relaxed)
            .is_err()
    {
        return;
    }
    // Take the XMem snapshot off the submit thread. Its physical-view lock
    // covers the metadata copy, not the work of building the plan.
    if let Err(error) = std::thread::Builder::new()
        .name("darner-page-plan".into())
        .spawn(|| {
            let Some(views) = crate::poolcensus::physical_views() else {
                return;
            };
            let plan = plan(&views);
            let window_tiles: usize = plan.windows.iter().map(Vec::len).sum();
            tracing::info!(
                mapped_pages = plan.mapped_pages,
                physical_pages = plan.physical_pages,
                backing_mib = plan.physical_pages as f64 / 16.0,
                window_tiles,
                "roadmap 5 card page backing plan"
            );
            live::check(views);
        })
    {
        tracing::warn!(%error, "could not sample the card page backing plan");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_and_overlapping_windows_share_the_same_backing_tile() {
        let middle = BASE + STEP_TILES * PAGE;
        let plan = plan(&[
            (BASE, PAGE, 1, 5),
            (middle, PAGE, 1, 5),
            (middle + PAGE, PAGE, 2, 5),
        ]);
        assert_eq!(plan.physical_pages, 2);
        assert_eq!(plan.mapped_pages, 3);
        assert_eq!(
            plan.windows[0],
            [(0, 0), (STEP_TILES, 0), (STEP_TILES + 1, 1)]
        );
        assert_eq!(plan.windows[1], [(0, 0), (1, 1)]);
    }

    #[test]
    fn clips_both_ends_and_preserves_the_physical_index() {
        let end = BASE + LENGTH;
        let plan = plan(&[
            (BASE - PAGE, 2 * PAGE, 1, 8),
            (BASE + PAGE, PAGE, 1, 9),
            (end - PAGE, 2 * PAGE, 2, 0),
        ]);
        assert_eq!(plan.physical_pages, 2);
        assert_eq!(plan.mapped_pages, 3);
        assert_eq!(plan.windows[0], [(0, 0), (1, 0)]);
        assert_eq!(plan.windows[WINDOW_COUNT - 1], [(2 * STEP_TILES - 1, 1)]);
    }
}
