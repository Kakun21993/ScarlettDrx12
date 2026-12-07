//! `DARNER_BARRIER_STATS=1`: what the host list's barriers are, and how many of the title's UAV barriers
//! are provably unnecessary. Diagnostics only: off by default, and then one cached flag read per
//! `ResourceBarrier` call and per dispatch.
//!
//! Every `ResourceBarrier` the layer records goes through [`rb`] (counted by kind). The title's own
//! UAV-type waits (its barriers, enhanced barrier groups and pipeline syncs: the places that record a
//! global or per-resource UAV barrier) and its dispatches are followed per command list by [`Track`].
//!
//! The estimate of redundant UAV barriers, per list, is conservative: a title wait between two
//! dispatches is redundant only if the later dispatch touches nothing the work since the last
//! *needed* wait touched, unless both only read it (reads and writes both count, so
//! read-after-write, write-after-write and write-after-read are all hazards). What a dispatch touches
//! is read from its bindings: the descriptor-table entries its shader names, its root views, and an
//! indirect dispatch's argument and count ranges. Anything else (bindings by title address, shaders
//! that index descriptors dynamically, views over memory the title placed, resources that alias
//! memory) is unknown, and an unknown dispatch, a draw, a copy or the start of a list in between
//! counts the wait as needed.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use windows::Win32::Graphics::Direct3D12::*;

/// Whether `DARNER_BARRIER_STATS` is on (read once).
#[inline]
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("DARNER_BARRIER_STATS"))
}

const CALLS: usize = 0;
const GLOBAL_UAV: usize = 1;
const RES_UAV: usize = 2;
const TRANSITION: usize = 3;
const ALIASING: usize = 4;
const ENH_CALLS: usize = 5;
const ENH_GLOBAL: usize = 6;
const ENH_BUFFER: usize = 7;
const ENH_TEXTURE: usize = 8;
const DISPATCH_DIRECT: usize = 9;
const DISPATCH_INDIRECT: usize = 10;
const TITLE_WAITS: usize = 11;
const REDUNDANT: usize = 12;
const NEEDED: usize = 13;
const BACK_TO_BACK: usize = 14;
const UNKNOWN_BINDING: usize = 15;
const UNKNOWN_BETWEEN: usize = 16;
const UNKNOWN_END: usize = 17;
const COUNTERS: usize = 18;
/// Run histograms follow the counters: seven buckets each.
const BUCKETS: usize = 7;
const RUNS: usize = COUNTERS;
const RUNS_IF_DROPPED: usize = COUNTERS + BUCKETS;
const SLOTS: usize = COUNTERS + 2 * BUCKETS;

static COUNT: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];

fn add(slot: usize, n: u64) {
    COUNT[slot].fetch_add(n, Relaxed);
}

fn bucket(run: u32) -> usize {
    match run {
        0..=1 => 0,
        2 => 1,
        3..=4 => 2,
        5..=8 => 3,
        9..=16 => 4,
        17..=32 => 5,
        _ => 6,
    }
}

/// Records `barriers` on `list`, counted by kind when the statistics are on.
///
/// # Safety
/// As `ID3D12GraphicsCommandList::ResourceBarrier`.
///
/// With barriers queued on the list (`DARNER_BARRIER_BATCH`, `crate::barq`), these go after them, in
/// the same call.
pub(crate) unsafe fn rb(list: &ID3D12GraphicsCommandList, barriers: &[D3D12_RESOURCE_BARRIER]) {
    // SAFETY: the caller's.
    unsafe { record(list, barriers, Ask::Now) };
}

/// [`rb`], the barriers counted as `cause`'s; with `DARNER_BARRIER_BATCH=1` they wait in the list's
/// queue for its next piece of work: the title's waits and barriers always, the others only inside
/// a [`queue_here`] scope ([`may_wait`]).
///
/// # Safety
/// As [`rb`]; the resources live until the list's next piece of work.
pub(crate) unsafe fn rb_for(cause: Cause, list: &ID3D12GraphicsCommandList, barriers: &[D3D12_RESOURCE_BARRIER]) {
    let _cause = because(cause);
    let ask = if matches!(cause, Cause::TitleWait | Cause::TitleBarrier) { Ask::Title } else { Ask::Scoped };
    // SAFETY: the caller's.
    unsafe { record(list, barriers, ask) };
}

/// [`rb_for`] with the cause set around the caller (a texture moved to a state for its use): it
/// waits in the queue only inside a [`queue_here`] scope.
///
/// # Safety
/// As [`rb_for`].
pub(crate) unsafe fn rb_queued(list: &ID3D12GraphicsCommandList, barriers: &[D3D12_RESOURCE_BARRIER]) {
    // SAFETY: the caller's.
    unsafe { record(list, barriers, Ask::Scoped) };
}

/// Whether barriers asked for may wait in a list's queue (`DARNER_BARRIER_BATCH`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ask {
    /// Recorded now ([`rb`]), with what the queue holds before them.
    Now,
    /// The title's own waits and barriers: they wait for the next piece of work, whatever title
    /// call records it (every one that records work calls [`work`] first).
    Title,
    /// Ours (a texture moved for its use, the clamp's, the depth twins'): they wait only inside a
    /// [`queue_here`] scope, whose work is recorded through [`work`] by construction.
    Scoped,
}

