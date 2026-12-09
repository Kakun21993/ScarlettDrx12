//! `DARNER_TEX_DISCARD=1` (off by default): title memory that holds only
//! the bytes of a streamed texture whose host copy is on the card and has
//! not changed for a while is given back to Windows, and the texture is
//! neither read nor uploaded again until something says its memory changed.
//! Ported from the port source's `streamed.rs` (`give_up`, the loaded textures' pages
//! handed back with their range left committed), adapted to Darner's
//! texture path: the port source keeps such textures out of title memory from the start
//! (handles, its own pager and texture registry); here they are made from
//! title memory as always, and only given up once they are final.
//!
//! **What is given up.** Whole 4 KiB pages inside a texture's memory whose
//! every byte DirectStorage put there from a file, in pages of the title's
//! physical memory (the runtime keeps the request that wrote each byte:
//! `darner-hle` `xmem::texgive`). Their content goes (`MEM_RESET`, then out
//! of the working set) in every view of them, the title's and our own; the
//! pages stay committed and mapped, so the title's page tables and its
//! reads find memory where they did (unmapping them crashed the title).
//!
//! **When.** At the submission of a list that samples the texture, when its
//! staging buffer was uploaded, has nothing new, was last detiled 128 frames
//! or more ago, and is guarded (view memory). Then the texture is *kept*:
//! [`kept`] answers for every later upload of the same host copy, which
//! records nothing (the card holds the bytes) and lets its staging buffer go.
//!
//! **Back.** A texture stops being kept when its host copy is another one
//! (evicted, parked, demoted, let go as idle, made small or whole), a
//! larger level is asked for, DirectStorage writes its memory ([`written`])
//! or the guards see the title write it. Any read of title memory for a
//! texture that meets given-up pages ([`before_read`], from the staging
//! buffer's refresh, which every reader of a texture's memory goes through)
//! first has them made again: the runtime runs the requests that wrote them
//! again, into the pages ([`Runtime::restore`]).
//!
//! **Only what nothing reads.** A texture is given up only while the
//! guards watch its memory (its range can be tracked) and, for one uploaded
//! once, while its memory still hashes as at its upload: a title that
//! reused the memory for its own data (wrote it with its CPU) keeps it. A
//! write of the title's the guards see while the pages go has them taken
//! back ([`title_wrote`]).
//!
//! **Never over the title's bytes.** Before a read makes given-up pages
//! again, each 64 KiB block of them is asked of the guards: where the title
//! wrote since it was given up, the runtime only takes the reset back and
//! writes nothing (the title owns those bytes now: memory it got back and
//! reused); elsewhere it makes the pages that went, from their requests,
//! and leaves any it finds with other bytes.
//!
//! What is not covered: pages the title's own code reads while the texture
//! is placed and unwritten (the port source found none), a given-up page
//! mapped at a new title address later (the GPU side does not learn of
//! that address), and Wine, whose shared mappings keep their pages.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock, RwLock};

/// Whether textures' title memory is given up (`DARNER_TEX_DISCARD=1`).
pub fn texture_discard_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("DARNER_TEX_DISCARD").is_some_and(|v| v == "1") || crate::ported_mips::ported_card_only_mips_on();
        if on {
            tracing::info!(
                "title memory of final streamed textures is given back to Windows once their host copy holds it (DARNER_TEX_DISCARD=1)"
            );
        }
        on
    })
}

pub(crate) fn on() -> bool {
    texture_discard_on() && RUNTIME.get().is_some()
}

/// Gives up the 4 KiB pages of `[at, at + len)` that can be made again,
/// unless the title writes them meanwhile (seen after the guards' asking
/// given, [`title_wrote`]); pushes the title ranges (in every view) whose
/// content went; returns the bytes given up now.
pub type GiveUp = fn(usize, usize, u64, &mut Vec<(usize, usize)>) -> u64;
/// Makes the given-up pages of `[at, at + len)` again; the bytes made. The
/// flag: nothing of the title's wrote there since (else the pages are
/// only taken back, never written).
pub type Restore = fn(usize, usize, bool) -> u64;

