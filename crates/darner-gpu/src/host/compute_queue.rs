//! A second direct queue for the title's compute queues
//! (`DARNER_COMPUTE_QUEUE=1`; off by default). Ported from the port source's
//! `queues.rs` (its host graphics and compute queues), cut down to what a
//! host with one fence for every submission can carry.
//!
//! The title has one graphics queue and four compute queues; on the console
//! their work overlaps on the card. Here every submission goes to the one
//! direct queue, in order. With the switch, a submission of a title compute
//! queue that holds nothing of the layer's own (below) goes to a second
//! direct queue instead, where the card can run it beside the direct
//! queue's work sent before it.
//!
//! What stays as it was: the host fence. Behind each submission on the
//! second queue the direct queue waits for it (a GPU wait on the second
//! queue's own fence) and then signals the submission's value on the host
//! fence, so a value reached on the host fence still means that every
//! submission up to it has run, on either queue. Every CPU wait, landing,
//! copy-back, retirement and settle of flights reads that fence and needs
//! nothing new. The cost: the direct queue's work sent after a compute
//! submission waits for it (the port source's graphics queue waits only where a hazard
//! asks). The overlap is a compute submission against the direct queue's
//! work sent before it.
//!
//! When the second queue waits for the direct queue (a wait for everything
//! sent there so far: a signal of a fence of ours on the direct queue, and a
//! GPU wait for it on the second), for one of three reasons, each of the port source's
//! six where it applies here:
//! - [`WHY_MAIN`]: anything other than a plain title submission went to the
//!   direct queue since the last such wait: a submission with work of the
//!   layer's own (copies in the card's memory and their compare, steps on
//!   the card, fills beside, blocks left on the card, texture uploads,
//!   detiles, read-backs, depth twins), a submission of ours or of the
//!   title's copy queues, or any other list, tile mapping or wait the layer
//!   put on the direct queue ([`to_queue`], at every such call). the port source's
//!   `WHY_SEND`, `WHY_UNTOLD`, `WHY_SETUP` and `WHY_FETCH` all fall here:
//!   the layer's sends, which a compute submission may read, wherever they
//!   were made.
//! - [`WHY_VALUE`]: the submission passed a wait for a memory value that a
//!   flight in the air will write (the port source's `WHY_TITLE`).
//! - [`WHY_TEXTURE`]: it names a texture that a plain submission of the
//!   direct queue not yet finished names (the port source's `WHY_SHARED`, for textures:
//!   their states are moved per texture in submission order).
//!
//! Nothing is proven about the rest, so a compute submission with work of
//! the layer's own in it stays on the direct queue as before ([`Ask::kept`]).
//! What is left unordered between a plain compute submission and plain
//! direct work before it is what the title orders itself: its fence waits
//! and memory-value waits are met on the CPU before the waiting part is sent
//! (`crate::queue`), except those met by a flight in the air
//! ([`WHY_VALUE`]). A buffer or a texture reached through a view picked from
//! a heap that both write without a fence of the title's between them is
//! unordered on the console too.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::HostList;

/// Whether the title's compute queues' plain submissions run on a second
/// direct queue (`DARNER_COMPUTE_QUEUE=1`; off by default).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("DARNER_COMPUTE_QUEUE").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!(
                "the title's compute queues' plain submissions run on a second direct queue (DARNER_COMPUTE_QUEUE=1); \
                 the direct queue waits for each behind it"
            );
        }
        on
    })
}

/// The title queue type whose submissions may go to the second queue.
const TITLE_COMPUTE: u32 = 2;
/// The title queue type whose plain submissions leave the direct queue clean.
const TITLE_DIRECT: u32 = 0;