/// Whether barriers asked as `ask` wait in the queue, with `here` [`queue_here`] scopes and
/// `unqueued` [`unqueued`] scopes open on this thread. Outside the scopes ours are recorded at once
/// (with the queue before them, in one call): what follows them may record work that does not go
/// through [`work`] (the upscaler's library, which records straight into the list), so nothing of
/// ours may be left waiting there. Inside an [`unqueued`] scope nothing waits.
fn may_wait(ask: Ask, here: u32, unqueued: u32) -> bool {
    unqueued == 0
        && match ask {
            Ask::Now => false,
            Ask::Title => true,
            Ask::Scoped => here > 0,
        }
}

thread_local! {
    /// Open [`queue_here`] scopes on this thread.
    static HERE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Open [`unqueued`] scopes on this thread.
    static UNQUEUED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// An open [`queue_here`] or [`unqueued`] scope: closed when dropped.
pub(crate) struct Scope(Option<&'static std::thread::LocalKey<std::cell::Cell<u32>>>);

impl Drop for Scope {
    fn drop(&mut self) {
        if let Some(key) = self.0 {
            key.set(key.get().saturating_sub(1));
        }
    }
}

fn open(key: &'static std::thread::LocalKey<std::cell::Cell<u32>>) -> Scope {
    if !engaged() {
        return Scope(None);
    }
    key.set(key.get() + 1);
    Scope(Some(key))
}

/// A title draw, dispatch, mesh dispatch or indirect execution is being recorded: until the result
/// is dropped, our barriers for it (textures moved for their use, the clamp's, the twins') may wait
/// in the queue (`DARNER_BARRIER_BATCH`). Every piece of work recorded inside goes through [`work`]
/// (the draw or dispatch itself, our copies through `crate::marks::copy`, our passes).
pub(crate) fn queue_here() -> Scope {
    open(&HERE)
}

/// The layer's own work in a title list (`crate::list::run_external`: the upscaler, frame
/// generation's inputs, ray-tracing structures) is being recorded: until the result is dropped,
/// every barrier is recorded at once, so the libraries that record into the list themselves never
/// find barriers waiting (`DARNER_BARRIER_BATCH=check` found DLSS's clear doing so, `bb-check-1`).
pub(crate) fn unqueued() -> Scope {
    open(&UNQUEUED)
}

/// `DARNER_BARRIER_BATCH`'s own counts (any setting, with or without the statistics): barrier
/// calls asked for, calls recorded, barriers merged away; the title's dispatches whose queue was
/// recorded before them, by what it held ([`boundary`]); clamps that needed nothing before them
/// while the title's wait waited in the queue ([`clamp_ahead`]).
const ASKED: usize = 0;
const RECORDED: usize = 1;
const BATCH_MERGED: usize = 2;
const BEFORE_TITLE: usize = 3;
const BEFORE_CLAMP: usize = 4;
const BEFORE_OURS: usize = 5;
const CLAMP_AHEAD: usize = 6;
static BATCH: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// The class of a queue recorded just before a title dispatch, from the bits of its causes: with a
/// wait or barrier of the title's ([`BEFORE_TITLE`]: the card waits there for the title anyway),
/// else with the clamp's ([`BEFORE_CLAMP`]: a wait the clamp pass adds), else only ours (a bind's
/// moves, the twins': [`BEFORE_OURS`]).
fn boundary(causes: u16) -> usize {
    let has = |c: Cause| causes & (1 << c as u8) != 0;
    if has(Cause::TitleWait) || has(Cause::TitleBarrier) {
        BEFORE_TITLE
    } else if has(Cause::ClampBefore) || has(Cause::ClampAfter) {
        BEFORE_CLAMP
    } else {
        BEFORE_OURS
    }
}

/// A clamp pass that needs no barrier before it is about to be recorded into `list`: counted if a
/// wait or barrier of the title's waits in the queue now (`DARNER_BARRIER_BATCH`). Such a pass could
/// run ahead of that wait, its own wait then going in the title's call (not done: a count for the
/// next step).
pub(crate) fn clamp_ahead(list: &ID3D12GraphicsCommandList) {
    if !engaged() || !batch_asked() {
        return;
    }
    homed(list, |s| {
        if s.queued.load(Relaxed) == 0 {
            return;
        }
        let inner = s.inner();
        if !inner.queue.is_empty() && boundary(inner.causes) == BEFORE_TITLE {
            BATCH[CLAMP_AHEAD].fetch_add(1, Relaxed);
        }
    });
}

/// Whether `DARNER_BARRIER_BATCH` queues barriers now (`1`, or `check`; `DARNER_AB` may flip `1`).
fn batching() -> bool {
    check_mode() || crate::asked_for!("DARNER_BARRIER_BATCH")
}

/// `DARNER_BARRIER_BATCH=check` (`crate::barq::check`).
fn check_mode() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_BARRIER_BATCH").is_some_and(|v| v == "check"))
}

/// # Safety
/// As [`rb`].
unsafe fn record(list: &ID3D12GraphicsCommandList, barriers: &[D3D12_RESOURCE_BARRIER], ask: Ask) {
    if engaged() {
        let batching = batching();
        // (Counted whenever it can be on, so that the off phases of `DARNER_AB` count too.)
        let counting = batch_asked();
        if counting {
            BATCH[ASKED].fetch_add(1, Relaxed);
        }
        let (cause, bind) = (CAUSE.get(), BIND.get());
        let done = homed(list, |s| {
            let mut inner = s.inner();
            if on() {
                inner.tally.call(barriers, cause, bind);
            }
            let queue = batching && may_wait(ask, HERE.get(), UNQUEUED.get());
            if !queue && inner.queue.is_empty() {
                return false;
            }
            for b in barriers {
                inner.push(b);
            }
            if !barriers.is_empty() {
                inner.causes |= 1 << cause as u8;
            }
            if queue {
                s.queued_now(&inner, list);
            } else {
                // SAFETY: the caller's.
                unsafe { s.flush(&mut inner, list) };
            }
            true
        });
        if done == Some(true) {
            return;
        }
        if counting {
            BATCH[RECORDED].fetch_add(1, Relaxed);
        }
    }
    if on() {
        count_kinds(barriers);
    }
    // `DARNER_GPU_SKIP`: UAV and aliasing barriers may be left out, transitions stay.
    let barriers = crate::gpuskip::barriers(barriers);
    if !barriers.is_empty() {
        // SAFETY: the caller's.
        unsafe { list.ResourceBarrier(&barriers) };
    }
}

/// One `ResourceBarrier` call recorded, counted by kind.
fn count_kinds(barriers: &[D3D12_RESOURCE_BARRIER]) {
    add(CALLS, 1);
    for b in barriers {
        match b.Type {
            D3D12_RESOURCE_BARRIER_TYPE_TRANSITION => add(TRANSITION, 1),
            D3D12_RESOURCE_BARRIER_TYPE_ALIASING => add(ALIASING, 1),
            D3D12_RESOURCE_BARRIER_TYPE_UAV => {
                if global_uav(b) {
                    add(GLOBAL_UAV, 1);
                } else {
                    add(RES_UAV, 1);
                }
            }
            _ => {}
        }
    }
}

/// Whether `b` is the UAV barrier on every resource.
fn global_uav(b: &D3D12_RESOURCE_BARRIER) -> bool {
    // SAFETY: the type says which member is set.
    b.Type == D3D12_RESOURCE_BARRIER_TYPE_UAV && unsafe { &b.Anonymous.UAV }.pResource.is_none()
}

/// Why the layer records a barrier: set around the calls by [`because`], read when they are counted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Cause {
    Other,
    /// A wait of the title's: its barrier groups and pipeline syncs (`crate::list`).
    TitleWait,
    /// The title's own `ResourceBarrier` batch (its global UAV barrier counts as a title wait).
    TitleBarrier,
    /// A texture moved to the state a draw or dispatch binds it in (`crate::draw::State::bind`).
    Bind,
    /// The clamp of indirect arguments (`crate::indirect`): before its pass, and after it.
    ClampBefore,
    ClampAfter,
    /// A depth texture's colour twin.
    Twin,
}

