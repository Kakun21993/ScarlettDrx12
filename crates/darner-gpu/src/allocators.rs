//! Host command allocators shared by the lists a thread records one after
//! another in a frame (`DARNER_SHARED_ALLOCATORS=1`; off: every host list
//! and every prelude keeps an allocator of its own and resets it with
//! itself, as before). Ported from the port source's `*-gpu/src/allocators.rs`
//! (the port source itself always records this way).
//!
//! D3D12's rules: an allocator backs any number of lists, but only one of
//! them may be recording at a time; it may be reset only once the card
//! runs no list recorded from it; a list may be reset onto any allocator of
//! its type once it is closed, its earlier submission still running or
//! not. Its memory grows with what is recorded and is reused, not given
//! back, at its reset.
//!
//! So an allocator is taken by a thread for the frame (`crate::queue`'s
//! presents) it is taken in, and every list that thread opens in that frame
//! records from it while no other list is recording from it (a second list
//! the thread has open at the same time takes a second allocator). Each
//! list opened on it holds a [`Lease`] until its recording is done with:
//! the list is opened again (its submission has finished by then), given
//! back once its flight has landed, or dropped. When the frame has moved on
//! and every lease is back, the allocator is reset and kept for the next
//! thread that needs one. The lists the card may still run hold their
//! leases, and only those: that is what keeps an allocator from being reset
//! under them, whichever thread recorded, submitted or landed them.
//!
//! What it saves: a host list's reset was an allocator reset and a list
//! reset, on the thread that landed it, for every list and every prelude
//! (one per submitted list, on the submitting thread); now an allocator is
//! reset once a frame at most, and a host list carries no allocator of its
//! own (each pair cost the driver some 2.9 MB at creation).

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;

/// Whether host lists and preludes record on shared allocators
/// (`DARNER_SHARED_ALLOCATORS=1`), read once: lists made before and after
/// must not mix.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("DARNER_SHARED_ALLOCATORS").is_none_or(|v| v != "0");
        if on {
            tracing::info!(
                "host lists record on per-thread shared command allocators; landed lists are reset on a thread of their own (DARNER_SHARED_ALLOCATORS)"
            );
        }
        on
    })
}

/// The kinds of allocator: for direct lists and for copy lists.
/// (the port source: both host queues run direct lists, `crate::queues::COMPUTE_TYPE`;
/// copy lists are the copy queue's.)
pub(crate) const DIRECT: usize = 0;
pub(crate) const COPY: usize = 1;
const KINDS: [D3D12_COMMAND_LIST_TYPE; 2] = [D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_LIST_TYPE_COPY];

/// One allocator and what it is used for.
struct Pooled {
    allocator: ID3D12CommandAllocator,
    kind: usize,
    state: Mutex<State>,
}

// SAFETY: D3D12 allocators may be used from any thread; every use of this
// one (a list opened on it, its reset) is claimed under `state` first, so
// two threads never use it at once.
unsafe impl Send for Pooled {}
// SAFETY: as above.
unsafe impl Sync for Pooled {}

#[derive(Default)]
struct State {
    /// Leases out: lists recorded from it since its reset whose recording
    /// is not done with.
    leases: u32,
    /// One of those lists is recording.
    recording: bool,
    /// In a thread's allocators for the frame ([`Taken`]): lists may still
    /// be opened on it.
    taken: bool,
    /// The last frame a list was opened on it, for the counts.
    frame: u64,
}

impl Drop for Pooled {
    fn drop(&mut self) {
        COUNTS[ALIVE].fetch_sub(1, Relaxed);
    }
}

/// What a list holds of the allocator it was opened on, until its recording
/// is done with: dropped, it gives the allocator back.
pub(crate) struct Lease {
    pooled: Arc<Pooled>,
    /// The list is recording (opened and not closed yet).
    recording: AtomicBool,
}

impl Lease {
    /// The list was closed: the allocator may take another list.
    pub(crate) fn closed(&self) {
        if self.recording.swap(false, Relaxed) {
            lock(&self.pooled).recording = false;
        }
    }

    /// The allocator the list records from (to reset the list onto the same
    /// one, as after a failed close).
    pub(crate) fn allocator(&self) -> &ID3D12CommandAllocator {
        &self.pooled.allocator
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = lock(&self.pooled);
        if *self.recording.get_mut() {
            state.recording = false;
        }
        state.leases -= 1;
        if state.leases == 0 && !state.taken {
            drop(state);
            free(self.pooled.clone());
        }
    }
}

fn lock(pooled: &Pooled) -> std::sync::MutexGuard<'_, State> {
    pooled.state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Allocators reset, with no list recorded from them, by kind.
static FREE: Mutex<[Vec<Arc<Pooled>>; 2]> = Mutex::new([Vec::new(), Vec::new()]);