/// Why a compute submission stays on the direct queue (bits of
/// [`Ask::kept`]): steps done on the card behind the flights.
pub(crate) const KEPT_STEPS: u8 = 1;
/// Copies in the card's memory sent ahead of its lists or compared behind.
pub(crate) const KEPT_CARD: u8 = 2;
/// Fills made beside the submission, or put off to the card.
pub(crate) const KEPT_BESIDE: u8 = 4;
/// Blocks left on the card (`crate::gpu_owned`).
pub(crate) const KEPT_OWNED: u8 = 8;
/// Texture uploads in its preludes (its own or hoisted), staging buffers
/// brought up to date, detiles on the card, movie planes.
pub(crate) const KEPT_UPLOADS: u8 = 16;
/// Read-backs of textures (`crate::texback`).
pub(crate) const KEPT_BACKS: u8 = 32;
/// Depth textures with a colour twin (copied through a drawn pass).
pub(crate) const KEPT_TWINS: u8 = 64;
const KEPT_BITS: usize = 7;

/// Why the second queue waited for everything sent to the direct queue.
pub(crate) const WHY_MAIN: usize = 0;
pub(crate) const WHY_VALUE: usize = 1;
pub(crate) const WHY_TEXTURE: usize = 2;
const WHYS: usize = 3;

/// What is known of a late submission when it is sent.
#[derive(Debug)]
pub(crate) struct Ask {
    /// The list type of the title queue it was given to (`None`: ours).
    kind: Option<u32>,
    /// The flight whose bottom-of-pipe write met a wait it passed (0: none).
    after: u64,
    /// `KEPT_` bits: work of the layer's own in it.
    pub(crate) kept: u8,
    /// The host textures its lists name.
    textures: Vec<usize>,
}

impl Ask {
    /// Looks at the lists `runs` of a submission of the title queue
    /// `title` (its type, and the flight a wait it passed relies on), with
    /// `kept` found by the caller.
    pub(crate) fn new(title: Option<(u32, u64)>, mut kept: u8, runs: &[&HostList]) -> Ask {
        let mut textures = Vec::new();
        for list in runs {
            textures.extend(list.states.lock().unwrap_or_else(|e| e.into_inner()).keys().copied());
            if !list.twins.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
                kept |= KEPT_TWINS;
            }
            if list.has_prelude_uploads.load(Ordering::Relaxed) {
                kept |= KEPT_UPLOADS;
            }
            let deferred = list.deferred();
            if !deferred.texture_backs.is_empty() {
                kept |= KEPT_BACKS;
            }
            if !deferred.hoisted_uploads.is_empty() || !deferred.detiles.is_empty() {
                kept |= KEPT_UPLOADS;
            }
            for step in &deferred.copies {
                match step {
                    super::Step::Texture(_) | super::Step::Plane(..) => kept |= KEPT_UPLOADS,
                    super::Step::GpuOwned(..) => kept |= KEPT_OWNED,
                    _ => {}
                }
            }
        }
        textures.sort_unstable();
        textures.dedup();
        Ask {
            kind: title.map(|t| t.0),
            after: title.map_or(0, |t| t.1),
            kept,
            textures,
        }
    }

    fn compute(&self) -> bool {
        self.kind == Some(TITLE_COMPUTE) && self.kept == 0
    }

    fn plain_direct(&self) -> bool {
        self.kind == Some(TITLE_DIRECT) && self.kept == 0
    }
}

struct Queues {
    /// The second direct queue.
    compute: ID3D12CommandQueue,
    /// Signalled on `compute` behind each submission; the direct queue waits
    /// for it.
    done: ID3D12Fence,
    /// Signalled on the direct queue where the second waits for everything
    /// sent there.
    mark: ID3D12Fence,
    /// The direct queue (its interface pointer), for [`to_queue`].
    main: usize,
    state: Mutex<State>,
}

// SAFETY: D3D12 queues and fences are free-threaded.
unsafe impl Send for Queues {}
// SAFETY: as above.
unsafe impl Sync for Queues {}

#[derive(Default)]
struct State {
    /// The last value signalled on `done` and on `mark`.
    done: u64,
    marks: u64,
    /// The textures plain direct submissions named since the second queue
    /// last waited for everything, with the host fence value behind them.
    textures: HashMap<usize, u64>,
}

static QUEUES: OnceLock<Option<Queues>> = OnceLock::new();

/// The second queue, if it was made (`crate::cardzones` reads its clock).
#[allow(dead_code)]
pub(crate) fn queue() -> Option<ID3D12CommandQueue> {
    QUEUES.get()?.as_ref().map(|q| q.compute.clone())
}