thread_local! {
    static CAUSE: std::cell::Cell<Cause> = const { std::cell::Cell::new(Cause::Other) };
    /// The serial of the bind running on this thread (0: none), for the A->B->A pairs of one bind.
    static BIND: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// The host list this thread records into now, by its command list's address, with its barrier
    /// state ([`home`]).
    static HOME: std::cell::RefCell<Option<(usize, std::sync::Arc<Shared>)>> = const { std::cell::RefCell::new(None) };
}

/// Restores the cause and bind it replaced when dropped.
pub(crate) struct Because(Option<(Cause, u32)>);

/// Barriers recorded until the result is dropped are counted as `cause`'s (nothing changes while
/// neither the statistics nor the batching of barriers can be on).
pub(crate) fn because(cause: Cause) -> Because {
    if !engaged() {
        return Because(None);
    }
    static SERIAL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
    let bind = BIND.get();
    if cause == Cause::Bind {
        BIND.set(SERIAL.fetch_add(1, Relaxed).max(1));
    }
    Because(Some((CAUSE.replace(cause), bind)))
}

impl Drop for Because {
    fn drop(&mut self) {
        if let Some((cause, bind)) = self.0 {
            CAUSE.set(cause);
            BIND.set(bind);
        }
    }
}

/// Whether barrier calls are followed per list at all: the statistics, or the batching of barriers
/// (`DARNER_BARRIER_BATCH` set, or named by `DARNER_AB`), which can be on.
#[inline]
pub(crate) fn engaged() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| on() || batch_asked())
}

/// Whether the batching of barriers can be on (`DARNER_BARRIER_BATCH` set, or named by `DARNER_AB`).
fn batch_asked() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        #[cfg(any(feature = "diagnostics", feature = "ab"))]
        let named = crate::ab::bit("DARNER_BARRIER_BATCH").is_some();
        #[cfg(not(any(feature = "diagnostics", feature = "ab")))]
        let named = false;
        named || std::env::var_os("DARNER_BARRIER_BATCH").is_some()
    })
}

/// A host list's barrier state, shared with the threads that record into it ([`home`]).
#[derive(Default)]
pub(crate) struct Shared {
    inner: std::sync::Mutex<Inner>,
    /// Barriers in the queue, for a look without the lock.
    queued: std::sync::atomic::AtomicU32,
}

