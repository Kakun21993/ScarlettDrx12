//! Views of physical pages left uncommitted until something touches them
//! (`DARNER_PLACEHOLDER_LAZY=1`; off by default). `darner_gpu::alias_pool`
//! keeps the ranges, the counts and the line every 600 frames.
//!
//! Why: in the RAM census of run ram-2 (2026-12-06, standstill) two views
//! were committed whole though almost nothing was touched through them: the
//! view of all of the stream pool's physical pages that the title maps when
//! it allocates them (6,236 MB committed, 0 resident; the pages in use are
//! touched through the pager's windows) and the alias pool's views (1,842 MB
//! committed, 7 resident). The sections are `SEC_RESERVE` and a page
//! committed through one view is committed for every view of it, so leaving
//! these two uncommitted takes nothing from the views that use the pages.
//!
//! How: [`kind`] picks the views at [`super::show_as`] (inside the alias
//! pool's reservation, or the stream pool's view: one view of a whole
//! section of at least [`LARGE`], and later views inside its range); they are
//! noted here ([`noted`]) and not committed. An access to one faults; the
//! handler (`darner_gpu::alias_pool::fault`, which `watch`'s handler asks
//! too) calls [`fault`], which commits the 64 KiB page, sets its bit in the
//! section's record ([`super::Section`]'s `committed`, which `commit_shown`,
//! `Section::window` and the kept sections read) and lets the access run
//! again. A touch the handler does not see commits first ([`commit_range`]):
//! the GPU side's touches through the kernel and its questions to Windows
//! (`darner_gpu::use_lazy_views`, the soft views' `materialize`), and the
//! title's calls on the memory (`XMemVirtualQuery`, `XMemVirtualAlloc`
//! committing there, its `VirtualQuery` and `VirtualProtect`).

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, RwLock};

use darner_gpu::alias_pool::{By, Lazy};

use super::{PAGE, Slice};

/// The stream pool's view is told by its size: one view of a whole section
/// this long or longer (the title's stream pool is 6.1 GiB; its other views
/// of physical pages are pieces of a few MB).
pub(super) const LARGE: usize = 1 << 30;

/// The views left uncommitted: address, bytes, what they show and which
/// they are. Written with the views' lock held ([`super::PHYSICAL`]); read
/// without it, by the fault handler too (no writer touches title memory
/// while it holds this).
static VIEWS: LazyLock<RwLock<BTreeMap<usize, (usize, Slice, Lazy)>>> = LazyLock::new(Default::default);

/// How many views [`VIEWS`] holds: none, and nothing is asked of it.
static N: AtomicUsize = AtomicUsize::new(0);

