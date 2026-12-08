//! The stream arena's commits and decommits told as the title's pager's mappings are
//! (`DARNER_ARENA_FIX=1`, off by default).
//!
//! **What differs without it.** With the title's own pager, streamed memory comes and goes by
//! page mappings, and the runtime tells the layer of each one: `crate::watch`
//! `title_memory_unmapping` before an unmap, `title_memory_remapped` after a map. An unmap's
//! notices reach the texture pass (`crate::descriptor::host::remapped`: the slots that show placed
//! textures there are made again), the views the runtime told of (`crate::inplace::views_gone`,
//! `crate::titleviews::views_gone`), the host-written placed views (`crate::texture::remapped`,
//! always), the card's own bytes there (`crate::texback`, `crate::readwatch`) and the ray tracing's
//! tables keyed by addresses there (`crate::hwrt::title_memory_freed`: decoded index buffers,
//! checked index ranges, structures). With an arena in the pager's place (Darner's own,
//! `darner_hle` `pager`, or the ported one, `crate::pager`) the same memory goes by a commit and
//! a decommit, which tell only `title_memory_allocated` and `title_memory_freed` (the ported one
//! not even those without `DARNER_PORTED_CORE_PAGER_TELL=1`): none of the above hears that a
//! range was given back and handed out again to another resource. A slot that showed a placed
//! texture at an arena address goes on showing the old host view of it, and the tables keyed
//! there answer for the next owner of the address.
//!
//! **With it.** A decommit is told as an unmap is ([`decommitting`], before the pages go), and a
//! commit as a map ([`committed`], after they come); where the caller does not tell
//! `title_memory_allocated` / `title_memory_freed` itself, those too. The mapping lock
//! (`title_memory_remapping`) is not taken: the arena's callers hold the title's pager lock and
//! their own, and nothing here may wait for readers that could need either.
//!
//! **Counted.** Once a second while the arena gives memory back (every build, the switch on or
//! off): decommits and their bytes, how many of them met the span of memory placed texture views
//! were made over (the precondition of a slot left showing a texture whose memory went), and,
//! since the last line, ranges the texture pass was told of that met that span and slots it made
//! due by them (`crate::descriptor::host::STALE`).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Whether the arena's commits and decommits are told as mappings (`DARNER_ARENA_FIX=1`).
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("DARNER_ARENA_FIX").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "stream arena: commits are told as mappings and decommits as unmappings, to the texture pass, the \
                 views, the card's bytes and the ray tracing's tables (DARNER_ARENA_FIX=1)"
            );
        }
        on
    })
}

const COMMITS: usize = 0;
const DECOMMITS: usize = 1;
const DECOMMIT_BYTES: usize = 2;
/// Decommits whose range met the span placed texture views were made over.
const DECOMMITS_PLACED: usize = 3;
const COUNTS: usize = 4;

static COUNT: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];
/// When the last line was said (ms since the process's first count), and the texture pass's
/// counts then.
static LAST_MS: AtomicU64 = AtomicU64::new(0);
static LAST_STALE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn now_ms() -> u64 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64 + 1
}

/// The arena committed `[at, at + len)` for a hand-out; `told`: the caller told
/// `title_memory_allocated` already.
pub fn committed(at: usize, len: usize, told: bool) {
    COUNT[COMMITS].fetch_add(1, Relaxed);
    if on() && len != 0 {
        if !told {
            crate::title_memory_allocated(at, len);
        }
        // As the runtime tells a page mapping: placed textures there may have arrived.
        crate::title_memory_remapped(at, len);
    }
    line();
}

/// The arena is about to decommit `[at, at + len)`, given back; `told`: the caller tells
/// `title_memory_freed` itself (after this).
pub fn decommitting(at: usize, len: usize, told: bool) {
    COUNT[DECOMMITS].fetch_add(1, Relaxed);
    COUNT[DECOMMIT_BYTES].fetch_add(len as u64, Relaxed);
    if crate::descriptor::host::meets_placed_span(at, len) {
        COUNT[DECOMMITS_PLACED].fetch_add(1, Relaxed);
    }
    if on() && len != 0 {
        // As the runtime tells a page unmapping, before the pages go.
        crate::title_memory_unmapping(at, len);
        if !told {
            crate::title_memory_freed(at, len);
        }
    }
    line();
}

/// The counts' line, at most once a second, from the thread that made the last count.
fn line() {
    let now = now_ms();
    let last = LAST_MS.load(Relaxed);
    if now < last + 1000 || LAST_MS.compare_exchange(last, now, Relaxed, Relaxed).is_err() {
        return;
    }
    let c: [u64; COUNTS] = std::array::from_fn(|i| COUNT[i].swap(0, Relaxed));
    let stale = [1, 3].map(|i| crate::descriptor::host::STALE[i].load(Relaxed));
    let since = [0, 1].map(|i| stale[i].saturating_sub(LAST_STALE[i].swap(stale[i], Relaxed)));
    if c[DECOMMITS] == 0 && c[COMMITS] == 0 {
        return;
    }
    tracing::info!(
        "stream arena told (DARNER_ARENA_FIX={}): {} commits, {} decommits ({} MB), of them {} met the span placed \
         texture views were made over; since the last line the texture pass was told of {} such ranges and made {} \
         slots due by remapped or written ranges",
        u8::from(on()),
        c[COMMITS],
        c[DECOMMITS],
        c[DECOMMIT_BYTES] >> 20,
        c[DECOMMITS_PLACED],
        since[0],
        since[1],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With the switch off (as in tests) a commit and a decommit are only counted, and a range
    /// no placed view was made over is not counted as meeting that span.
    #[test]
    fn off_only_counts() {
        assert!(!on());
        let before = [COMMITS, DECOMMITS, DECOMMIT_BYTES, DECOMMITS_PLACED].map(|i| COUNT[i].load(Relaxed));
        committed(0x7000_0000, 0x1_0000, true);
        decommitting(0x7000_0000, 0x2_0000, true);
        let after = [COMMITS, DECOMMITS, DECOMMIT_BYTES, DECOMMITS_PLACED].map(|i| COUNT[i].load(Relaxed));
        // (The line, which takes the counts, waits a second from the first count.)
        assert!(after[0] > before[0] && after[1] > before[1]);
        assert!(after[2] >= before[2] + 0x2_0000);
        assert_eq!(after[3], before[3]);
        assert!(!crate::descriptor::host::meets_placed_span(0x7000_0000, 0x2_0000));
    }
}