#[derive(Default)]
struct Inner {
    tally: Tally,
    /// Barriers waiting for the list's next piece of work (`crate::barq`).
    queue: crate::barq::Queue,
    /// The resources they name, held until they are recorded.
    keep: Vec<ID3D12Resource>,
    /// Why they were asked for: a bit per [`Cause`] (`1 << cause as u8`), for the classes of the
    /// batching's line.
    causes: u16,
}

impl Inner {
    /// Queues `b`, holding what it names.
    fn push(&mut self, b: &D3D12_RESOURCE_BARRIER) {
        let Some(bar) = crate::barq::Bar::of(b) else { return };
        let mut hold = |r: &Option<ID3D12Resource>| {
            if let Some(r) = r {
                self.keep.push(r.clone());
            }
        };
        // SAFETY: the type says which member is set.
        unsafe {
            match b.Type {
                D3D12_RESOURCE_BARRIER_TYPE_TRANSITION => hold(&b.Anonymous.Transition.pResource),
                D3D12_RESOURCE_BARRIER_TYPE_UAV => hold(&b.Anonymous.UAV.pResource),
                D3D12_RESOURCE_BARRIER_TYPE_ALIASING => {
                    hold(&b.Anonymous.Aliasing.pResourceBefore);
                    hold(&b.Anonymous.Aliasing.pResourceAfter);
                }
                _ => {}
            }
        }
        self.queue.push(bar);
    }
}

impl Shared {
    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The list was reset: what was counted since its last work goes, and the barriers not yet
    /// recorded go with the recording.
    pub(crate) fn forget(&self) {
        if engaged() {
            let mut inner = self.inner();
            inner.tally = Tally::default();
            inner.queue.clear();
            inner.keep.clear();
            inner.causes = 0;
            self.queued.store(0, Relaxed);
            drop(inner);
            if check_mode() {
                crate::barq::check::PENDING
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|(_, s)| !std::ptr::eq(&**s, self));
            }
        }
    }

    /// Barriers were queued on `list`: noted for the quick look of [`work`] (and the watch of
    /// `DARNER_BARRIER_BATCH=check`).
    fn queued_now(self: &std::sync::Arc<Self>, inner: &Inner, list: &ID3D12GraphicsCommandList) {
        use windows::core::Interface;
        let was = self.queued.swap(inner.queue.len() as u32, Relaxed);
        if was == 0 && check_mode() {
            let at = list.as_raw() as usize;
            let mut pending = crate::barq::check::PENDING.lock().unwrap_or_else(|e| e.into_inner());
            if !pending.iter().any(|(_, s)| std::sync::Arc::ptr_eq(s, self)) {
                pending.push((at, self.clone()));
            }
        }
    }

    /// Records the queue on `list` (one call, or more where one subresource moves twice).
    ///
    /// # Safety
    /// `list` is the open list the queue belongs to.
    unsafe fn flush(&self, inner: &mut Inner, list: &ID3D12GraphicsCommandList) {
        if inner.queue.is_empty() {
            return;
        }
        let merged = u64::from(inner.queue.take_merged());
        add_cause(MERGED, merged);
        BATCH[BATCH_MERGED].fetch_add(merged, Relaxed);
        let calls = inner.queue.calls();
        BATCH[RECORDED].fetch_add(calls.len() as u64, Relaxed);
        crate::barq::check::FLUSHING.set(true);
        for call in &calls {
            if on() {
                count_kinds(call);
            }
            add_cause(FLUSHES, 1);
            // `DARNER_GPU_SKIP`: UAV and aliasing barriers may be left out, transitions stay.
            let call = crate::gpuskip::barriers(call);
            if !call.is_empty() {
                // SAFETY: the caller's; `keep` holds every resource named.
                unsafe { list.ResourceBarrier(&call) };
            }
        }
        crate::barq::check::FLUSHING.set(false);
        inner.keep.clear();
        inner.causes = 0;
        if self.queued.swap(0, Relaxed) != 0 && check_mode() {
            crate::barq::check::PENDING
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(_, s)| !std::ptr::eq(&**s, self));
        }
    }

    /// Records what is queued on `list` now; how many barriers were waiting (the watch of
    /// `DARNER_BARRIER_BATCH=check`).
    pub(crate) fn flush_now(&self, list: &ID3D12GraphicsCommandList) -> usize {
        let mut inner = self.inner();
        let n = inner.queue.len();
        // SAFETY: the watch calls this with the list the method was called on, open.
        unsafe { self.flush(&mut inner, list) };
        n
    }
}

/// This thread records into `list` from now on: the barriers it records there are counted in the
/// list's tally (and, batched, queued on it). Called where a title call takes its host list.
#[inline]
pub(crate) fn home(list: &crate::host::HostList) {
    if !engaged() {
        return;
    }
    use windows::core::Interface;
    let raw = list.list.as_raw() as usize;
    let new = HOME.with_borrow_mut(|home| {
        let new = home.as_ref().is_none_or(|h| h.0 != raw || !std::sync::Arc::ptr_eq(&h.1, &list.bars));
        if new {
            *home = Some((raw, list.bars.clone()));
        }
        new
    });
    // (A list's method table can change at its close and reset: looked at again with each new home.)
    if new && check_mode() {
        crate::barq::check::watch(&list.list);
    }
}