/// Something other than a plain title submission went to the direct queue
/// since the second last waited for everything (set before it is sent).
/// The first compute submission waits.
static DIRTY: AtomicBool = AtomicBool::new(true);

/// Makes the second queue beside `main`, with the switch on (once). Without
/// it, or if it cannot be made, everything stays on `main`.
pub(crate) fn init(device: &ID3D12Device, main: &ID3D12CommandQueue) {
    if !on() {
        return;
    }
    QUEUES.get_or_init(|| {
        // SAFETY: plain object creation on a live device.
        let made = unsafe {
            (|| -> windows::core::Result<(ID3D12CommandQueue, ID3D12Fence, ID3D12Fence)> {
                let compute: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })?;
                let done: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
                let mark: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
                Ok((compute, done, mark))
            })()
        };
        match made {
            Ok((compute, done, mark)) => {
                // SAFETY: naming our own objects.
                unsafe {
                    let _ = compute.SetName(windows::core::w!("darner title compute queue"));
                }
                Some(Queues {
                    compute,
                    done,
                    mark,
                    main: main.as_raw() as usize,
                    state: Mutex::new(State::default()),
                })
            }
            Err(e) => {
                tracing::warn!(error = %e, "DARNER_COMPUTE_QUEUE=1: the second direct queue could not be made; everything stays on one queue");
                None
            }
        }
    });
}

fn queues() -> Option<&'static Queues> {
    if !on() {
        return None;
    }
    QUEUES.get().and_then(Option::as_ref)
}

/// Calls of [`to_queue`] whose work is not on the direct queue yet (their
/// [`Sending`] not dropped).
static ACTIVE: AtomicU64 = AtomicU64::new(0);

/// Held from just before the layer puts something on the direct queue to
/// just after ([`to_queue`]).
pub(crate) struct Sending(());

impl Drop for Sending {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Called before the layer puts anything on `queue` other than a late
/// submission sent through [`send`] (lists, tile mappings, waits), and the
/// result dropped right after: on the direct queue it is something a
/// compute submission sent after it may need, so the next one waits for
/// everything there. A wait of the second queue for the direct one waits
/// until no such call is half done, so none lands behind its mark unseen.
#[inline]
#[must_use]
pub(crate) fn to_queue(queue: &ID3D12CommandQueue) -> Option<Sending> {
    let q = queues()?;
    if queue.as_raw() as usize != q.main {
        return None;
    }
    ACTIVE.fetch_add(1, Ordering::SeqCst);
    DIRTY.store(true, Ordering::SeqCst);
    Some(Sending(()))
}

/// Before the mark of a wait for everything on the direct queue: what was
/// flagged so far is taken, and every call flagged before that is let end
/// (put on the queue, ahead of the mark). A call flagged after it sets the
/// flag again for the next compute submission.
fn take_dirty() {
    DIRTY.store(false, Ordering::SeqCst);
    let mut spins = 0u32;
    while ACTIVE.load(Ordering::SeqCst) != 0 {
        spins += 1;
        if spins < 64 {
            std::hint::spin_loop();
        } else {
            std::thread::yield_now();
        }
    }
}

/// Since the last frame line: compute submissions sent to the second queue,
/// of them those sent with no wait for the direct queue; its waits by
/// reason (`WHY_`); compute submissions kept on the direct queue, by
/// `KEPT_` bit; plain direct submissions; other late submissions.
static STATS: [AtomicU64; 2 + WHYS + KEPT_BITS + 2] = [const { AtomicU64::new(0) }; 2 + WHYS + KEPT_BITS + 2];
const SENT: usize = 0;
const FREE: usize = 1;
const WAITS: usize = 2;
const KEPT: usize = WAITS + WHYS;
const PLAIN: usize = KEPT + KEPT_BITS;
const OTHER: usize = PLAIN + 1;

fn count(at: usize) {
    STATS[at].fetch_add(1, Ordering::Relaxed);
}

/// Where a late submission goes and what it waits for there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Route {
    /// The direct queue; `plain`: a plain title direct submission, whose
    /// textures are remembered and which leaves the queue clean.
    Main { plain: bool },
    /// The second queue, behind everything on the direct queue if `wait`
    /// (the reason, a `WHY_` place).
    Compute { wait: Option<usize> },
}

