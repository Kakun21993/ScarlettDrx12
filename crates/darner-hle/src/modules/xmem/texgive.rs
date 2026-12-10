//! `DARNER_TEX_DISCARD=1`: the runtime's half of giving up title textures'
//! memory (`darner_gpu` `texdiscard`). Ported from the port source's `streamed.rs`
//! (`give_up`); the port source knows a page holds only loaded textures' bytes from its
//! own texture registry, here it is known from what wrote it.
//!
//! **The book.** For every physical page (a section's 64 KiB slice), which
//! of its bytes DirectStorage last put there from a file, and by which
//! request ([`written`]; a later write over them takes them from the
//! earlier one, a write that cannot be run again takes them from all).
//!
//! **Given up** ([`give_up`]): a 4 KiB page inside the asked range whose
//! every byte a kept request made. Its content goes in every view of its
//! slice, the title's and the section's own window (`MEM_RESET`, then out
//! of the working set: a clean page is free memory at once); the views and
//! the commit stay, so every address reads as before (old bytes or zeros).
//! Done with the views held still ([`super::PHYSICAL`]).
//!
//! A page is reset in all its views or in none (a view refusing after
//! others took it had the page go with no one knowing: its reset is taken
//! back, `MEM_RESET_UNDO`), and a write of the title's that raced the
//! resets has them all taken back.
//!
//! **Made again** ([`restore`]): a reset is taken back first where it still
//! can be (the page never went). Where the guards saw the title write there
//! since, nothing is written over its bytes. Otherwise the requests that
//! made a given-up page are run again into buffers of ours and the page is
//! compared with their bytes: zeros (it went) are made again through the
//! section's window, other bytes (a writer the guards did not see) are
//! left. Then it is no longer given up. A page a request no longer owns all
//! of keeps what it holds there.
//!
//! Counted in 4 KiB pages, given, refused by reason, made again by what was
//! found ([`why`]'s second line).
//!
//! The book of a slice goes when the title frees it ([`freed`]).

use darner_core::FastHashMap as HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Once};

use super::{PAGE, Physical, SHOWN, Slice, View, page_table, physical};
use crate::modules::dstorage::Replay;

/// The host's page: what is given up and made again at once.
const SUB: usize = 4096;
const SUBS: usize = PAGE / SUB;

/// Whether the switch is on (asked of the GPU side, which reads it).
pub(crate) fn on() -> bool {
    darner_gpu::texture_discard_on()
}

/// Tells the GPU side of [`give_up`] and [`restore`], once, if on.
pub(crate) fn register() {
    static ONCE: Once = Once::new();
    if on() {
        ONCE.call_once(|| darner_gpu::use_texture_discard(give_up, restore));
    }
}

/// A slice: its section (by address) and index.
type Key = (usize, usize);

fn key(slice: &Slice) -> Key {
    (Arc::as_ptr(&slice.section) as usize, slice.index)
}

/// Bytes `[lo, hi)` of a page are bytes `from..` of what `replay` makes.
#[derive(Clone)]
struct Span<R = Arc<Replay>> {
    replay: R,
    from: usize,
    lo: usize,
    hi: usize,
}

#[derive(Default)]
struct Book {
    spans: HashMap<Key, Vec<Span>>,
    /// The 4 KiB pages given up, a bit each.
    given: HashMap<Key, u16>,
}

static BOOK: LazyLock<Mutex<Book>> = LazyLock::new(Default::default);

fn book() -> MutexGuard<'static, Book> {
    BOOK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bytes given up now, given up since the start, made again since the
/// start, given up and found with no request to make them (left as they
/// are), refused by the host (`MEM_RESET` failed), and the last
/// multiple of 256 MiB given up that was logged.
static COUNTS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// Takes bytes `[lo, hi)` from every span of a page.
fn trim<R: Clone>(spans: &mut Vec<Span<R>>, lo: usize, hi: usize) {
    if !spans.iter().any(|s| s.lo < hi && lo < s.hi) {
        return;
    }
    let mut out = Vec::with_capacity(spans.len() + 1);
    for s in spans.drain(..) {
        if s.hi <= lo || s.lo >= hi {
            out.push(s);
            continue;
        }
        if s.lo < lo {
            out.push(Span { replay: s.replay.clone(), from: s.from, lo: s.lo, hi: lo });
        }
        if s.hi > hi {
            out.push(Span { replay: s.replay.clone(), from: s.from + (hi - s.lo), lo: hi, hi: s.hi });
        }
    }
    *spans = out;
}