/// Whether the title wrote `[start, end)` after the guards' asking `asked`,
/// or whether that cannot be told (the runtime's check after its resets).
pub fn title_wrote(start: usize, end: usize, asked: u64) -> bool {
    !matches!(crate::watch::writes_since(start, end, true, asked), Some((_, false)))
}

struct Runtime {
    give_up: GiveUp,
    restore: Restore,
}

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// The runtime's two calls (`darner-hle` `xmem::texgive`), told once.
pub fn use_texture_discard(give_up: GiveUp, restore: Restore) {
    let _ = RUNTIME.set(Runtime { give_up, restore });
}

/// A kept texture ([`keep`]).
struct Kept {
    serial: u64,
    first: u32,
    start: usize,
    end: usize,
    /// The guards' asking the last check was made after, and the frame of
    /// that check.
    asked: u64,
    checked: u64,
    /// Not given up yet: waiting for [`take_pending`] ([`pending`]).
    pending: bool,
}

#[derive(Default)]
struct Keeping {
    by_resource: HashMap<usize, Kept>,
    /// `(start, resource)` -> end, for [`written`].
    at: BTreeMap<(usize, usize), usize>,
    longest: usize,
}

impl Keeping {
    fn remove(&mut self, resource: usize) -> bool {
        let Some(k) = self.by_resource.remove(&resource) else {
            return false;
        };
        self.at.remove(&(k.start, resource));
        KEPT_N.store(self.by_resource.len(), Relaxed);
        true
    }
}

static KEEPING: Mutex<Option<Keeping>> = Mutex::new(None);
static KEPT_N: AtomicUsize = AtomicUsize::new(0);

/// Title ranges whose content may be given up: start -> (end, the guards'
/// asking it was found unwritten at) (they may overlap: entries of several
/// textures and views).
#[derive(Default)]
struct Given {
    map: BTreeMap<usize, (usize, u64)>,
    longest: usize,
}

impl Given {
    fn insert(&mut self, start: usize, end: usize, asked: u64) {
        if end <= start {
            return;
        }
        self.longest = self.longest.max(end - start);
        let e = self.map.entry(start).or_insert((end, asked));
        // The earliest asking: a write after any of them counts.
        *e = (e.0.max(end), e.1.min(asked));
        GIVEN_N.store(self.map.len(), Relaxed);
    }

    fn overlapping(&self, start: usize, end: usize) -> Vec<(usize, usize, u64)> {
        let low = start.saturating_sub(self.longest);
        self.map.range(low..end).filter(|&(_, &(e, _))| e > start).map(|(&s, &(e, a))| (s, e, a)).collect()
    }
}

/// The guards' block (`crate::watch::PAGE`): what a title write is told by.
const BLOCK: usize = crate::watch::PAGE;

/// `[start, end)` cut at the guards' blocks into runs that the title wrote
/// since `asked` (or that cannot be told) and runs it did not: (start,
/// end, clean).
fn by_writes(start: usize, end: usize, wrote: impl Fn(usize, usize) -> bool) -> Vec<(usize, usize, bool)> {
    let mut out: Vec<(usize, usize, bool)> = Vec::new();
    let mut at = start;
    while at < end {
        let next = ((at / BLOCK + 1) * BLOCK).min(end);
        let clean = !wrote(at, next);
        match out.last_mut() {
            Some(last) if last.2 == clean && last.1 == at => last.1 = next,
            _ => out.push((at, next, clean)),
        }
        at = next;
    }
    out
}

static GIVEN: RwLock<Option<Given>> = RwLock::new(None);
static GIVEN_N: AtomicUsize = AtomicUsize::new(0);

/// Since the start: textures kept, given-up bytes (as the runtime counted
/// them when given), kept textures let go (host copy another one or a
/// larger level asked for), let go because DirectStorage wrote them, let
/// go because the guards saw the title write them, restores, bytes
/// restored, uploads left out because the texture was kept.
/// Then: blocks made again (no title write since), blocks only taken back
/// (the title wrote there since, or it cannot be told).
pub(crate) static STATS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