/// `f` on the barrier state of `list`, if this thread is homed on it.
fn homed<R>(list: &impl windows::core::Interface, f: impl FnOnce(&std::sync::Arc<Shared>) -> R) -> Option<R> {
    let raw = list.as_raw() as usize;
    HOME.with_borrow(|home| home.as_ref().filter(|h| h.0 == raw).map(|h| f(&h.1)))
}

/// What is recorded next on a command list ([`work`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Work {
    /// A dispatch of the title's (direct, or an indirect execution of dispatches).
    Dispatch,
    /// Anything else that is not a barrier: draws, copies, clears, resolves, ray-tracing builds,
    /// queries, predication, discards, enhanced barriers, our own dispatches, the list's close.
    Other,
}

/// Called just before `list` records a piece of work: the barriers queued on it are recorded first
/// (`DARNER_BARRIER_BATCH`), and those since the last piece of work are settled.
#[inline]
pub(crate) fn work(list: &impl windows::core::Interface, kind: Work) {
    if !engaged() {
        return;
    }
    homed(list, |s| {
        let stats = on();
        if !stats && s.queued.load(Relaxed) == 0 {
            return;
        }
        let mut inner = s.inner();
        if kind == Work::Dispatch && !inner.queue.is_empty() && batch_asked() {
            BATCH[boundary(inner.causes)].fetch_add(1, Relaxed);
        }
        if !inner.queue.is_empty()
            && let Ok(l) = list.cast::<ID3D12GraphicsCommandList>()
        {
            // SAFETY: the list is open: work is about to be recorded into it.
            unsafe { s.flush(&mut inner, &l) };
        }
        if stats {
            inner.tally.settle(kind);
        }
    });
}

/// The kinds of barrier before dispatches, by why ([`Cause`]; a bind's transitions by their states).
const KINDS: usize = 10;
const KIND_NAMES: [&str; KINDS] = [
    "title wait",
    "title barrier",
    "bind UAV->SR",
    "bind SR->UAV",
    "bind RT/depth->SR",
    "bind other",
    "clamp before",
    "clamp after",
    "twin",
    "other",
];

fn kind_of(b: &D3D12_RESOURCE_BARRIER, cause: Cause) -> usize {
    const SR: i32 = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE.0 | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE.0;
    const UAV: i32 = D3D12_RESOURCE_STATE_UNORDERED_ACCESS.0;
    const TARGET: i32 =
        D3D12_RESOURCE_STATE_RENDER_TARGET.0 | D3D12_RESOURCE_STATE_DEPTH_WRITE.0 | D3D12_RESOURCE_STATE_DEPTH_READ.0;
    match cause {
        Cause::TitleWait => 0,
        Cause::TitleBarrier if global_uav(b) => 0,
        Cause::TitleBarrier => 1,
        Cause::Bind if b.Type == D3D12_RESOURCE_BARRIER_TYPE_TRANSITION => {
            // SAFETY: the type says which member is set.
            let t = unsafe { &b.Anonymous.Transition };
            let (from, to) = (t.StateBefore.0, t.StateAfter.0);
            if from & UAV != 0 && to & SR != 0 {
                2
            } else if from & SR != 0 && to & UAV != 0 {
                3
            } else if from & TARGET != 0 && to & SR != 0 {
                4
            } else {
                5
            }
        }
        Cause::Bind => 5,
        Cause::ClampBefore => 6,
        Cause::ClampAfter => 7,
        Cause::Twin => 8,
        Cause::Other => 9,
    }
}

/// The resource a barrier names (transition, per-resource UAV, the aliasing barrier's after).
fn resource_of(b: &D3D12_RESOURCE_BARRIER) -> Option<&ID3D12Resource> {
    // SAFETY: the type says which member is set.
    unsafe {
        match b.Type {
            D3D12_RESOURCE_BARRIER_TYPE_TRANSITION => b.Anonymous.Transition.pResource.as_ref(),
            D3D12_RESOURCE_BARRIER_TYPE_UAV => b.Anonymous.UAV.pResource.as_ref(),
            D3D12_RESOURCE_BARRIER_TYPE_ALIASING => b.Anonymous.Aliasing.pResourceAfter.as_ref(),
            _ => None,
        }
    }
}

/// Our barrier calls on one list since its last piece of work.
#[derive(Default)]
struct Tally {
    calls: u32,
    by_kind: [u32; KINDS],
    /// Barriers on textures (the title's, by their host copies) and on buffers (ours: the title's
    /// buffers have no resources of their own).
    textures: u32,
    buffers: u32,
    /// Calls that hold the global UAV barrier, and the transitions in calls that do not.
    global_calls: u32,
    transitions_apart: u32,
    /// The transitions made in binds: resource, subresource, before, after, the bind's serial.
    bound: Vec<(usize, u32, i32, i32, u32)>,
    /// A->B followed by B->A of one subresource within one bind.
    pairs: u32,
}