/// Resets an allocator no lease and no thread holds and keeps it for reuse.
/// (Nothing else can reach it: no thread takes it, no list is on it.)
fn free(pooled: Arc<Pooled>) {
    // SAFETY: every list recorded from it since its reset gave its lease
    // back: none is recording, and none the card may still run.
    if let Err(e) = unsafe { pooled.allocator.Reset() } {
        crate::host::fail(format_args!("a shared host command allocator did not reset ({e})"));
    }
    COUNTS[RESET].fetch_add(1, Relaxed);
    let kind = pooled.kind;
    FREE.lock().unwrap_or_else(|e| e.into_inner())[kind].push(pooled);
}

/// A thread's allocators for the frame, by kind.
struct Taken {
    frame: u64,
    by_kind: [Vec<Arc<Pooled>>; 2],
}

/// Consumes `items` and leaves the vector's allocation for the next frame.
fn drain_preserving_capacity<T>(items: &mut Vec<T>, mut consume: impl FnMut(T)) {
    for item in items.drain(..) {
        consume(item);
    }
}

impl Taken {
    /// The frame moved on (or the thread ends): its allocators take no
    /// more lists, and those with no lease out are reset.
    fn let_go(&mut self) {
        for kind in &mut self.by_kind {
            drain_preserving_capacity(kind, |pooled| {
                let mut state = lock(&pooled);
                state.taken = false;
                if state.leases == 0 {
                    drop(state);
                    free(pooled);
                }
            });
        }
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        self.let_go();
    }
}

thread_local! {
    static TAKEN: RefCell<Taken> = const { RefCell::new(Taken { frame: 0, by_kind: [Vec::new(), Vec::new()] }) };
}

/// Opens a list on an allocator of `kind` of this thread's (`with` resets a
/// list onto it, or makes one on it): the lease it holds, and what `with`
/// gave.
fn open_with<T>(
    kind: usize,
    with: impl FnOnce(&ID3D12CommandAllocator) -> windows::core::Result<T>,
) -> windows::core::Result<(Lease, T)> {
    let frame = crate::queue::presented();
    let pooled = TAKEN
        .try_with(|taken| -> windows::core::Result<Arc<Pooled>> {
            let mut taken = taken.borrow_mut();
            if taken.frame != frame {
                taken.let_go();
                taken.frame = frame;
            }
            let found = taken.by_kind[kind].iter().find(|p| claim(p, frame)).cloned();
            match found {
                Some(p) => Ok(p),
                None => {
                    let p = take(kind, true)?;
                    claim(&p, frame);
                    taken.by_kind[kind].push(p.clone());
                    Ok(p)
                }
            }
        })
        .unwrap_or_else(|_| {
            // The thread is ending: one allocator for this list alone.
            let p = take(kind, false)?;
            claim(&p, frame);
            Ok(p)
        })?;
    // (Dropped on an error below: the allocator is given back.)
    let lease = Lease { pooled, recording: AtomicBool::new(true) };
    COUNTS[LISTS].fetch_add(1, Relaxed);
    let made = with(&lease.pooled.allocator)?;
    Ok((lease, made))
}

/// Claims `pooled` for a list to record on, if none is recording on it.
fn claim(pooled: &Pooled, frame: u64) -> bool {
    let mut state = lock(pooled);
    if state.recording {
        return false;
    }
    state.recording = true;
    state.leases += 1;
    if state.frame != frame {
        state.frame = frame;
        COUNTS[USED].fetch_add(1, Relaxed);
    }
    true
}

/// A reset allocator of `kind`, kept or made, taken by a thread (`taken`)
/// or by one list alone.
fn take(kind: usize, taken: bool) -> windows::core::Result<Arc<Pooled>> {
    let kept = FREE.lock().unwrap_or_else(|e| e.into_inner())[kind].pop();
    let pooled = match kept {
        Some(p) => p,
        None => {
            let Some(host) = crate::host::host() else {
                return Err(windows::core::Error::from(windows::Win32::Foundation::E_FAIL));
            };
            // The port source: host objects made are counted by what they are.
            crate::made::at(if kind == COPY { "copy command allocator" } else { "command allocator" }, 0);
            // SAFETY: plain object creation.
            let allocator: ID3D12CommandAllocator = unsafe { host.device.CreateCommandAllocator(KINDS[kind]) }?;
            COUNTS[ALIVE].fetch_add(1, Relaxed);
            Arc::new(Pooled { allocator, kind, state: Mutex::default() })
        }
    };
    lock(&pooled).taken = taken;
    Ok(pooled)
}