/// Whether `resource`'s host copy `serial` from level `first` on holds what
/// its title memory held when it was kept and nothing says that changed:
/// its upload is left out. Called for every upload a list asks for.
pub(crate) fn kept(resource: usize, serial: u64, first: u32) -> bool {
    if KEPT_N.load(Relaxed) == 0 {
        return false;
    }
    let mut keeping = KEEPING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(keeping) = keeping.as_mut() else {
        return false;
    };
    let Some(k) = keeping.by_resource.get_mut(&resource) else {
        return false;
    };
    if k.pending {
        return false;
    }
    if k.serial != serial || first < k.first {
        keeping.remove(resource);
        STATS[2].fetch_add(1, Relaxed);
        return false;
    }
    // The title's own writes: asked of the guards once a frame.
    let frame = crate::frame::current();
    if k.checked != frame {
        k.checked = frame;
        if let Some((now, changed)) = crate::watch::writes_since(k.start, k.end, true, k.asked) {
            k.asked = now;
            if changed {
                keeping.remove(resource);
                STATS[4].fetch_add(1, Relaxed);
                return false;
            }
        }
    }
    STATS[7].fetch_add(1, Relaxed);
    true
}

/// `resource`'s host copy `serial` (from level `first`) holds what its
/// title memory `[start, end)` held at the guards' asking `asked`, and that
/// memory was given up ([`give_up`]).
pub(crate) fn keep(resource: usize, serial: u64, first: u32, start: usize, end: usize, asked: u64) {
    let mut keeping = KEEPING.lock().unwrap_or_else(|e| e.into_inner());
    let keeping = keeping.get_or_insert_with(Keeping::default);
    keeping.remove(resource);
    keeping.by_resource.insert(resource, Kept { serial, first, start, end, asked, checked: crate::frame::current(), pending: false });
    keeping.at.insert((start, resource), end);
    keeping.longest = keeping.longest.max(end - start);
    KEPT_N.store(keeping.by_resource.len(), Relaxed);
    let n = STATS[0].fetch_add(1, Relaxed) + 1;
    if n == 1 || n.is_power_of_two() || n.is_multiple_of(5000) {
        tracing::info!(
            kept = n,
            kept_now = keeping.by_resource.len(),
            given_mb = STATS[1].load(Relaxed) >> 20,
            let_go = STATS[2].load(Relaxed),
            streamed_over = STATS[3].load(Relaxed),
            title_wrote = STATS[4].load(Relaxed),
            restores = STATS[5].load(Relaxed),
            restored_mb = STATS[6].load(Relaxed) >> 20,
            uploads_left_out = STATS[7].load(Relaxed),
            blocks_made_again = STATS[8].load(Relaxed),
            blocks_title_wrote = STATS[9].load(Relaxed),
            "textures kept on the card with their title memory given up (DARNER_TEX_DISCARD)"
        );
    }
}

/// `resource`'s host copy `serial` was just uploaded once from title memory
/// `[start, end)` (a texture picked by index, whose staging buffer goes with
/// that upload): it may be given up later ([`take_pending`]) if nothing
/// writes that memory meanwhile ([`written`]) and the title keeps it.
pub(crate) fn pending(resource: usize, serial: u64, start: usize, end: usize) {
    let mut keeping = KEEPING.lock().unwrap_or_else(|e| e.into_inner());
    let keeping = keeping.get_or_insert_with(Keeping::default);
    keeping.remove(resource);
    keeping
        .by_resource
        .insert(resource, Kept { serial, first: 0, start, end, asked: 0, checked: 0, pending: true });
    keeping.at.insert((start, resource), end);
    keeping.longest = keeping.longest.max(end - start);
    KEPT_N.store(keeping.by_resource.len(), Relaxed);
}

/// Whether `resource`'s upload [`pending`] of host copy `serial` still
/// stands (nothing wrote its memory, the title did not release it, no other
/// copy or upload came since); it is taken out either way.
pub(crate) fn take_pending(resource: usize, serial: u64) -> bool {
    let mut keeping = KEEPING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(keeping) = keeping.as_mut() else { return false };
    let stands = keeping.by_resource.get(&resource).is_some_and(|k| k.pending && k.serial == serial);
    if stands {
        keeping.remove(resource);
    }
    stands
}