/// Whether the spans hold every byte of `[lo, hi)`.
fn covered<R>(spans: &[Span<R>], lo: usize, hi: usize) -> bool {
    let mut at = lo;
    while at < hi {
        let Some(next) = spans.iter().filter(|s| s.lo <= at && at < s.hi).map(|s| s.hi).max() else {
            return false;
        };
        at = next;
    }
    true
}

/// DirectStorage wrote bytes `[offset, offset + len)` of `pages` (64 KiB
/// page numbers, `offset` into the first): from now on they are
/// `replay`'s, or no request's (`None`: one that cannot be run again, or a
/// write that failed).
pub(crate) fn written(pages: &[usize], offset: usize, len: usize, replay: Option<Replay>) {
    if !on() || len == 0 {
        return;
    }
    let Some(end) = offset.checked_add(len) else { return };
    let first = offset / PAGE;
    let Some(numbers) = pages.get(first..end.div_ceil(PAGE)) else { return };
    let keys: Vec<Option<Key>> = {
        let table = page_table();
        numbers.iter().map(|n| table.pages.get(n).map(key)).collect()
    };
    why(if replay.is_some() { 4 } else { 5 });
    let replay = replay.filter(|r| r.len() >= len).map(Arc::new);
    let mut book = book();
    for (i, k) in keys.into_iter().enumerate() {
        let Some(k) = k else {
            why(6);
            continue;
        };
        why(7);
        let page_start = (first + i) * PAGE;
        let lo = offset.max(page_start) - page_start;
        let hi = end.min(page_start + PAGE) - page_start;
        let spans = book.spans.entry(k).or_default();
        trim(spans, lo, hi);
        if let Some(replay) = &replay {
            spans.push(Span { replay: replay.clone(), from: page_start + lo - offset, lo, hi });
        }
        if spans.is_empty() {
            book.spans.remove(&k);
        }
    }
}

/// The title freed these slices: what is known of them goes.
pub(super) fn freed(slices: &[Slice]) {
    if !on() || slices.is_empty() {
        return;
    }
    let mut book = book();
    for slice in slices {
        let k = key(slice);
        book.spans.remove(&k);
        if let Some(bits) = book.given.remove(&k) {
            COUNTS[0].fetch_sub(u64::from(bits.count_ones()) * SUB as u64, Relaxed);
        }
    }
}

/// The pieces of title memory `[at, end)` that views show: the address
/// each starts at, its slice, and its bytes `[lo, hi)` in that slice.
fn pieces(physical: &Physical, at: usize, end: usize) -> Vec<(usize, Slice, usize, usize)> {
    let mut out = Vec::new();
    let mut p = at;
    while p < end {
        let view = physical.views.range(..=p).next_back().filter(|&(&base, &(len, _))| base + len > p);
        let Some((&base, (len, slice))) = view else {
            match physical.views.range(p + 1..end).next() {
                Some((&next, _)) => {
                    p = next;
                    continue;
                }
                None => break,
            }
        };
        let page = (p - base) / PAGE;
        let page_base = base + page * PAGE;
        let lo = p - page_base;
        let hi = end.min(base + len).min(page_base + PAGE) - page_base;
        out.push((p, Slice { section: slice.section.clone(), index: slice.index + page }, lo, hi));
        p = page_base + hi;
    }
    out
}

/// The bits of the 4 KiB pages wholly inside `[lo, hi)` of a page, and of
/// those that meet it.
fn inside(lo: usize, hi: usize) -> u16 {
    (lo.div_ceil(SUB)..hi / SUB).fold(0, |bits, i| bits | 1 << i)
}

fn meeting(lo: usize, hi: usize) -> u16 {
    (lo / SUB..hi.div_ceil(SUB).min(SUBS)).fold(0, |bits, i| bits | 1 << i)
}

