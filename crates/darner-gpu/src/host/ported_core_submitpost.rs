//! The end of a submission's preparing off the submitting thread
//! (`DARNER_PORTED_CORE_SUBMITPOST=1`; off by default, and nothing here is
//! reached when it is off).
//!
//! Without it the submitting thread, as the last step before a submission's
//! lists go to the queue, waits for the round of the heaps' records begun for
//! it (`crate::descriptor::begin_sync_heaps`), then makes the slots that
//! waited for a texture's host copy (`crate::descriptor::make_waiting`) and
//! the slots the steps done on the card fill (`card_steps::Slots`). Those are
//! slots of the host heap the card reads: they have to be written before the
//! lists run, not before they are sent. The 1440p city run with the port's
//! switches showed 0.5-4.5 ms a frame of that wait on the submitting thread
//! ("at the end ... waiting for the heaps' records"), and the thread then
//! stood again after the sending, waiting for fewer lists in the air.
//!
//! With the switch, that end is handed to a thread of its own ([`hand`]), in
//! the order the submissions come, and the queue is told to wait, ahead of the
//! submission's lists, for a fence that thread signals from the CPU once the
//! slots are written ([`Tail::queue_waits`]); the lists are sent at once. The
//! card runs nothing of the submission before its slots are as they were
//! before, so it sees the same. The same way of handing CPU work to the card's
//! turn is in use for fills on learned pages (`card_steps::put_off`).
//!
//! On the CPU the order is kept too: the next submission waits, as it takes
//! the submission lock, for every end handed before it ([`before_next`]).
//! What the handed end overlaps is the rest of the submission it belongs to:
//! the sending, noting the flight, the wait for fewer lists in the air, and
//! whatever comes before the next submission takes the lock.
//!
//! Why it cannot hold the card for ever: the round of the heaps' records runs
//! on its own thread and is waited for today with the submission lock held,
//! so it needs neither that lock nor the card; the slots are made from what
//! the title wrote, with locks of the descriptor heaps alone, and wait for no
//! queue (`crate::host::settle` waits for residency the system was asked for,
//! not for the card). A step that panics is reported and the fence is
//! signalled anyway.
//!
//! The port source has no such wait: it does not look through the title's
//! heap for records at all (its descriptors are per-draw lists, not mirrored).
//! This is the target's own end of a submission, moved, not a port of it.
use super::*;
use std::collections::VecDeque;
use std::sync::atomic::AtomicU64;
use std::sync::{Condvar, Mutex};

/// `DARNER_PORTED_CORE_SUBMITPOST=1`, read once.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("DARNER_PORTED_CORE_SUBMITPOST").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "DARNER_PORTED_CORE_SUBMITPOST=1: the wait for the heaps' records and the slots made after them are done by a \
                 thread of their own; the queue waits for it ahead of the submission's lists, the next submission on the CPU"
            );
        }
        on
    })
}

/// What the queue waits for ahead of a submission's lists: the end's fence
/// at its value.
pub(crate) struct Tail {
    fence: ID3D12Fence,
    value: u64,
}

impl Tail {
    /// `queue` runs nothing sent to it from here on before the end's work
    /// is done on the CPU. Called right before the submission's first send
    /// to `queue`.
    pub(crate) fn queue_waits(&self, queue: &ID3D12CommandQueue) {
        COUNTS[QUEUE_WAITS].fetch_add(1, Ordering::Relaxed);
        // SAFETY: a live fence, signalled from the CPU at every value handed
        // out (the worker always signals), and our queue.
        let waited = unsafe {
            if self.fence.GetCompletedValue() >= self.value {
                COUNTS[QUEUE_NOT_WAITED].fetch_add(1, Ordering::Relaxed);
                return;
            }
            let _cq = compute_queue::to_queue(queue);
            queue.Wait(&self.fence, self.value)
        };
        if let Err(e) = waited {
            fail(format_args!("a queue could not be told to wait for the end of a submission's preparing ({e})"));
        }
    }
}

struct Job {
    work: Box<dyn FnOnce() + Send>,
    value: u64,
}