/// `DARNER_PORTED_CARD_ONLY_MIPS`: whether `resource`'s host copy `serial`
/// is kept now (its memory given up, nothing since says it changed, the
/// guards see no write of the title's since the last check); read only.
pub(crate) fn kept_now(resource: usize, serial: u64) -> bool {
    if KEPT_N.load(Relaxed) == 0 {
        return false;
    }
    let (start, end, asked) = {
        let keeping = KEEPING.lock().unwrap_or_else(|e| e.into_inner());
        match keeping.as_ref().and_then(|k| k.by_resource.get(&resource)) {
            Some(k) if !k.pending && k.serial == serial => (k.start, k.end, k.asked),
            _ => return false,
        }
    };
    !matches!(crate::watch::writes_since(start, end, true, asked), Some((_, true)))
}

/// The title released `resource`.
pub(crate) fn forget(resource: usize) {
    if KEPT_N.load(Relaxed) == 0 {
        return;
    }
    if let Some(keeping) = KEEPING.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        keeping.remove(resource);
    }
}

/// DirectStorage (or another writer the runtime tells of) wrote
/// `[at, at + len)`: kept textures there are read again.
pub(crate) fn written(at: usize, len: usize) {
    if KEPT_N.load(Relaxed) == 0 || len == 0 {
        return;
    }
    let end = at.saturating_add(len);
    let mut keeping = KEEPING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(keeping) = keeping.as_mut() else {
        return;
    };
    let low = at.saturating_sub(keeping.longest);
    let hit: Vec<usize> =
        keeping.at.range((low, 0)..(end, 0)).filter(|&(_, &e)| e > at).map(|(&(_, r), _)| r).collect();
    for resource in hit {
        if keeping.remove(resource) {
            STATS[3].fetch_add(1, Relaxed);
        }
    }
}

/// Gives up the title memory `[start, start + len)` of a texture
/// ([`Runtime::give_up`]); the bytes given up now, `None` if none were.
/// The range is noted as given before the runtime is asked, so a reader
/// that comes in between makes it again rather than read what went.
/// `asked`: the guards' asking the texture's memory was found unwritten at
/// (a write after it, seen while the pages go, has them taken back).
pub(crate) fn give_up(start: usize, len: usize, asked: u64) -> Option<u64> {
    let runtime = RUNTIME.get()?;
    let end = start.checked_add(len)?;
    GIVEN.write().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Given::default).insert(start, end, asked);
    let mut views = Vec::new();
    let given = (runtime.give_up)(start, len, asked, &mut views);
    let mut g = GIVEN.write().unwrap_or_else(|e| e.into_inner());
    let g = g.get_or_insert_with(Given::default);
    for (at, n) in views {
        g.insert(at, at.saturating_add(n), asked);
    }
    STATS[1].fetch_add(given, Relaxed);
    // (Nothing new given: the range stays noted, harmless; its next read
    // asks the runtime, which finds nothing to make, and forgets it.)
    (given != 0).then_some(given)
}