/// Runs of set bits: (first, count).
fn runs(bits: u16) -> impl Iterator<Item = (usize, usize)> {
    let mut i = 0;
    std::iter::from_fn(move || {
        while i < SUBS && bits & 1 << i == 0 {
            i += 1;
        }
        if i >= SUBS {
            return None;
        }
        let first = i;
        while i < SUBS && bits & 1 << i != 0 {
            i += 1;
        }
        Some((first, i - first))
    })
}

/// Gives the content of `[at, at + n)` (a view's pages) back to the host;
/// the host's error if it refused.
fn reset(at: usize, n: usize) -> Result<(), u32> {
    use darner_gpu::memcalls::sys::{MEM_RESET, PAGE_NOACCESS, VirtualAlloc};
    // SAFETY: committed pages of a view of a section of ours, which stay
    // mapped (the views are held still); their bytes become undefined, the
    // protection is ignored for a reset.
    if unsafe { VirtualAlloc(at as *const _, n, MEM_RESET, PAGE_NOACCESS) }.is_null() {
        // SAFETY: reads the calling thread's last error.
        return Err(unsafe { windows_sys::Win32::Foundation::GetLastError() });
    }
    Ok(())
}

/// Takes back a reset of the 4 KiB page at `at` (any view of it: the reset
/// is the physical page's). `true`: its bytes are as they were. `false`:
/// the host has no reset of it to take back, because it was written since
/// (its bytes are the writer's) or because it went (zeros): which of the
/// two is told by its bytes ([`restore`]).
fn undo(at: usize) -> bool {
    use darner_gpu::memcalls::sys::{MEM_RESET_UNDO, PAGE_NOACCESS, VirtualAlloc};
    // SAFETY: a committed page of a held view of a section of ours.
    !unsafe { VirtualAlloc(at as *const _, SUB, MEM_RESET_UNDO, PAGE_NOACCESS) }.is_null()
}

/// Takes `[at, at + n)` out of the working set (a clean page is free memory
/// at once, a dirty one goes to the page file).
fn trim_out(at: usize, n: usize) {
    // SAFETY: committed pages of a view of ours; unlocking pages that are
    // not locked only takes them out of the working set.
    unsafe { darner_gpu::memcalls::sys::VirtualUnlock(at as *const _, n) };
}

/// Whether `[at, at + n)` is committed memory of one mapped view: what a
/// reset of every view of a page needs, asked before any of them is reset,
/// so that a page is never reset in some views and refused in others.
fn mapped_committed(at: usize, n: usize) -> bool {
    use darner_gpu::memcalls::sys::{MEM_COMMIT, MEM_MAPPED, MEMORY_BASIC_INFORMATION, VirtualQuery};
    // SAFETY: plain data.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: queries our own address space into `info`.
    if unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
        return false;
    }
    info.State == MEM_COMMIT && info.Type == MEM_MAPPED && info.BaseAddress as usize + info.RegionSize >= at + n
}