impl Tally {
    fn call(&mut self, barriers: &[D3D12_RESOURCE_BARRIER], cause: Cause, bind: u32) {
        self.calls += 1;
        let global = barriers.iter().any(global_uav);
        self.global_calls += u32::from(global);
        for b in barriers {
            self.by_kind[kind_of(b, cause)] += 1;
            if let Some(r) = resource_of(b) {
                // SAFETY: a live resource the barrier names.
                if unsafe { r.GetDesc() }.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
                    self.buffers += 1;
                } else {
                    self.textures += 1;
                }
            }
            if b.Type != D3D12_RESOURCE_BARRIER_TYPE_TRANSITION {
                continue;
            }
            self.transitions_apart += u32::from(!global);
            if cause == Cause::Bind && bind != 0 {
                // SAFETY: the type says which member is set.
                let t = unsafe { &b.Anonymous.Transition };
                use windows::core::Interface;
                let r = t.pResource.as_ref().map_or(0, |r| r.as_raw() as usize);
                let (from, to) = (t.StateBefore.0, t.StateAfter.0);
                if self.bound.iter().any(|&(br, bs, bf, bt, bb)| {
                    br == r && bs == t.Subresource && bf == to && bt == from && bb == bind
                }) {
                    self.pairs += 1;
                }
                if self.bound.len() < 64 {
                    self.bound.push((r, t.Subresource, from, to, bind));
                }
            }
        }
    }

    /// A piece of work follows: what came before it is counted, and the tally starts again.
    fn settle(&mut self, kind: Work) {
        if self.calls == 0 {
            if kind == Work::Dispatch {
                add_cause(DISPATCHES_AFTER, 1);
            }
            return;
        }
        if kind == Work::Dispatch {
            add_cause(DISPATCHES_AFTER + (self.calls.min(3) as usize), 1);
            for (k, &n) in self.by_kind.iter().enumerate() {
                add_cause(BEFORE_DISPATCH + k, u64::from(n));
            }
            add_cause(BEFORE_TEXTURES, u64::from(self.textures));
            add_cause(BEFORE_BUFFERS, u64::from(self.buffers));
        }
        add_cause(PAIRS, u64::from(self.pairs));
        if self.global_calls > 0 {
            add_cause(APART, u64::from(self.transitions_apart));
        }
        *self = Tally { bound: std::mem::take(&mut self.bound), ..Tally::default() };
        self.bound.clear();
    }
}

/// Dispatches by how many barrier calls of ours came just before them: 0, 1, 2, 3 or more.
const DISPATCHES_AFTER: usize = 0;
const BEFORE_DISPATCH: usize = 4;
const BEFORE_TEXTURES: usize = BEFORE_DISPATCH + KINDS;
const BEFORE_BUFFERS: usize = BEFORE_TEXTURES + 1;
const PAIRS: usize = BEFORE_BUFFERS + 1;
const APART: usize = PAIRS + 1;
/// `DARNER_BARRIER_BATCH`: barriers asked for and dropped by merging; calls the queue was recorded in.
const MERGED: usize = APART + 1;
const FLUSHES: usize = MERGED + 1;
const CAUSE_SLOTS: usize = FLUSHES + 1;

static CAUSES: [AtomicU64; CAUSE_SLOTS] = [const { AtomicU64::new(0) }; CAUSE_SLOTS];

fn add_cause(slot: usize, n: u64) {
    CAUSES[slot].fetch_add(n, Relaxed);
}

/// An enhanced `Barrier` call with this many global, buffer and texture barriers.
pub(crate) fn enhanced(globals: usize, buffers: usize, textures: usize) {
    if on() {
        add(ENH_CALLS, 1);
        add(ENH_GLOBAL, globals as u64);
        add(ENH_BUFFER, buffers as u64);
        add(ENH_TEXTURE, textures as u64);
    }
}

/// Something a dispatch touches: a range of title memory, or a host texture.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Key {
    Range(u64, u64),
    Texture(usize),
}

impl Key {
    fn overlaps(self, other: Key) -> bool {
        match (self, other) {
            (Key::Range(a, b), Key::Range(c, d)) => a < d && c < b,
            (Key::Texture(a), Key::Texture(b)) => a == b,
            _ => false,
        }
    }
}

/// What a dispatch reads and writes (`true`: writes).
#[derive(Default)]
pub(crate) struct Access(pub(crate) Vec<(Key, bool)>);

impl Access {
    /// A range of title memory; at least one byte.
    pub(crate) fn range(&mut self, at: u64, len: u64, write: bool) {
        self.0.push((Key::Range(at, at.saturating_add(len.max(1))), write));
    }
}

/// Why a wait could not be judged.
#[derive(Clone, Copy)]
enum Why {
    Binding,
    Between,
    End,
}

/// The title's waits and dispatches in one command list.
pub(crate) struct Track {
    /// What dispatches touched since the last wait found needed.
    pending: Vec<(Key, bool)>,
    /// Work not seen, or a dispatch not understood, since that wait (a new list starts so: what ran before
    /// is unknown).
    unknown: bool,
    /// Title waits since the last dispatch or draw, and whether one of them waits for all resources.
    waiting: u32,
    waiting_global: bool,
    /// Dispatches since the last title wait; and since the last one found needed.
    run: u32,
    run_if_dropped: u32,
}

impl Default for Track {
    fn default() -> Self {
        Track { pending: Vec::new(), unknown: true, waiting: 0, waiting_global: false, run: 0, run_if_dropped: 0 }
    }
}

impl Track {
    /// The title waits for earlier shader writes (all resources, or one).
    pub(crate) fn wait(&mut self, global: bool) {
        add(TITLE_WAITS, 1);
        if self.run > 0 {
            add(RUNS + bucket(self.run), 1);
            self.run = 0;
        }
        self.waiting += 1;
        self.waiting_global |= global;
    }