/// The decision for `ask` ([`send`]), apart from the queues: `dirty` as
/// [`DIRTY`] was, `finished` the last flight landed, `completed` the host
/// fence's value reached, `textures` as [`State::textures`].
pub(crate) fn route(ask: &Ask, dirty: bool, finished: u64, completed: u64, textures: &HashMap<usize, u64>) -> Route {
    if !ask.compute() {
        return Route::Main { plain: ask.plain_direct() };
    }
    let wait = if dirty {
        Some(WHY_MAIN)
    } else if ask.after > finished {
        Some(WHY_VALUE)
    } else if ask.textures.iter().any(|t| textures.get(t).is_some_and(|&v| v > completed)) {
        Some(WHY_TEXTURE)
    } else {
        None
    };
    Route::Compute { wait }
}

/// Sends a late submission: `lists`, a call of `ExecuteCommandLists` from
/// each of `cuts` on, and `value` signalled on the host `fence` behind them
/// on the direct queue `main`, wherever the lists ran. With no second queue
/// this is what the caller did before.
///
/// # Safety
/// Closed lists; `fence` is the host fence and `value` the next value given
/// for it, sent in that order.
pub(crate) unsafe fn send(
    main: &ID3D12CommandQueue,
    fence: &ID3D12Fence,
    value: u64,
    lists: &[Option<ID3D12CommandList>],
    cuts: &[usize],
    ask: Option<&Ask>,
) -> windows::core::Result<()> {
    let execute = |queue: &ID3D12CommandQueue| {
        let mut from = 0;
        for &to in cuts.iter().chain([&lists.len()]) {
            // Every send through a queue runs the pre-send work first (#190).
            if from < to {
                super::before_send(queue);
                // SAFETY: the caller's closed lists.
                unsafe { queue.ExecuteCommandLists(&lists[from..to]) };
            }
            from = to;
        }
    };
    let (Some(q), Some(ask)) = (queues(), ask) else {
        if let Some(q) = queues()
            && main.as_raw() as usize == q.main
        {
            DIRTY.store(true, Ordering::Release);
        }
        execute(main);
        // SAFETY: the caller's fence and value.
        return unsafe { main.Signal(fence, value) };
    };
    if ask.kind == Some(TITLE_COMPUTE) {
        for bit in 0..KEPT_BITS {
            if ask.kept & (1 << bit) != 0 {
                count(KEPT + bit);
            }
        }
    }
    // One send at a time from the decision to the last signal: the order on
    // each queue is the order decided.
    let mut state = q.state.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: plain queries.
    let completed = unsafe { fence.GetCompletedValue() };
    let finished = super::FINISHED.load(Ordering::Acquire);
    // (Read without taking it: a direct submission leaves it as it was.)
    let dirty = DIRTY.load(Ordering::Acquire);
    match route(ask, dirty, finished, completed, &state.textures) {
        Route::Main { plain } => {
            if plain {
                count(PLAIN);
            } else {
                count(OTHER);
                DIRTY.store(true, Ordering::Release);
            }
            execute(main);
            // SAFETY: the caller's fence and value.
            let signalled = unsafe { main.Signal(fence, value) };
            if plain {
                state.textures.retain(|_, v| *v > completed);
                for &t in &ask.textures {
                    state.textures.insert(t, value);
                }
            }
            signalled
        }
        Route::Compute { wait } => {
            count(SENT);
            match wait {
                Some(why) => {
                    count(WAITS + why);
                    take_dirty();
                    state.marks += 1;
                    // SAFETY: our fence and queues.
                    unsafe {
                        main.Signal(&q.mark, state.marks)?;
                        q.compute.Wait(&q.mark, state.marks)?;
                    }
                    state.textures.clear();
                }
                None => count(FREE),
            }
            execute(&q.compute);
            state.done += 1;
            // SAFETY: our fences and queues; the caller's fence and value.
            unsafe {
                q.compute.Signal(&q.done, state.done)?;
                main.Wait(&q.done, state.done)?;
                main.Signal(fence, value)
            }
        }
    }
}