/// Gives up the 4 KiB pages of title memory `[at, at + len)` that requests
/// in the book can make again; pushes onto `views` every title range whose
/// content went (in each view of those slices); returns the bytes newly
/// given up (and those only trimmed, which the GPU side counts alike).
///
/// A page is reset in every view of it or in none: the views are asked
/// first ([`mapped_committed`]), and a reset one view refuses after others
/// took it is taken back ([`undo`]); a page whose reset cannot be taken
/// back is given up as the others are (its bytes are made again when read).
/// `asked`: the guards' asking the GPU side found the texture unwritten at;
/// a write of the title's seen after the resets (it raced them) has every
/// page of this call taken back, nothing given up.
pub(crate) fn give_up(at: usize, len: usize, asked: u64, views: &mut Vec<(usize, usize)>) -> u64 {
    if !on() {
        return 0;
    }
    let Some(end) = at.checked_add(len) else { return 0 };
    let (a, b) = (at.next_multiple_of(SUB), end / SUB * SUB);
    if a >= b {
        return 0;
    }
    let held = physical();
    let pieces = pieces(&held, a, b);
    if pieces.is_empty() {
        why(0);
        return 0;
    }
    let shown = SHOWN.read().unwrap_or_else(|e| e.into_inner());
    let mut book = book();
    let (mut given, mut refused, mut trimmed) = (0u64, 0u64, 0u64);
    // Pages reset now: their slice, bits, and an address of each run (the
    // first view that took it), to take back if the title raced the resets.
    let mut fresh_runs: Vec<(Key, u16, usize)> = Vec::new();
    // Every view's pages, taken out of the working set once all is done.
    let mut to_trim: Vec<(usize, usize)> = Vec::new();
    for (_, slice, lo, hi) in &pieces {
        let k = key(slice);
        let Some(spans) = book.spans.get(&k) else {
            why(1);
            continue;
        };
        let bits = (0..SUBS)
            .filter(|&i| inside(*lo, *hi) & 1 << i != 0 && covered(spans, i * SUB, (i + 1) * SUB))
            .fold(0u16, |bits, i| bits | 1 << i);
        if bits == 0 {
            why(2);
            continue;
        }
        why(3);
        let title: Vec<usize> = shown.at(slice).into_iter().map(|(v, _)| v).collect();
        let window = slice.section.window.get().copied().filter(|&w| w != 0).map(|w| w + slice.index * PAGE);
        let mut done = 0u16;
        for (first, n) in runs(bits) {
            let (off, bytes) = (first * SUB, n * SUB);
            let mask = (((1u32 << n) - 1) << first) as u16;
            let all: Vec<(usize, bool)> =
                title.iter().map(|&v| (v + off, true)).chain(window.map(|w| (w + off, false))).collect();
            to_trim.extend(all.iter().map(|&(v, _)| (v, bytes)));
            // Every view, or the page stays in memory through the others.
            if !all.iter().all(|&(v, _)| mapped_committed(v, bytes)) {
                reason(R_NOT_MAPPED, bytes as u64);
                refused += bytes as u64;
                trimmed += bytes as u64;
                continue;
            }
            let mut took: Option<usize> = None;
            let mut failed = false;
            for &(v, is_title) in &all {
                match reset(v, bytes) {
                    Ok(()) => {
                        took.get_or_insert(v);
                    }
                    Err(code) => {
                        failed = true;
                        refusal(is_title, code, bytes as u64);
                    }
                }
            }
            if !failed {
                done |= mask;
                fresh_runs.push((k, mask & !book.given.get(&k).copied().unwrap_or(0), title.first().copied().or(window).unwrap_or(0)));
                views.extend(title.iter().map(|&v| (v + off, bytes)));
                continue;
            }
            // Refused in some view after others took it: the page is one
            // page in all of them, and would go with no one knowing.
            // Taken back page by page; a page whose reset cannot be taken
            // back is given up with the others (made again when read).
            let mut lost = 0u16;
            if let Some(v) = took {
                for i in 0..n {
                    if !undo(v + i * SUB) {
                        lost |= 1 << (first + i);
                    }
                }
            }
            let kept = n as u64 - u64::from(lost.count_ones());
            reason(R_PARTIAL_UNDONE, kept * SUB as u64);
            reason(R_PARTIAL_GIVEN, u64::from(lost.count_ones()) * SUB as u64);
            if lost != 0 {
                done |= lost;
                views.extend(title.iter().map(|&v| (v + off, bytes)));
            }
            refused += kept * SUB as u64;
            trimmed += kept * SUB as u64;
        }
        let had = book.given.entry(k).or_default();
        let fresh = done & !*had;
        *had |= done;
        given += u64::from(fresh.count_ones()) * SUB as u64;
    }
    drop(book);
    drop(shown);
    drop(held);
    // A write of the title's that came while the pages were reset: the
    // resets are taken back (its bytes stay), nothing is given up.
    if given != 0 && darner_gpu::texture_discard_title_wrote(at, end, asked) {
        let mut book = self::book();
        for (k, fresh, base) in fresh_runs {
            if let Some(had) = book.given.get_mut(&k) {
                if base != 0 {
                    for (first, n) in runs(fresh) {
                        for i in first..first + n {
                            undo(base + i * SUB);
                        }
                    }
                }
                *had &= !fresh;
                if *had == 0 {
                    book.given.remove(&k);
                }
            }
        }
        drop(book);
        reason(R_RACED, given);
        views.clear();
        return 0;
    }
    for (v, n) in to_trim {
        trim_out(v, n);
    }
    reason(R_GIVEN, given);
    COUNTS[6].fetch_add(trimmed, Relaxed);
    let now = COUNTS[0].fetch_add(given, Relaxed) + given;
    let total = COUNTS[1].fetch_add(given, Relaxed) + given;
    COUNTS[4].fetch_add(refused, Relaxed);
    let step = total >> 28;
    if step > COUNTS[5].load(Relaxed) {
        COUNTS[5].store(step, Relaxed);
        tracing::info!(
            now_mb = now >> 20,
            since_start_mb = total >> 20,
            made_again_mb = COUNTS[2].load(Relaxed) >> 20,
            left_without_source_kb = COUNTS[3].load(Relaxed) >> 10,
            refused_mb = COUNTS[4].load(Relaxed) >> 20,
            "streamed texture pages given back to Windows (DARNER_TEX_DISCARD)"
        );
    }
    // Trimmed pages count as given to the GPU side: the texture is kept and
    // its staging copy let go (their bytes stay, a read makes nothing).
    given + trimmed
}