/// Before title memory `[start, start + len)` is read for a texture: what
/// of it was given up is made again first.
pub(crate) fn before_read(start: usize, len: usize) {
    if GIVEN_N.load(Relaxed) == 0 || len == 0 {
        return;
    }
    let Some(runtime) = RUNTIME.get() else { return };
    let end = start.saturating_add(len);
    let hit = GIVEN
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|g| g.overlapping(start, end))
        .unwrap_or_default();
    if hit.is_empty() {
        return;
    }
    // Block by block: never the file's bytes over what the title wrote.
    let mut made = 0u64;
    for &(s, e, asked) in &hit {
        for (a, b, clean) in by_writes(s, e, |a, b| title_wrote(a, b, asked)) {
            made += (runtime.restore)(a, b - a, clean);
            STATS[if clean { 8 } else { 9 }].fetch_add(b.div_ceil(BLOCK) as u64 - (a / BLOCK) as u64, Relaxed);
        }
    }
    if made != 0 {
        STATS[5].fetch_add(1, Relaxed);
        STATS[6].fetch_add(made, Relaxed);
    }
    let mut g = GIVEN.write().unwrap_or_else(|e| e.into_inner());
    if let Some(g) = g.as_mut() {
        for (s, e, _) in hit {
            if g.map.get(&s).is_some_and(|&(end, _)| end == e) {
                g.map.remove(&s);
            }
        }
        GIVEN_N.store(g.map.len(), Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::{BLOCK, Given, by_writes};

    #[test]
    fn given_ranges_overlap_by_their_longest() {
        let mut g = Given::default();
        g.insert(0x1000, 0x9000, 5);
        g.insert(0x20000, 0x21000, 5);
        assert_eq!(g.overlapping(0x8000, 0x8001), vec![(0x1000, 0x9000, 5)]);
        assert!(g.overlapping(0x9000, 0x20000).is_empty());
        assert_eq!(g.overlapping(0x0, 0x30000).len(), 2);
        // The same start again: the longer end and the earlier asking stay.
        g.insert(0x1000, 0x2000, 3);
        assert_eq!(g.overlapping(0x8000, 0x8001), vec![(0x1000, 0x9000, 3)]);
    }

    #[test]
    fn restores_split_where_the_title_wrote() {
        // Four blocks from half into the first; the title wrote the third.
        let start = BLOCK / 2;
        let end = 4 * BLOCK;
        let wrote = |a: usize, _b: usize| a / BLOCK == 2;
        assert_eq!(
            by_writes(start, end, wrote),
            vec![(start, 2 * BLOCK, true), (2 * BLOCK, 3 * BLOCK, false), (3 * BLOCK, end, true)]
        );
        // Nothing written: one run.
        assert_eq!(by_writes(start, end, |_, _| false), vec![(start, end, true)]);
        assert!(by_writes(end, end, |_, _| true).is_empty());
    }
}

/// Why textures were or were not given up (`DARNER_TEX_DISCARD`), counted
/// per check and logged every 5 s while counting: which check stops them.
pub(crate) static GATES: [AtomicU64; 20] = [const { AtomicU64::new(0) }; 20];
const GATE_NAMES: [&str; 20] = [
    "skip_path", "may:on_demand", "may:once", "may:exact", "may:never_detiled", "may:too_recent",
    "once_path", "entered", "given_or_not_uploaded_or_dirty", "not_mine", "no_hash", "not_asked_or_dirty",
    "not_committed", "written_since", "runtime_gave_0", "given", "pending_dropped", "may:ok", "unguarded",
    "content_changed",
];
static GATES_LOGGED: AtomicU64 = AtomicU64::new(0);

/// Counts check `i` and logs the counts at most every 5 s.
pub(crate) fn gate(i: usize) {
    GATES[i].fetch_add(1, Relaxed);
    let now = crate::host::now_ms();
    let last = GATES_LOGGED.load(Relaxed);
    if now >= last + 5000 && GATES_LOGGED.compare_exchange(last, now, Relaxed, Relaxed).is_ok() {
        let s: Vec<String> = GATES
            .iter()
            .zip(GATE_NAMES)
            .filter(|(g, n)| !n.is_empty() && g.load(Relaxed) != 0)
            .map(|(g, n)| format!("{n}={}", g.load(Relaxed)))
            .collect();
        tracing::info!(gates = %s.join(" "), given_kb = STATS[1].load(Relaxed) >> 10, "texture discard checks (DARNER_TEX_DISCARD)");
    }
}

#[cfg(test)]
mod tests {
    use super::Given;

    #[test]
    fn given_ranges_overlap_by_their_longest() {
        let mut g = Given::default();
        g.insert(0x1000, 0x9000);
        g.insert(0x20000, 0x21000);
        assert_eq!(g.overlapping(0x8000, 0x8001), vec![(0x1000, 0x9000)]);
        assert!(g.overlapping(0x9000, 0x20000).is_empty());
        assert_eq!(g.overlapping(0x0, 0x30000).len(), 2);
        g.insert(0x1000, 0x2000);
        assert_eq!(g.overlapping(0x8000, 0x8001), vec![(0x1000, 0x9000)]);
    }
}