struct Fence(ID3D12Fence);
// SAFETY: D3D12 fences are free-threaded.
unsafe impl Send for Fence {}
unsafe impl Sync for Fence {}

/// The ends handed and not yet taken by the worker, in the order handed.
static JOBS: Mutex<VecDeque<Job>> = Mutex::new(VecDeque::new());
static MOVED: Condvar = Condvar::new();
/// The last value handed out, under [`JOBS`]' lock.
static HANDED: AtomicU64 = AtomicU64::new(0);
/// The last value whose work is done, and its wakes.
static DONE: (Mutex<u64>, Condvar) = (Mutex::new(0), Condvar::new());

/// Since the last frame line: ends handed, microseconds of their work,
/// waits of the next submission for them and their microseconds, queue
/// waits put, those not put as the work was already done, work that
/// panicked.
static COUNTS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
const HANDS: usize = 0;
const WORK_US: usize = 1;
const NEXT_WAITS: usize = 2;
const NEXT_US: usize = 3;
const QUEUE_WAITS: usize = 4;
const QUEUE_NOT_WAITED: usize = 5;
const PANICS: usize = 6;

/// The worker's fence, the worker started with it; `None` if either could
/// not be made (the ends are then done where they were).
fn fence(device: &ID3D12Device) -> Option<&'static ID3D12Fence> {
    static FENCE: OnceLock<Option<Fence>> = OnceLock::new();
    FENCE
        .get_or_init(|| {
            // SAFETY: a plain fence of our own.
            let fence = match unsafe { device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) } {
                Ok(fence) => fence,
                Err(e) => {
                    tracing::warn!(error = %e, "DARNER_PORTED_CORE_SUBMITPOST: no fence; submissions end on the submitting thread");
                    return None;
                }
            };
            let signals = Fence(fence.clone());
            if let Err(e) = std::thread::Builder::new().name("darner-submit-end".into()).spawn(move || worker(signals)) {
                tracing::warn!(error = %e, "DARNER_PORTED_CORE_SUBMITPOST: no thread; submissions end on the submitting thread");
                return None;
            }
            Some(Fence(fence))
        })
        .as_ref()
        .map(|f| &f.0)
}

/// Hands `work`, the end of a submission's preparing, to the worker: what
/// the queue is to wait for before the submission's lists
/// ([`Tail::queue_waits`]). Without a worker `work` is done here and
/// `None` comes back.
pub(crate) fn hand(host: &Host, work: impl FnOnce() + Send + 'static) -> Option<Tail> {
    let Some(fence) = fence(&host.device) else {
        work();
        return None;
    };
    let value = {
        let mut jobs = JOBS.lock().unwrap_or_else(|e| e.into_inner());
        let value = HANDED.load(Ordering::Relaxed) + 1;
        HANDED.store(value, Ordering::Release);
        jobs.push_back(Job { work: Box::new(work), value });
        value
    };
    MOVED.notify_one();
    COUNTS[HANDS].fetch_add(1, Ordering::Relaxed);
    Some(Tail { fence: fence.clone(), value })
}

/// Every end handed so far is done on the CPU when this returns. Called by a
/// submission as it takes the submission lock, before anything of it looks
/// at or writes the heaps' slots, so that on the CPU it comes after the ends
/// of those before it, as it did when they ended on this thread.
pub(crate) fn before_next() {
    let handed = HANDED.load(Ordering::Acquire);
    if handed == 0 {
        return;
    }
    let mut done = DONE.0.lock().unwrap_or_else(|e| e.into_inner());
    if *done >= handed {
        return;
    }
    let began = std::time::Instant::now();
    let _waiting = crate::timeline::span("submit: waiting for the end of the submission before");
    while *done < handed {
        done = DONE.1.wait(done).unwrap_or_else(|e| e.into_inner());
    }
    drop(done);
    COUNTS[NEXT_WAITS].fetch_add(1, Ordering::Relaxed);
    COUNTS[NEXT_US].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
}