/// What a given-up page holds now, against what its requests make.
#[derive(Debug, PartialEq, Eq)]
enum Found {
    /// Its bytes: nothing to make.
    Same,
    /// Zeros where the file has bytes: it went, made again.
    Gone,
    /// Other bytes: someone wrote it since (the title, through a view the
    /// guards did not see), left as it is.
    Written,
}

fn found(now: &[u8], made: &[u8]) -> Found {
    if now == made {
        Found::Same
    } else if now.iter().all(|&b| b == 0) {
        Found::Gone
    } else {
        Found::Written
    }
}

/// Makes the given-up 4 KiB pages that meet title memory `[at, at + len)`
/// again; returns the bytes made (or found as they were).
///
/// `copy`: the guards saw no write of the title's there since the pages
/// were given up. Then a page whose reset is taken back ([`undo`]) holds its
/// bytes; one that is not is compared with its requests' bytes: zeros are
/// made again, other bytes (a writer the guards did not see) are left. Not
/// `copy`: the title wrote there (or that is not known): the resets are
/// taken back where they can be and nothing is written over the title's
/// bytes; the pages are given up no longer either way.
pub(crate) fn restore(at: usize, len: usize, copy: bool) -> u64 {
    if !on() || len == 0 {
        return 0;
    }
    let Some(end) = at.checked_add(len) else { return 0 };
    // The slices and pages, with the views held still while they are
    // found; the resets taken back where they still can be.
    let mut intact = 0u64;
    let wanted: Vec<(Slice, u16)> = {
        let held = physical();
        let pieces = pieces(&held, at / SUB * SUB, end.next_multiple_of(SUB));
        let shown = SHOWN.read().unwrap_or_else(|e| e.into_inner());
        let mut book = book();
        let mut wanted = Vec::new();
        for (_, slice, lo, hi) in pieces {
            let k = key(&slice);
            let bits = book.given.get(&k).copied().unwrap_or(0) & meeting(lo, hi);
            if bits == 0 {
                continue;
            }
            let addresses: Vec<usize> = shown
                .at(&slice)
                .into_iter()
                .map(|(v, _)| v)
                .chain(slice.section.window.get().copied().filter(|&w| w != 0).map(|w| w + slice.index * PAGE))
                .collect();
            let mut back = 0u16;
            for (first, n) in runs(bits) {
                for i in first..first + n {
                    if addresses.iter().any(|&v| undo(v + i * SUB)) {
                        back |= 1 << i;
                    }
                }
            }
            let rest = bits & !back;
            let gone = if copy { back } else { bits };
            if let Some(had) = book.given.get_mut(&k) {
                *had &= !gone;
                if *had == 0 {
                    book.given.remove(&k);
                }
            }
            let back_bytes = u64::from(back.count_ones()) * SUB as u64;
            intact += back_bytes;
            reason(R_INTACT, back_bytes);
            COUNTS[0].fetch_sub(u64::from(gone.count_ones()) * SUB as u64, Relaxed);
            if !copy {
                reason(R_TITLE_WROTE, u64::from(rest.count_ones()) * SUB as u64);
                continue;
            }
            if rest != 0 {
                wanted.push((slice, rest));
            }
        }
        wanted
    };
    if wanted.is_empty() {
        return intact;
    }
    let mut made: HashMap<usize, Option<Vec<u8>>> = HashMap::default();
    let mut restored = intact;
    // Twice at most: a request that wrote the pages while the first round
    // ran is run in the second.
    for _ in 0..2 {
        // The requests that hold bytes of the pages now, run outside the
        // book's lock (they read files).
        let needed: Vec<Arc<Replay>> = {
            let book = book();
            let mut needed: Vec<Arc<Replay>> = Vec::new();
            for (slice, bits) in &wanted {
                for s in book.spans.get(&key(slice)).into_iter().flatten() {
                    let ptr = Arc::as_ptr(&s.replay) as usize;
                    if (s.lo / SUB..s.hi.div_ceil(SUB)).any(|i| bits & 1 << i != 0)
                        && !made.contains_key(&ptr)
                        && !needed.iter().any(|r| Arc::as_ptr(r) as usize == ptr)
                    {
                        needed.push(s.replay.clone());
                    }
                }
            }
            needed
        };
        for replay in needed {
            let mut out = vec![0u8; replay.len()];
            let ok = replay.decode(&mut out);
            made.insert(Arc::as_ptr(&replay) as usize, ok.then_some(out));
        }
        let mut book = book();
        let mut again = false;
        for (slice, bits) in &wanted {
            let k = key(slice);
            let bits = book.given.get(&k).copied().unwrap_or(0) & bits;
            if bits == 0 {
                continue;
            }
            let spans = book.spans.get(&k).cloned().unwrap_or_default();
            if spans.iter().any(|s| !made.contains_key(&(Arc::as_ptr(&s.replay) as usize))) {
                again = true;
                continue;
            }
            // Through the section's window, or a view of our own.
            let mut own = None;
            let base = match slice.section.window(slice.index, 1) {
                Some(w) => w,
                None => match View::map(slice, 1) {
                    Some(mut view) => {
                        let at = view.bytes().as_mut_ptr() as usize;
                        own = Some(view);
                        at
                    }
                    None => continue,
                },
            };
            let mut without = 0u64;
            let mut page = [0u8; SUB];
            for (first, n) in runs(bits) {
                for i in first..first + n {
                    let (lo, hi) = (i * SUB, (i + 1) * SUB);
                    // The page as its requests make it, whole or not at all.
                    let mut whole = covered(&spans, lo, hi);
                    for s in &spans {
                        let (from, to) = (s.lo.max(lo), s.hi.min(hi));
                        if from >= to || !whole {
                            continue;
                        }
                        let src = s.from + (from - s.lo);
                        match made.get(&(Arc::as_ptr(&s.replay) as usize)) {
                            Some(Some(bytes)) if src + (to - from) <= bytes.len() => {
                                page[from - lo..to - lo].copy_from_slice(&bytes[src..src + (to - from)]);
                            }
                            _ => whole = false,
                        }
                    }
                    if !whole {
                        without += SUB as u64;
                        continue;
                    }
                    // SAFETY: committed bytes of the slice in a view of ours
                    // (the section's window or `own`), inside its page.
                    let now = unsafe { std::slice::from_raw_parts_mut((base + lo) as *mut u8, SUB) };
                    match found(now, &page) {
                        Found::Same => reason(R_INTACT, SUB as u64),
                        Found::Gone => {
                            now.copy_from_slice(&page);
                            reason(R_MADE, SUB as u64);
                        }
                        Found::Written => reason(R_FOREIGN, SUB as u64),
                    }
                }
            }
            drop(own);
            if let Some(had) = book.given.get_mut(&k) {
                *had &= !bits;
                if *had == 0 {
                    book.given.remove(&k);
                }
            }
            let bytes = u64::from(bits.count_ones()) * SUB as u64;
            COUNTS[0].fetch_sub(bytes, Relaxed);
            COUNTS[2].fetch_add(bytes, Relaxed);
            COUNTS[3].fetch_add(without, Relaxed);
            reason(R_WITHOUT, without);
            restored += bytes;
        }
        if !again {
            break;
        }
    }
    restored
}