/// For the frame-rate line.
pub(crate) fn line(frames: f64) {
    if queues().is_none() {
        return;
    }
    let s: Vec<f64> = STATS.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "second direct queue per frame (DARNER_COMPUTE_QUEUE=1): {:.1} compute submissions on it, {:.1} of them beside the \
         direct queue's work (no wait), waits for everything on the direct queue: other work put there {:.1}, a memory \
         value a flight writes {:.1}, a shared texture {:.1}; compute submissions kept on the direct queue for steps on the \
         card {:.1}, copies in the card's memory {:.1}, fills beside {:.1}, blocks left on the card {:.1}, uploads {:.1}, \
         read-backs {:.1}, depth twins {:.1}; plain direct submissions {:.1}, other submissions {:.1}",
        s[SENT],
        s[FREE],
        s[WAITS + WHY_MAIN],
        s[WAITS + WHY_VALUE],
        s[WAITS + WHY_TEXTURE],
        s[KEPT],
        s[KEPT + 1],
        s[KEPT + 2],
        s[KEPT + 3],
        s[KEPT + 4],
        s[KEPT + 5],
        s[KEPT + 6],
        s[PLAIN],
        s[OTHER],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(kind: Option<u32>, kept: u8, after: u64, textures: &[usize]) -> Ask {
        Ask {
            kind,
            after,
            kept,
            textures: textures.to_vec(),
        }
    }

    /// Only the title's compute queues' submissions with nothing of the
    /// layer's own leave the direct queue.
    #[test]
    fn only_plain_compute_submissions_go_to_the_second_queue() {
        let none = HashMap::new();
        assert_eq!(route(&ask(Some(0), 0, 0, &[]), false, 0, 0, &none), Route::Main { plain: true });
        assert_eq!(route(&ask(Some(0), KEPT_CARD, 0, &[]), false, 0, 0, &none), Route::Main { plain: false });
        assert_eq!(route(&ask(Some(3), 0, 0, &[]), false, 0, 0, &none), Route::Main { plain: false });
        assert_eq!(route(&ask(None, 0, 0, &[]), false, 0, 0, &none), Route::Main { plain: false });
        for kept in [KEPT_STEPS, KEPT_CARD, KEPT_BESIDE, KEPT_OWNED, KEPT_UPLOADS, KEPT_BACKS, KEPT_TWINS] {
            assert_eq!(route(&ask(Some(2), kept, 0, &[]), false, 0, 0, &none), Route::Main { plain: false });
        }
        assert_eq!(route(&ask(Some(2), 0, 0, &[]), false, 0, 0, &none), Route::Compute { wait: None });
    }

    /// Anything else put on the direct queue, a value a flight in the air
    /// writes, a texture a direct submission not yet finished names: the
    /// second queue waits for everything.
    #[test]
    fn a_compute_submission_waits_where_anything_is_shared() {
        let mut textures = HashMap::new();
        textures.insert(0x100, 5);
        let c = |after, t: &[usize], dirty, finished, completed, textures: &HashMap<usize, u64>| {
            route(&ask(Some(2), 0, after, t), dirty, finished, completed, textures)
        };
        assert_eq!(c(0, &[], true, 0, 0, &textures), Route::Compute { wait: Some(WHY_MAIN) });
        assert_eq!(c(7, &[], false, 6, 0, &textures), Route::Compute { wait: Some(WHY_VALUE) });
        assert_eq!(c(7, &[], false, 7, 0, &textures), Route::Compute { wait: None }, "that flight has landed");
        assert_eq!(c(0, &[0x100], false, 0, 4, &textures), Route::Compute { wait: Some(WHY_TEXTURE) });
        assert_eq!(c(0, &[0x100], false, 0, 5, &textures), Route::Compute { wait: None }, "that submission has run");
        assert_eq!(c(0, &[0x200], false, 0, 0, &textures), Route::Compute { wait: None });
    }
}