#[cfg(test)]
thread_local! {
    /// [`on`], for this thread's mappings.
    pub(super) static ON_IN_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `DARNER_PLACEHOLDER_LAZY=1`.
fn on() -> bool {
    #[cfg(test)]
    if ON_IN_TEST.get() {
        return true;
    }
    darner_gpu::alias_pool::placeholder_lazy()
}

/// Whether a view of `slice` and the slices after it at `[base, base + len)`
/// is left uncommitted, and which it is.
pub(super) fn kind(base: usize, len: usize, slice: &Slice) -> Option<Lazy> {
    use darner_gpu::alias_pool;
    // (Wine's sections and file-backed ones are committed whole.)
    if !on() || !slice.section.reserved || super::on_wine() {
        return None;
    }
    if alias_pool::in_pool(base, len) {
        return Some(Lazy::Alias);
    }
    if alias_pool::in_stream_placeholder(base, len) {
        return Some(Lazy::Stream);
    }
    if len >= LARGE && slice.index == 0 && len / PAGE == slice.section.pages {
        alias_pool::stream_placeholder(base, len);
        // (Unless all slots were taken: then it is committed as before.)
        return alias_pool::in_stream_placeholder(base, len).then_some(Lazy::Stream);
    }
    None
}

/// A view of [`kind`] was mapped at `[base, base + len)` and left
/// uncommitted.
pub(super) fn noted(base: usize, len: usize, slice: &Slice, kind: Lazy) {
    static HOOKS: std::sync::Once = std::sync::Once::new();
    HOOKS.call_once(|| {
        darner_gpu::alias_pool::use_placeholder_lazy(fault);
        darner_gpu::alias_pool::use_placeholder_census(now);
        darner_gpu::use_lazy_views(touch_ahead);
    });
    slice.section.lazy.store(1 + kind as u8, Ordering::Release);
    let before = VIEWS.write().unwrap_or_else(|e| e.into_inner()).insert(base, (len, slice.clone(), kind));
    if before.is_none() {
        N.fetch_add(1, Ordering::AcqRel);
    }
}

/// The view at `at` goes (before it is unmapped).
pub(super) fn gone(at: usize) {
    if N.load(Ordering::Acquire) == 0 {
        return;
    }
    if VIEWS.write().unwrap_or_else(|e| e.into_inner()).remove(&at).is_some() {
        N.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The page's bit in its section's record: the word and the bit.
fn bit(slice: &Slice, page: usize) -> (&std::sync::atomic::AtomicU64, u64) {
    let index = slice.index + page;
    (&slice.section.committed[index / 64], 1 << (index % 64))
}

/// For the fault handler (`darner_gpu::alias_pool::fault`): an access at
/// `at` by code at `code` faulted. If a view here holds it, its 64 KiB page
/// is committed and marked, and `true` says the access may run again. No
/// lock but [`VIEWS`]'s read side; no call that takes one of ours.
fn fault(at: usize, code: usize, write: bool) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_GUARD,
        PAGE_NOACCESS, PAGE_READWRITE, PAGE_WRITECOPY, VirtualAlloc, VirtualQuery,
    };
    if N.load(Ordering::Acquire) == 0 {
        return false;
    }
    let views = VIEWS.read().unwrap_or_else(|e| e.into_inner());
    let Some((&base, (_, slice, kind))) = views.range(..=at).next_back().filter(|(base, view)| at < **base + view.0) else {
        return false;
    };
    let page = (at - base) / PAGE;
    let block = base + page * PAGE;
    let (word, bit) = bit(slice, page);
    let commit = || {
        // SAFETY: a page of a view of ours of a reserved section.
        !unsafe { VirtualAlloc(block as *const c_void, PAGE, MEM_COMMIT, PAGE_READWRITE) }.is_null()
    };
    if word.load(Ordering::Acquire) & bit == 0 {
        if !commit() {
            return false;
        }
        if word.fetch_or(bit, Ordering::AcqRel) & bit == 0 {
            darner_gpu::alias_pool::lazy_committed(*kind, By::Touch, PAGE, code);
        }
        darner_gpu::alias_pool::lazy_touched_by(code);
        return true;
    }
    // Committed already: through another view, or by another thread since
    // this access. It may run again if the page lets it (a guard of ours is
    // not this handler's: `watch`'s takes it).
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: queries our own address space into `info`.
    if unsafe { VirtualQuery((at & !0xfff) as *const c_void, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
        return false;
    }
    if info.State != MEM_COMMIT {
        return commit();
    }
    let protect = info.Protect & 0xff;
    let lets = if write {
        matches!(protect, PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY)
    } else {
        protect != PAGE_NOACCESS
    };
    let lets = lets && info.Protect & PAGE_GUARD == 0;
    if lets {
        darner_gpu::alias_pool::lazy_touched_by(code);
    }
    lets
}

/// Commits and marks the pages of `[at, at + len)` that views here show and
/// that are not committed yet: ahead of a touch the fault handler does not
/// see (`by`: whose, for the counts). Whether any such view was there.
pub(super) fn commit_range(at: usize, len: usize, by: By) -> bool {
    let hit = overlapping(at, len);
    let end = at.saturating_add(len.max(1));
    for (base, size, slice, kind) in &hit {
        let missing = |page: usize| {
            let (word, bit) = bit(slice, page);
            word.load(Ordering::Acquire) & bit == 0
        };
        let (from, to) = ((at.max(*base) - base) / PAGE, (end.min(base + size) - base).div_ceil(PAGE));
        let mut page = from;
        while page < to {
            if !missing(page) {
                page += 1;
                continue;
            }
            let run = (page..to).take_while(|&p| missing(p)).count();
            if super::commit(base + page * PAGE, run * PAGE) {
                let fresh = slice.section.mark(slice.index + page, run);
                if fresh != 0 {
                    darner_gpu::alias_pool::lazy_committed(*kind, by, fresh * PAGE, 0);
                }
            } else {
                // (A touch there then faults, and the handler tries again.)
                tracing::warn!(at = format_args!("{:#x}", base + page * PAGE), bytes = run * PAGE, "pages of an uncommitted view not committed ahead of a touch (DARNER_PLACEHOLDER_LAZY)");
            }
            page += run;
        }
    }
    !hit.is_empty()
}

/// For the GPU side ahead of a touch its fault handler does not see
/// (`darner_gpu::use_lazy_views`): commits here, then makes lazy views real
/// ([`super::materialize`]); says what that says.
pub(super) fn touch_ahead(at: usize, len: usize) -> bool {
    commit_range(at, len, By::GpuAhead);
    super::materialize(at, len)
}

/// The views here that overlap `[at, at + len)`, highest first: address,
/// bytes, what they show, which they are. Taken out of the books: a commit
/// may free memory of the GPU side's on the commit limit
/// ([`super::commit`]), which takes its locks.
fn overlapping(at: usize, len: usize) -> Vec<(usize, usize, Slice, Lazy)> {
    if N.load(Ordering::Acquire) == 0 || !darner_gpu::alias_pool::lazy_region(at, len) {
        return Vec::new();
    }
    let end = at.saturating_add(len.max(1));
    VIEWS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .range(..end)
        .rev()
        .take_while(|(base, view)| **base + view.0 > at)
        .map(|(&base, (size, slice, kind))| (base, *size, slice.clone(), *kind))
        .collect()
}

/// The title asks to commit `[at, at + len)` (`kind`: the host's allocation
/// type, `protect`: the host's protection): if all of it lies in views here
/// and it is a plain read-write commit, it is recorded and not done, and
/// `true` says the call is answered (the pages are committed when touched,
/// as the rest of the views'). A page committed through any view is so for
/// all, so nothing the title then reads or writes differs.
pub(super) fn defer_commit(at: usize, len: usize, kind: u32, protect: u32) -> bool {
    use darner_gpu::memcalls::sys::{MEM_COMMIT, PAGE_READWRITE};
    if kind != MEM_COMMIT || protect != PAGE_READWRITE || len == 0 || at % 0x1000 != 0 {
        return false;
    }
    let end = at.saturating_add(len);
    let mut hit = overlapping(at, len);
    hit.reverse();
    // All of it, view after view with no gap.
    let mut from = at;
    for (base, size, _, _) in &hit {
        if *base > from {
            return false;
        }
        from = from.max(base + size);
    }
    if from < end || hit.is_empty() {
        return false;
    }
    for (base, size, _, kind) in &hit {
        let bytes = end.min(base + size) - at.max(*base);
        darner_gpu::alias_pool::lazy_committed(*kind, By::TitleCommitDeferred, bytes, 0);
    }
    true
}

/// Pages of `section` were committed (and marked) by `by` outside this
/// module: counted if a view of it is left uncommitted here.
pub(super) fn counted(section: &super::Section, by: By, bytes: usize) {
    if bytes == 0 {
        return;
    }
    let kind = match section.lazy.load(Ordering::Acquire) {
        1 => Lazy::Alias,
        2 => Lazy::Stream,
        _ => return,
    };
    darner_gpu::alias_pool::lazy_committed(kind, by, bytes, 0);
}

/// For the line every 600 frames (`darner_gpu::alias_pool`): per kind, the
/// bytes the views here span and what Windows says is committed of them.
fn now() -> [(u64, u64); 2] {
    use darner_gpu::memcalls::sys::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery};
    let views: Vec<(usize, usize, Lazy)> =
        VIEWS.read().unwrap_or_else(|e| e.into_inner()).iter().map(|(&base, (size, _, kind))| (base, *size, *kind)).collect();
    let mut out = [(0u64, 0u64); 2];
    for (base, size, kind) in views {
        let o = &mut out[kind as usize];
        o.0 += size as u64;
        let mut at = base;
        while at < base + size {
            // SAFETY: plain data filled in by the query of our own memory.
            let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: as above. (The view may go meanwhile: the walk then
            // reads what is there, a figure for the log only.)
            if unsafe { VirtualQuery(at as *const c_void, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 || info.RegionSize == 0 {
                break;
            }
            let to = (info.BaseAddress as usize + info.RegionSize).min(base + size);
            if to <= at {
                break;
            }
            if info.State == MEM_COMMIT {
                o.1 += (to - at) as u64;
            }
            at = to;
        }
    }
    out
}