/// Bytes by what was done with them, since the start (logged with the
/// title side's line, [`why`]).
const R_GIVEN: usize = 0;
/// Refused before any reset: a view of the page is not committed memory of
/// a mapped view.
const R_NOT_MAPPED: usize = 1;
/// Refused by the host in a view of the title's, in the section's window.
const R_REFUSED_TITLE: usize = 2;
const R_REFUSED_WINDOW: usize = 3;
/// Reset in some views, refused in another: taken back, or (not taken
/// back) given up with the others.
const R_PARTIAL_UNDONE: usize = 4;
const R_PARTIAL_GIVEN: usize = 5;
/// Given up while the title wrote the texture: all taken back.
const R_RACED: usize = 6;
/// Made again: found as they were, made from their requests, left because
/// someone wrote them, left because the title wrote there (the guards), left
/// with no request for all of the page.
const R_INTACT: usize = 7;
const R_MADE: usize = 8;
const R_FOREIGN: usize = 9;
const R_TITLE_WROTE: usize = 10;
const R_WITHOUT: usize = 11;
static REASONS: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];
/// The last error the host gave for a refused reset, in a title view and in
/// the window.
static LAST_ERROR: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn reason(i: usize, bytes: u64) {
    if bytes != 0 {
        REASONS[i].fetch_add(bytes, Relaxed);
    }
}