    /// A dispatch (`None`: what it touches is not known).
    pub(crate) fn dispatch(&mut self, access: Option<Access>, indirect: bool) {
        add(if indirect { DISPATCH_INDIRECT } else { DISPATCH_DIRECT }, 1);
        if self.waiting > 0 {
            match &access {
                None => self.settle(Some(Why::Binding)),
                Some(_) if self.unknown => self.settle(Some(Why::Between)),
                Some(a) => {
                    let conflict = a.0.iter().any(|&(k, w)| self.pending.iter().any(|&(p, pw)| (w || pw) && k.overlaps(p)));
                    if conflict {
                        self.settle(None);
                    } else {
                        add(REDUNDANT, u64::from(self.waiting));
                        self.waiting = 0;
                    }
                }
            }
        }
        self.run += 1;
        self.run_if_dropped += 1;
        match access {
            Some(a) => {
                for (k, w) in a.0 {
                    match self.pending.iter_mut().find(|(p, _)| *p == k) {
                        Some(p) => p.1 |= w,
                        None => self.pending.push((k, w)),
                    }
                }
                // Too many to follow: from here on, unknown.
                if self.pending.len() > 512 {
                    self.pending.clear();
                    self.unknown = true;
                }
            }
            None => self.unknown = true,
        }
    }

    /// Work other than a dispatch that may touch anything (a draw, a copy).
    pub(crate) fn other_work(&mut self) {
        if self.waiting > 0 {
            self.settle(Some(Why::Between));
        }
        self.unknown = true;
    }

    /// The waits since the last dispatch are over: the first is needed (`why`: not provably, and for what
    /// reason), the others repeat it.
    fn settle(&mut self, why: Option<Why>) {
        let n = u64::from(self.waiting);
        match why {
            None => add(NEEDED, 1),
            Some(Why::Binding) => add(UNKNOWN_BINDING, 1),
            Some(Why::Between) => add(UNKNOWN_BETWEEN, 1),
            Some(Why::End) => add(UNKNOWN_END, 1),
        }
        add(BACK_TO_BACK, n - 1);
        if self.waiting_global {
            self.pending.clear();
            self.unknown = false;
        }
        if self.run_if_dropped > 0 {
            add(RUNS_IF_DROPPED + bucket(self.run_if_dropped), 1);
            self.run_if_dropped = 0;
        }
        self.waiting = 0;
        self.waiting_global = false;
    }
}

impl Drop for Track {
    fn drop(&mut self) {
        if !on() {
            return;
        }
        if self.waiting > 0 {
            self.settle(Some(Why::End));
        }
        if self.run > 0 {
            add(RUNS + bucket(self.run), 1);
        }
        if self.run_if_dropped > 0 {
            add(RUNS_IF_DROPPED + bucket(self.run_if_dropped), 1);
        }
    }
}