fn worker(signals: Fence) {
    crate::cores::keep_on_fast_cores("darner-submit-end");
    // (The submitting thread and the card wait for it.)
    let mut priority = crate::cores::Priority::new();
    loop {
        let job = {
            let mut jobs = JOBS.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(job) = jobs.pop_front() {
                    break job;
                }
                jobs = MOVED.wait(jobs).unwrap_or_else(|e| e.into_inner());
            }
        };
        priority.keep();
        let began = std::time::Instant::now();
        let Job { work, value } = job;
        {
            let _ending = crate::timeline::span("the end of a submission's preparing");
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).is_err() {
                COUNTS[PANICS].fetch_add(1, Ordering::Relaxed);
                tracing::warn!(value, "the end of a submission's preparing failed: the card runs its lists anyway");
            }
        }
        // (What the work wrote is out to memory before the card is let go.)
        std::sync::atomic::fence(Ordering::SeqCst);
        // SAFETY: our fence. Always signalled: the queue waits for it.
        let _ = unsafe { signals.0.Signal(value) };
        COUNTS[WORK_US].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
        *DONE.0.lock().unwrap_or_else(|e| e.into_inner()) = value;
        DONE.1.notify_all();
    }
}

/// The frame line's part (when on).
pub(crate) fn line(frames: f64) {
    if !on() {
        return;
    }
    let [hands, work_us, next_waits, next_us, queue_waits, not_waited, panics] =
        COUNTS.each_ref().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames);
    tracing::info!(
        "DARNER_PORTED_CORE_SUBMITPOST per frame: {hands:.1} ends of submissions handed to their thread, {:.2} ms of work there \
         (the heaps' records waited for, slots made); the next submission waited for them {next_waits:.1} times, {:.2} ms; \
         {queue_waits:.1} queue waits asked, {not_waited:.1} of them not put (already done); {panics:.0} failed",
        work_us / 1e3,
        next_us / 1e3,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The card runs nothing behind the wait before the handed work is
    /// done: a copy sent at once, behind the wait, reads what the work
    /// wrote later; and the next submission's wait finds the work done.
    #[test]
    fn the_queue_waits_for_the_handed_end() {
        let host = host().expect("D3D12 device required for the submission end test");
        // SAFETY: test-owned buffers; every command finishes before they are read.
        unsafe {
            let (source, data) = host.upload_buffer(4096).unwrap();
            let (readback, result) = host.shared_buffer(4096).unwrap();
            let (allocator, list) = host.make_prelude().unwrap();
            let done: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            for round in 1..=3u8 {
                std::ptr::write_bytes(data, 0, 4096);
                let at = data as usize;
                let tail = hand(host, move || {
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    // SAFETY: the test's mapped upload buffer, alive until the test ends.
                    std::ptr::write_bytes(at as *mut u8, round, 4096);
                })
                .expect("a worker for the ends of submissions");
                allocator.Reset().unwrap();
                list.Reset(&allocator, None).unwrap();
                list.CopyBufferRegion(&readback, 0, &source, 0, 4096);
                list.Close().unwrap();
                tail.queue_waits(&host.queue);
                host.queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                host.queue.Signal(&done, u64::from(round)).unwrap();
                before_next();
                assert!(*DONE.0.lock().unwrap() >= tail.value);
                done.SetEventOnCompletion(u64::from(round), HANDLE::default()).unwrap();
                let got = std::slice::from_raw_parts(result, 4096);
                assert!(got.iter().all(|&b| b == round), "round {round}: the copy ran before the handed work");
            }
        }
    }

    /// Ends handed together are done in the order handed.
    #[test]
    fn ends_run_in_the_order_handed() {
        let host = host().expect("D3D12 device required for the submission end test");
        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let mut tails = Vec::new();
        for i in 0..8u32 {
            let seen = seen.clone();
            tails.push(hand(host, move || seen.lock().unwrap().push(i)).expect("a worker"));
        }
        before_next();
        assert_eq!(*seen.lock().unwrap(), (0..8).collect::<Vec<_>>());
        assert!(tails.windows(2).all(|w| w[0].value < w[1].value));
    }
}