fn refusal(title: bool, code: u32, bytes: u64) {
    reason(if title { R_REFUSED_TITLE } else { R_REFUSED_WINDOW }, bytes);
    LAST_ERROR[usize::from(!title)].store(u64::from(code), Relaxed);
}

/// `DARNER_PORTED_CARD_ONLY_MIPS`: tells the GPU side of [`content_name`],
/// once, if on.
pub(crate) fn register_ported() {
    static ONCE: Once = Once::new();
    if on() && darner_gpu::ported_card_only_mips_on() {
        ONCE.call_once(|| darner_gpu::use_content_name(content_name));
    }
}

/// `DARNER_PORTED_CARD_ONLY_MIPS`: a name of what title memory
/// `[at, at + len)` holds, if every byte of it is in the book: the
/// requests that wrote it ([`Replay::identity`]), which of their bytes and
/// where in the range each lies. The same name is the same bytes for the
/// whole run (the title's packages do not change). Read only.
pub(crate) fn content_name(at: usize, len: usize) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    if !on() || len == 0 {
        return None;
    }
    let end = at.checked_add(len)?;
    let held = physical();
    let pieces = pieces(&held, at, end);
    drop(held);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    len.hash(&mut h);
    let book = book();
    let mut next = at;
    for (p, slice, lo, hi) in &pieces {
        // A gap: bytes no view shows.
        if *p != next {
            return None;
        }
        next = p + (hi - lo);
        let spans = book.spans.get(&key(slice))?;
        if !covered(spans, *lo, *hi) {
            return None;
        }
        let mut parts: Vec<&Span> = spans.iter().filter(|s| s.lo < *hi && *lo < s.hi).collect();
        parts.sort_by_key(|s| s.lo);
        for s in parts {
            let (from, to) = (s.lo.max(*lo), s.hi.min(*hi));
            (p - at + (from - lo), to - from, s.replay.identity(), s.from + (from - s.lo)).hash(&mut h);
        }
    }
    (next == end).then(|| h.finish())
}

#[cfg(test)]
mod tests {
    use super::{SUB, covered, inside, meeting, runs};