/// Opens the closed list `list`, of `kind`, for recording on one of this
/// thread's allocators: the lease it holds until its recording is done
/// with. The list's earlier submission need not have finished.
pub(crate) fn open(kind: usize, list: &ID3D12GraphicsCommandList) -> windows::core::Result<Lease> {
    // SAFETY: a closed list of ours, onto an allocator of its type no other
    // list is recording on.
    open_with(kind, |allocator| unsafe { list.Reset(allocator, None) }).map(|(lease, ())| lease)
}

/// As [`open`], on an allocator of its own (a retry after the shared one
/// ran out of memory): it is reset once the list gives its lease back.
pub(crate) fn open_alone(kind: usize, list: &ID3D12GraphicsCommandList) -> windows::core::Result<Lease> {
    let pooled = take(kind, false)?;
    claim(&pooled, crate::queue::presented());
    let lease = Lease { pooled, recording: AtomicBool::new(true) };
    COUNTS[LISTS].fetch_add(1, Relaxed);
    // SAFETY: a closed list of ours, onto a reset allocator only it uses.
    unsafe { list.Reset(&lease.pooled.allocator, None) }?;
    Ok(lease)
}

/// A new list of `kind`, open for recording on one of this thread's
/// allocators, and its lease.
pub(crate) fn create(kind: usize, device: &ID3D12Device) -> windows::core::Result<(Lease, ID3D12GraphicsCommandList)> {
    // SAFETY: plain object creation, on an allocator of its type no other
    // list is recording on.
    open_with(kind, |allocator| unsafe { device.CreateCommandList(0, KINDS[kind], allocator, None) })
}

/// A new list of `kind`, closed, on no allocator ([`open`] opens it).
pub(crate) fn closed_list(kind: usize, device: &ID3D12Device) -> windows::core::Result<ID3D12GraphicsCommandList> {
    use windows::core::Interface;
    // SAFETY: plain object creation.
    unsafe { device.cast::<ID3D12Device4>()?.CreateCommandList1(0, KINDS[kind], D3D12_COMMAND_LIST_FLAG_NONE) }
}

const USED: usize = 0;
const RESET: usize = 1;
const LISTS: usize = 2;
const SKIPPED: usize = 3;
const ALIVE: usize = 4;
/// Since the last report: allocators a list was opened on in a frame
/// (counted once a frame each), allocator resets, lists opened on them,
/// host lists a submission did not send as they held nothing
/// ([`skipped`], from the port source); and allocators alive.
static COUNTS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// A submission did not send a host list: it was given back with nothing
/// recorded since (a title list submitted again with no reset). From the port source.
#[allow(dead_code)]
pub(crate) fn skipped() {
    COUNTS[SKIPPED].fetch_add(1, Relaxed);
}

/// Since the last report (diagnostics): host lists sent that hold no work
/// by `crate::host::HostList::untouched` (no draw, dispatch, copy, clear,
/// texture state or bottom-of-pipe write; barriers on no texture and state
/// alone do not count). From the port source.
#[cfg(feature = "diagnostics")]
static UNTOUCHED: AtomicU64 = AtomicU64::new(0);

/// A host list with no work by that measure was sent (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn sent_untouched() {
    UNTOUCHED.fetch_add(1, Relaxed);
}

/// The frame line: the shared allocators' counts with the switch on, and
/// The port source's counts of host lists not sent / sent with no work (debug level).
pub(crate) fn line(frames: f64) {
    let skipped = COUNTS[SKIPPED].swap(0, Relaxed);
    #[cfg(feature = "diagnostics")]
    let untouched = format!(
        "; host lists sent that hold no work (no draw, dispatch, copy, clear, texture state or bottom-of-pipe write) {:.1}",
        UNTOUCHED.swap(0, Relaxed) as f64 / frames
    );
    #[cfg(not(feature = "diagnostics"))]
    let untouched = "";
    tracing::debug!("host lists not sent as they held nothing a frame: {:.1}{untouched}", skipped as f64 / frames);
    if !on() {
        return;
    }
    let [used, reset, lists] = [USED, RESET, LISTS].map(|i| COUNTS[i].swap(0, Relaxed));
    let free = FREE.lock().unwrap_or_else(|e| e.into_inner()).iter().map(Vec::len).sum::<usize>();
    tracing::info!(
        "shared command allocators a frame: {:.1} recorded into, {:.1} lists opened on them ({:.1} an allocator), {:.1} reset; \
         {} alive, {free} of them reset and free (DARNER_SHARED_ALLOCATORS)",
        used as f64 / frames,
        lists as f64 / frames,
        lists as f64 / used.max(1) as f64,
        reset as f64 / frames,
        COUNTS[ALIVE].load(Relaxed),
    );
}

/// Landed host lists waiting for the thread that resets them
/// ([`hand_landed`]), and the wake for it.
static LANDED: Mutex<Landed> = Mutex::new(Landed(Vec::new()));

