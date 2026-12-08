//! Physical provenance for the section-window bytes used by texture uploads.

use super::{PAGE, Section};
use darner_gpu::stream_texture_trim as trim;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

const HOST_PAGE: usize = 4096;
const _: () = assert!(PAGE / HOST_PAGE == u16::BITS as usize);

#[derive(Clone, Copy)]
pub(super) struct Streamed {
    stamp: u64,
    pages: u16,
}

pub(super) type Tags = HashMap<usize, Streamed>;
static STAMP: AtomicU64 = AtomicU64::new(1);

fn whole_pages(from: usize, to: usize) -> u16 {
    let first = from.div_ceil(HOST_PAGE);
    let last = to / HOST_PAGE;
    if first >= last {
        return 0;
    }
    ((1u32 << last) - (1u32 << first)) as u16
}

pub(super) fn invalidate(section: &Section, start: usize, len: usize) {
    if len == 0 {
        return;
    }
    if let Some(tags) = section.texture_tags.get() {
        let end = start + len;
        let stamp = STAMP.fetch_add(1, Relaxed);
        let mut tags = tags.lock().unwrap_or_else(|e| e.into_inner());
        for index in start / PAGE..end.div_ceil(PAGE) {
            let Some(tag) = tags.get_mut(&index) else {
                continue;
            };
            let base = index * PAGE;
            let from = start.saturating_sub(base) / HOST_PAGE * HOST_PAGE;
            let to = (end - base).min(PAGE).div_ceil(HOST_PAGE) * HOST_PAGE;
            tag.pages &= !whole_pages(from, to);
            tag.stamp = stamp;
            if tag.pages == 0 {
                tags.remove(&index);
            }
        }
    }
}

pub(super) fn streamed(section: &Section, start: usize, len: usize) {
    if len == 0 {
        return;
    }
    let end = start + len;
    let stamp = STAMP.fetch_add(1, Relaxed);
    let mut tags = section
        .texture_tags
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for index in start / PAGE..end.div_ceil(PAGE) {
        let base = index * PAGE;
        let pages = whole_pages(start.saturating_sub(base), (end - base).min(PAGE));
        if pages != 0 {
            let tag = tags.entry(index).or_insert(Streamed { stamp, pages: 0 });
            tag.pages |= pages;
            tag.stamp = stamp;
        }
    }
}

/// Take a snapshot before the staging copy. Keep the physical section identity
/// and tag generation, so remapping or reusing the title address cannot direct
/// a later trim at a different allocation.
pub(super) fn read(section: &Arc<Section>, start: usize, len: usize) {
    if !trim::collecting() {
        return;
    }
    let Some(tags) = section.texture_tags.get() else {
        return;
    };
    let end = start + len;
    let mut candidates = Vec::new();
    {
        let Ok(tags) = tags.try_lock() else { return };
        for index in start / PAGE..end.div_ceil(PAGE) {
            if let Some(&tag) = tags.get(&index) {
                let base = index * PAGE;
                let pages =
                    tag.pages & whole_pages(start.saturating_sub(base), (end - base).min(PAGE));
                if pages != 0 {
                    candidates.push((index, Streamed { pages, ..tag }));
                }
            }
        }
    }
    for (index, tag) in candidates {
        let owner = Arc::downgrade(section);
        trim::remember(move |query| {
            let Some(section) = owner.upgrade() else {
                return 0;
            };
            let Some(&base) = section.window.get().filter(|&&base| base != 0) else {
                return 0;
            };
            let Some(tags) = section.texture_tags.get() else {
                return 0;
            };
            // A busy writer wins. Hold only for one console page.
            let Ok(mut tags) = tags.try_lock() else {
                return 0;
            };
            let Some(live) = tags.get_mut(&index).filter(|live| live.stamp == tag.stamp) else {
                return 0;
            };
            let mut pages = live.pages & tag.pages;
            live.pages &= !pages;
            if live.pages == 0 {
                tags.remove(&index);
            }
            let mut taken = 0;
            while pages != 0 {
                let first = pages.trailing_zeros();
                let count = (pages >> first).trailing_ones();
                pages &= !((((1u32 << count) - 1) << first) as u16);
                taken += trim::take_range(
                    base + index * PAGE + first as usize * HOST_PAGE,
                    count as usize * HOST_PAGE,
                    query,
                );
            }
            taken
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_only_whole_host_pages() {
        assert_eq!(whole_pages(0, PAGE), u16::MAX);
        assert_eq!(whole_pages(1, 3 * HOST_PAGE - 1), 0b10);
        assert_eq!(whole_pages(1, HOST_PAGE - 1), 0);
        assert_eq!(whole_pages(PAGE - HOST_PAGE, PAGE), 1 << 15);
    }

    #[test]
    fn a_partial_overwrite_invalidates_an_older_upload_snapshot() {
        let section = Section::new(PAGE, 1, None).unwrap();
        streamed(&section, 0, 3 * HOST_PAGE);
        let before = section.texture_tags.get().unwrap().lock().unwrap()[&0];
        invalidate(&section, HOST_PAGE + 1, 1);
        let after = section.texture_tags.get().unwrap().lock().unwrap()[&0];
        assert_ne!(before.stamp, after.stamp);
        assert_eq!(after.pages, 0b101);

        streamed(&section, HOST_PAGE, HOST_PAGE);
        let restreamed = section.texture_tags.get().unwrap().lock().unwrap()[&0];
        assert_eq!(restreamed.pages, 0b111);
        assert_ne!(after.stamp, restreamed.stamp);
    }
}