    #[test]
    fn page_bits() {
        assert_eq!(inside(0, super::PAGE), u16::MAX);
        assert_eq!(inside(1, 2 * SUB + 5), 0b10);
        assert_eq!(meeting(1, 2 * SUB + 5), 0b111);
        assert_eq!(runs(0b1110_0110).collect::<Vec<_>>(), vec![(1, 2), (5, 3)]);
        assert_eq!(runs(u16::MAX).collect::<Vec<_>>(), vec![(0, 16)]);
    }

    #[test]
    fn found_tells_gone_from_written() {
        use super::{Found, found};
        let made = [7u8; SUB];
        assert_eq!(found(&made, &made), Found::Same);
        assert_eq!(found(&[0u8; SUB], &made), Found::Gone);
        let mut title = [0u8; SUB];
        title[8] = 0x41;
        assert_eq!(found(&title, &made), Found::Written);
        // A file page of zeros found as zeros is as it was.
        assert_eq!(found(&[0u8; SUB], &[0u8; SUB]), Found::Same);
    }

    #[test]
    fn spans_trim_and_cover() {
        use super::{Span, trim};
        // Request 1 made the whole page; request 2 wrote bytes 0x1800..0x2800.
        let mut spans: Vec<Span<u32>> = vec![Span { replay: 1, from: 0x100, lo: 0, hi: super::PAGE }];
        trim(&mut spans, 0x1800, 0x2800);
        assert_eq!(spans.len(), 2);
        assert!(!covered(&spans, 0x1000, 0x2000));
        assert!(covered(&spans, 0x0, 0x1000));
        assert!(covered(&spans, 0x3000, 0x4000));
        // What is left of request 1 after the hole still maps to its bytes.
        let right = spans.iter().find(|s| s.lo == 0x2800).expect("the right part");
        assert_eq!((right.replay, right.from, right.hi), (1, 0x100 + 0x2800, super::PAGE));
        spans.push(Span { replay: 2, from: 0, lo: 0x1800, hi: 0x2800 });
        assert!(covered(&spans, 0, super::PAGE));
        trim(&mut spans, 0, super::PAGE);
        assert!(spans.is_empty());
    }
}

/// Why pages were or were not given up, counted, logged every 5 s.
static WHY: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
static WHY_LOGGED: AtomicU64 = AtomicU64::new(0);

fn why(i: usize) {
    WHY[i].fetch_add(1, Relaxed);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let last = WHY_LOGGED.load(Relaxed);
    if now >= last + 5000 && WHY_LOGGED.compare_exchange(last, now, Relaxed, Relaxed).is_ok() {
        let w: Vec<u64> = WHY.iter().map(|w| w.load(Relaxed)).collect();
        tracing::info!(
            give_no_physical_pieces = w[0],
            give_page_without_record = w[1],
            give_no_whole_4k_recorded = w[2],
            give_page_tried = w[3],
            written_with_replay = w[4],
            written_without_replay = w[5],
            written_page_not_in_table = w[6],
            written_page_recorded = w[7],
            given_kb = COUNTS[1].load(Relaxed) >> 10,
            refused_kb = COUNTS[4].load(Relaxed) >> 10,
            trimmed_kb = COUNTS[6].load(Relaxed) >> 10,
            "texture discard, title side (DARNER_TEX_DISCARD)"
        );
        let r: Vec<u64> = REASONS.iter().map(|r| r.load(Relaxed) >> 12).collect();
        tracing::info!(
            pages_given = r[R_GIVEN],
            refused_not_mapped = r[R_NOT_MAPPED],
            refused_title_view = r[R_REFUSED_TITLE],
            refused_title_view_error = LAST_ERROR[0].load(Relaxed),
            refused_window = r[R_REFUSED_WINDOW],
            refused_window_error = LAST_ERROR[1].load(Relaxed),
            partial_taken_back = r[R_PARTIAL_UNDONE],
            partial_given = r[R_PARTIAL_GIVEN],
            raced_title_write = r[R_RACED],
            restored_intact = r[R_INTACT],
            restored_made = r[R_MADE],
            restored_left_written = r[R_FOREIGN],
            restored_left_title_wrote = r[R_TITLE_WROTE],
            restored_without_source = r[R_WITHOUT],
            "texture discard pages, 4 KiB each (DARNER_TEX_DISCARD)"
        );
    }
}