/// Landed flights' host lists and their orders.
struct Landed(Vec<(Vec<crate::list::Detached>, Vec<usize>)>);

// SAFETY: as `crate::host`'s line they come from: D3D12 objects
// (free-threaded) and host lists nothing records into; touched under the
// lock.
unsafe impl Send for Landed {}
static LANDED_MOVED: std::sync::Condvar = std::sync::Condvar::new();

/// With the switch: landed flights' host lists go to a thread of their own
/// (`darner-land-lists`, the port source's `*-land`) that resets them and gives them
/// to the idle pool, off the submitting, relay and helper threads. Gives
/// them back if there is no such thread (the caller resets them itself).
pub(crate) fn hand_landed(
    landed: Vec<(Vec<crate::list::Detached>, Vec<usize>)>,
) -> Result<(), Vec<(Vec<crate::list::Detached>, Vec<usize>)>> {
    static UP: OnceLock<bool> = OnceLock::new();
    let up = *UP.get_or_init(|| match std::thread::Builder::new().name("darner-land-lists".into()).spawn(lander) {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!(error = %e, "no thread to reset landed host lists: the threads that land them do");
            false
        }
    });
    if !up {
        return Err(landed);
    }
    if landed.is_empty() {
        return Ok(());
    }
    LANDED.lock().unwrap_or_else(|e| e.into_inner()).0.extend(landed);
    LANDED_MOVED.notify_one();
    Ok(())
}

/// The thread of [`hand_landed`]: it is the only one that takes from
/// [`LANDED`], so nothing is given back twice. It never ends; the process
/// ends it.
fn lander() {
    loop {
        let landed = {
            let mut landed = LANDED.lock().unwrap_or_else(|e| e.into_inner());
            while landed.0.is_empty() {
                landed = LANDED_MOVED.wait(landed).unwrap_or_else(|e| e.into_inner());
            }
            std::mem::take(&mut landed.0)
        };
        let _resetting = crate::timeline::span("land-lists: landed lists reset and given back");
        for (lists, order) in landed {
            crate::list::recycle(lists, &order);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::Interface;

    #[test]
    fn draining_allocators_keeps_the_per_kind_vector_allocation() {
        let mut allocators = Vec::with_capacity(8);
        allocators.extend([1, 2, 3]);
        let allocation = allocators.as_ptr();
        let capacity = allocators.capacity();
        let mut released = Vec::new();

        drain_preserving_capacity(&mut allocators, |allocator| released.push(allocator));

        assert_eq!(released, [1, 2, 3]);
        assert!(allocators.is_empty());
        assert_eq!(allocators.as_ptr(), allocation);
        assert_eq!(allocators.capacity(), capacity);
    }

    /// Lists a thread opens one after another share an allocator; one opened
    /// while another records takes a second; an allocator is reset only once
    /// every lease on it is back and no thread holds it.
    #[test]
    fn lists_in_turn_share_an_allocator_and_leases_keep_it() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let (a, list_a) = create(DIRECT, &host.device).expect("list a");
        // SAFETY: our open list.
        unsafe { list_a.Close() }.expect("close a");
        a.closed();
        let list_b = closed_list(DIRECT, &host.device).expect("list b");
        let b = open(DIRECT, &list_b).expect("open b");
        assert_eq!(a.allocator().as_raw(), b.allocator().as_raw(), "a list opened after a close takes the same allocator");
        let list_c = closed_list(DIRECT, &host.device).expect("list c");
        let c = open(DIRECT, &list_c).expect("open c");
        assert_ne!(b.allocator().as_raw(), c.allocator().as_raw(), "a list opened while another records takes another");
        // SAFETY: our open lists.
        unsafe {
            list_b.Close().expect("close b");
            list_c.Close().expect("close c");
        }
        b.closed();
        c.closed();
        {
            let state = lock(&a.pooled);
            assert_eq!(state.leases, 2);
            assert!(state.taken && !state.recording);
        }
        drop((a, b, c));
        // Still the thread's for the frame: not reset until it lets go.
        assert!(TAKEN.with(|t| t.borrow().by_kind[DIRECT].len()) >= 2);
        let reset_before = COUNTS[RESET].load(Relaxed);
        TAKEN.with(|t| t.borrow_mut().let_go());
        assert!(COUNTS[RESET].load(Relaxed) >= reset_before + 2);
        // A list alone (as after running out of memory) gives its allocator
        // back, reset, when its lease goes.
        let list_d = closed_list(DIRECT, &host.device).expect("list d");
        let d = open_alone(DIRECT, &list_d).expect("open d");
        // SAFETY: our open list.
        unsafe { list_d.Close() }.expect("close d");
        d.closed();
        let reset_before = COUNTS[RESET].load(Relaxed);
        drop(d);
        assert!(COUNTS[RESET].load(Relaxed) > reset_before);
    }
}