/// The lines of the frame-rate report: since the last, per frame.
pub(crate) fn log(frames: f64) {
    if !engaged() {
        return;
    }
    let misses = crate::barq::check::MISSES.swap(0, Relaxed) as f64 / frames;
    if batch_asked() {
        let b: Vec<f64> = BATCH.iter().map(|c| c.swap(0, Relaxed) as f64 / frames).collect();
        tracing::info!(
            "barrier batching per frame (DARNER_BARRIER_BATCH, now {}): ResourceBarrier calls asked for {:.0}, \
             recorded {:.0} (saved {:.0}), barriers merged away {:.0}, check misses {:.1} (barriers found queued at a \
             work call or close that did not record them; must be 0); the title's dispatches with barriers recorded \
             just before them (while batching): with a title wait {:.0}, with the clamp's and no title wait {:.0}, with \
             only a bind's or twin's {:.0}; clamp passes needing nothing before them while a title wait waited {:.0}",
            if batching() { "on" } else { "off" },
            b[ASKED],
            b[RECORDED],
            b[ASKED] - b[RECORDED],
            b[BATCH_MERGED],
            misses,
            b[BEFORE_TITLE],
            b[BEFORE_CLAMP],
            b[BEFORE_OURS],
            b[CLAMP_AHEAD],
        );
    }
    if !on() {
        return;
    }
    let c: Vec<f64> = COUNT.iter().map(|c| c.swap(0, Relaxed) as f64 / frames).collect();
    let hist = |at: usize| {
        const NAMES: [&str; BUCKETS] = ["1", "2", "3-4", "5-8", "9-16", "17-32", "33+"];
        (0..BUCKETS).map(|i| format!("{}:{:.1}", NAMES[i], c[at + i])).collect::<Vec<_>>().join(" ")
    };
    tracing::info!(
        "barrier stats per frame (DARNER_BARRIER_STATS=1): ResourceBarrier calls {:.0} with barriers: global UAV {:.0}, \
         per-resource UAV {:.0}, transition {:.0}, aliasing {:.0}; enhanced Barrier calls {:.0} with global {:.0}, buffer {:.0}, \
         texture {:.0}; dispatches {:.0} direct + {:.0} indirect; title UAV-type waits (barrier, barrier group, pipeline sync) \
         {:.0}: redundant {:.0} (the next dispatch touches nothing the dispatches since the last needed wait touched, unless \
         both only read it; hazards counted: read after write, write after write, write after read), needed {:.0} (it does), \
         unknown {:.0} bindings + {:.0} draw/copy/list start between + {:.0} at list end (counted as needed), back-to-back \
         repeats of a needed wait {:.0}; dispatches per run with no title wait between: [{}]; if redundant waits were \
         dropped: [{}]; unknown = by-address, dynamically indexed or placed views; host-made waits (clamp passes, copies) \
         are in the counts but not judged",
        c[CALLS],
        c[GLOBAL_UAV],
        c[RES_UAV],
        c[TRANSITION],
        c[ALIASING],
        c[ENH_CALLS],
        c[ENH_GLOBAL],
        c[ENH_BUFFER],
        c[ENH_TEXTURE],
        c[DISPATCH_DIRECT],
        c[DISPATCH_INDIRECT],
        c[TITLE_WAITS],
        c[REDUNDANT],
        c[NEEDED],
        c[UNKNOWN_BINDING],
        c[UNKNOWN_BETWEEN],
        c[UNKNOWN_END],
        c[BACK_TO_BACK],
        hist(RUNS),
        hist(RUNS_IF_DROPPED),
    );
    let k: Vec<f64> = CAUSES.iter().map(|c| c.swap(0, Relaxed) as f64 / frames).collect();
    let kinds = (0..KINDS).map(|i| format!("{} {:.0}", KIND_NAMES[i], k[BEFORE_DISPATCH + i])).collect::<Vec<_>>().join(", ");
    tracing::info!(
        "barrier causes per frame (DARNER_BARRIER_STATS=1): the title's dispatches by our ResourceBarrier calls just \
         before them: 0: {:.0}, 1: {:.0}, 2: {:.0}, 3+: {:.0}; barriers before them by cause: {kinds}; by resource: \
         title texture {:.0}, buffer of ours {:.0}; A->B->A pairs within one bind {:.0}; transitions in another call than \
         a global wait with no work between {:.0}; batched (DARNER_BARRIER_BATCH): queue recorded in {:.0} calls, \
         barriers merged away {:.0}, check misses {:.1} (barriers found queued at a work call or close that did not \
         record them; must be 0)",
        k[DISPATCHES_AFTER],
        k[DISPATCHES_AFTER + 1],
        k[DISPATCHES_AFTER + 2],
        k[DISPATCHES_AFTER + 3],
        k[BEFORE_TEXTURES],
        k[BEFORE_BUFFERS],
        k[PAIRS],
        k[APART],
        k[FLUSHES],
        k[MERGED],
        misses,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(at: u64, write: bool) -> Option<Access> {
        let mut a = Access::default();
        a.range(at, 16, write);
        Some(a)
    }

    fn counter(slot: usize) -> u64 {
        COUNT[slot].load(Relaxed)
    }

    #[test]
    fn ours_wait_only_inside_a_draw_scope_the_titles_always_and_nothing_inside_our_own_work() {
        // Outside every scope: the title's wait for the next work, ours are recorded at once.
        assert!(may_wait(Ask::Title, 0, 0));
        assert!(!may_wait(Ask::Scoped, 0, 0));
        assert!(!may_wait(Ask::Now, 0, 0));
        // A title draw or dispatch is being recorded.
        assert!(may_wait(Ask::Scoped, 1, 0));
        assert!(!may_wait(Ask::Now, 2, 0));
        // The layer's own work in the title's list, even inside a draw's scope.
        assert!(!may_wait(Ask::Title, 0, 1));
        assert!(!may_wait(Ask::Scoped, 1, 1));
    }

    #[test]
    fn a_queue_before_a_dispatch_is_classed_by_the_title_first_then_the_clamp() {
        let bits = |cs: &[Cause]| cs.iter().fold(0u16, |m, &c| m | 1 << c as u8);
        assert_eq!(boundary(bits(&[Cause::Bind, Cause::TitleWait, Cause::ClampAfter])), BEFORE_TITLE);
        assert_eq!(boundary(bits(&[Cause::TitleBarrier])), BEFORE_TITLE);
        assert_eq!(boundary(bits(&[Cause::Bind, Cause::ClampAfter])), BEFORE_CLAMP);
        assert_eq!(boundary(bits(&[Cause::Bind, Cause::Twin])), BEFORE_OURS);
        assert_eq!(boundary(0), BEFORE_OURS);
    }

    #[test]
    fn a_wait_before_unrelated_dispatches_is_redundant_and_before_a_reader_of_a_write_needed() {
        let (r0, n0, u0) = (counter(REDUNDANT), counter(NEEDED), counter(UNKNOWN_BETWEEN));
        let mut t = Track::default();
        // The list's start is unknown: the first wait is not judged redundant.
        t.wait(true);
        t.dispatch(touch(0, true), false);
        assert_eq!(counter(UNKNOWN_BETWEEN) - u0, 1);
        // Reads of something else: redundant.
        t.wait(true);
        t.dispatch(touch(1000, false), false);
        assert_eq!(counter(REDUNDANT) - r0, 1);
        // Reads what the first dispatch wrote, with the redundant wait left out meanwhile: needed.
        t.wait(true);
        t.dispatch(touch(8, false), false);
        assert_eq!(counter(NEEDED) - n0, 1);
        // Two reads of one thing need no wait between them.
        t.wait(true);
        t.dispatch(touch(8, false), false);
        assert_eq!(counter(REDUNDANT) - r0, 2);
    }
}
