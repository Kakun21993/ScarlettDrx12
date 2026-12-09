//! The copy-queue relay (`DARNER_PORTED_CORE_UPLOAD=1`; off by default, and
//! nothing here is reached when it is off).
//!
//! Ported from the port source's `host.rs`: `CopyUp`/`CopyRef`, `copy_runs`,
//! `Host::copy_list`, `Host::copy_send`, `Host::behind_copies`,
//! `Host::small_send` / `Host::small_and_heap_send` and the open-use step of
//! its `Host::submit`. This is how bytes the title's CPU wrote reach the
//! copies whose card buffer is the layer's own (`crate::shadow`'s kinds of
//! `DARNER_PORTED_OWNED`): they are not found by a write watch, snapshotted,
//! compared or sent as dirty pages of a host copy. The bytes are taken once,
//! at the title's own event for them, into upload memory (`crate::staging`):
//!
//! - the title's graphics heap fed as one buffer in the card's memory
//!   (`crate::heapfeed`: an announcement of a range written);
//! - a buffer object's bytes and a taken buffer's (`crate::bufobj`,
//!   `crate::wcheap`, `crate::shadow::owned_sends`: a write lock's close,
//!   initial data, a use under an open lock).
//!
//! Ahead of every host submission ([`ahead`]) what was queued so far goes to
//! a copy queue of the relay's own, in the order the bytes were taken
//! ([`copy_send`]); every list sent to another queue from then on runs
//! behind those copies ([`behind_copies`], called where every queue is sent
//! lists: `super::before_send`). The copy queue's fence is signalled only
//! there, so one submission's sends of every class take one signal, and a
//! queue is told to wait only where the fence has not reached the value yet.
//!
//! What the relay rests on is the title's own rule, as on the console: a CPU
//! write into such memory is seen by all GPU work that has not run, so the
//! title keeps lists still to run from depending on the bytes as they were.
//! The copies therefore order no queue against work sent before them.
//!
//! A readback object's bytes (`crate::copyback`) stay on the drawing queue,
//! behind what shaders of earlier submissions wrote, as in the port source.
//!
//! The destinations are buffers made in the common state that no list of
//! ours moves by a barrier: they promote to a copy destination on the copy
//! queue and decay when its list has run.
//!
//! The pieces' sends and the tile mappings they wait for (the port source's
//! `Host::pieces_send`, `Host::tiles_send`, `Host::copies_behind_tiles`) are
//! in `super::ported_core_pieces` (`DARNER_PORTED_CORE_PIECES=1`), on this
//! relay ([`CopyClass::Pieces`]). The port source's one list for several runs (a
//! global enhanced barrier between them) is left out: each run is a list
//! and a call of its own, which is its fallback and orders the same.
use super::*;
use std::sync::atomic::AtomicBool;

/// `DARNER_PORTED_CORE_UPLOAD=1`, read once.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("DARNER_PORTED_CORE_UPLOAD").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "DARNER_PORTED_CORE_UPLOAD=1: the copy-queue relay is on: the fed graphics heap's, buffer objects' and taken \
                 buffers' bytes go up on a copy queue ahead of each submission, and every queue runs behind them"
            );
        }
        on
    })
}

/// What a copy on the copy queue carries (for the counts only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum CopyClass {
    /// The fed graphics heap (`crate::heapfeed`).
    Heap = 0,
    /// A buffer object's bytes (`crate::bufobj`, `crate::shadow::owned_sends`).
    Object = 1,
    /// A taken buffer's bytes (`crate::wcheap`, `crate::shadow::owned_sends`).
    Taken = 2,
    /// Pieces' bytes (`crate::pieces`, `super::ported_core_pieces`).
    Pieces = 3,
}

/// How many [`CopyClass`]es there are.
const COPY_CLASSES: usize = 4;

/// A copy the copy queue makes ([`copy_send`]): `len` bytes from `offset`
/// of upload buffer `from` to offset `at` of buffer `to` in the card's
/// memory.
#[allow(dead_code)]
pub(crate) struct CopyUp {
    pub(crate) class: CopyClass,
    pub(crate) to: ID3D12Resource,
    pub(crate) from: ID3D12Resource,
    pub(crate) offset: u64,
    pub(crate) at: u64,
    pub(crate) len: u64,
}

/// [`CopyUp`] borrowed, so that a caller sends without a count taken on
/// each buffer per copy.
pub(crate) struct CopyRef<'a> {
    pub(crate) class: CopyClass,
    pub(crate) to: &'a ID3D12Resource,
    pub(crate) from: &'a ID3D12Resource,
    pub(crate) offset: u64,
    pub(crate) at: u64,
    pub(crate) len: u64,
}

/// Disjoint ranges `[from, to)` of one buffer by their start, those that
/// touch joined.
#[derive(Default)]
struct Spans(std::collections::BTreeMap<u64, u64>);

impl Spans {
    /// Whether one range holds all of `[from, to)`.
    fn covers(&self, from: u64, to: u64) -> bool {
        self.0.range(..=from).next_back().is_some_and(|(_, &end)| end >= to)
    }

    /// Whether a range shares a byte with `[from, to)`.
    fn meets(&self, from: u64, to: u64) -> bool {
        self.0.range(..to).next_back().is_some_and(|(_, &end)| end > from)
    }

    fn add(&mut self, mut from: u64, mut to: u64) {
        if let Some((&a, &b)) = self.0.range(..=from).next_back()
            && b >= from
        {
            from = a;
            to = to.max(b);
        }
        let inside: Vec<u64> = self.0.range(from..=to).map(|(&a, _)| a).collect();
        for a in inside {
            if let Some(b) = self.0.remove(&a) {
                to = to.max(b);
            }
        }
        self.0.insert(from, to);
    }
}

/// The copies (destination, offset there, bytes) in the order they were
/// taken, as the copy queue's runs: indices, in order. The same bytes are
/// the same offsets of the same buffer (the destinations are buffers of
/// their own: no two alias). A copy all of whose bytes later copies write is
/// left out (those hold later bytes); a copy that writes a byte an earlier
/// copy of the run writes begins the next run, which the queue runs after
/// it. A copy of no bytes is left out.
fn copy_runs(copies: &[(usize, u64, u64)]) -> Vec<Vec<usize>> {
    use std::collections::HashMap;
    if copies.len() == 1 {
        return if copies[0].2 == 0 { Vec::new() } else { vec![vec![0]] };
    }
    let mut later: HashMap<usize, Spans> = HashMap::new();
    let mut kept = vec![false; copies.len()];
    for (i, &(to, at, len)) in copies.iter().enumerate().rev() {
        if len == 0 {
            continue;
        }
        let later = later.entry(to).or_default();
        let end = at.saturating_add(len);
        if !later.covers(at, end) {
            kept[i] = true;
            later.add(at, end);
        }
    }
    let mut runs: Vec<Vec<usize>> = Vec::new();
    let mut run: HashMap<usize, Spans> = HashMap::new();
    for (i, &(to, at, len)) in copies.iter().enumerate().filter(|(i, _)| kept[*i]) {
        let end = at.saturating_add(len);
        if runs.is_empty() || run.get(&to).is_some_and(|s| s.meets(at, end)) {
            runs.push(Vec::new());
            run.clear();
        }
        run.entry(to).or_default().add(at, end);
        if let Some(last) = runs.last_mut() {
            last.push(i);
        }
    }
    runs
}

/// A list of the copy queue's and its allocator, kept to be used again once
/// the copy queue's fence has reached `after`.
struct Kept {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    after: u64,
}

/// The copy queue and what orders the other queues behind it, under one
/// lock: a send and a queue's going behind it never interleave.
struct Relay {
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    /// The last value signalled on `fence`.
    sent: u64,
    /// Whether lists went to the copy queue since the last signal.
    unsignalled: bool,
    /// Per queue lists are sent to (by its address; the host's queues live
    /// as long as the process), the value of `fence` it was told to wait
    /// for last.
    waited: Vec<(usize, u64)>,
    free: Vec<Kept>,
}

// SAFETY: free-threaded D3D12 objects, all used under RELAY's lock.
unsafe impl Send for Relay {}

/// None: not asked for yet. Some(None): the host gave no copy queue.
static RELAY: Mutex<Option<Option<Relay>>> = Mutex::new(None);

/// Whether anything was ever sent to the copy queue: until then a queue has
/// nothing to go behind ([`behind_copies`] asks with one load).
static EVER: AtomicBool = AtomicBool::new(false);

/// Since the last frame line: per [`CopyClass`], the copies the copy queue
/// was sent and their bytes; then its lists (each an `ExecuteCommandLists`
/// call of its own), its fence signals, the times a queue went behind the
/// copies, those of them with a wait put on the queue, and the readback
/// objects' sends on the drawing queue and their bytes.
static COUNTS: [AtomicU64; 2 * COPY_CLASSES + 6] = [const { AtomicU64::new(0) }; 2 * COPY_CLASSES + 6];
const LISTS: usize = 2 * COPY_CLASSES;
const SIGNALS: usize = LISTS + 1;
const BEHIND: usize = LISTS + 2;
const WAITS: usize = LISTS + 3;
const READBACKS: usize = LISTS + 4;

fn count(at: usize, n: u64) {
    COUNTS[at].fetch_add(n, Ordering::Relaxed);
}

fn make_relay(device: &ID3D12Device) -> Option<Relay> {
    // SAFETY: plain object creation.
    let made = unsafe {
        (|| -> windows::core::Result<Relay> {
            Ok(Relay {
                queue: device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_COPY, ..Default::default() })?,
                fence: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
                sent: 0,
                unsignalled: false,
                waited: Vec::new(),
                free: Vec::new(),
            })
        })()
    };
    match made {
        Ok(relay) => {
            name(&relay.queue, || "ours: the copy-queue relay".into());
            hang_watch::start();
            Some(relay)
        }
        Err(e) => {
            tracing::warn!(error = %e, "DARNER_PORTED_CORE_UPLOAD: no copy queue");
            None
        }
    }
}

impl Relay {
    /// A list of the copy queue's, reset and open: one whose last run the
    /// queue has finished, or a new one.
    fn list(&mut self, device: &ID3D12Device) -> windows::core::Result<Kept> {
        // SAFETY: a plain query; a kept list's last run finished (its value
        // was reached); a new one is closed until reset here.
        unsafe {
            let done = self.fence.GetCompletedValue();
            let kept = match self.free.iter().position(|k| k.after <= done) {
                Some(i) => self.free.swap_remove(i),
                None => {
                    let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
                    let list: ID3D12GraphicsCommandList =
                        device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
                    list.Close()?;
                    Kept { allocator, list, after: 0 }
                }
            };
            kept.allocator.Reset()?;
            kept.list.Reset(&kept.allocator, None)?;
            Ok(kept)
        }
    }
}

/// Ahead of a submission's lists: `copies` go to the copy queue in the order
/// given, which is the order their bytes were taken ([`copy_runs`]: a copy
/// all of whose bytes later ones write is left out; each run is a list of
/// its own and an `ExecuteCommandLists` call of its own, in order, its
/// copies writing no byte another copy of the run writes; a byte two runs
/// write is written by the later run last, the calls finishing in order on
/// the queue). Within a run the copies are sorted by where they go and
/// those that follow one another in both buffers are one copy. The copy
/// queue's fence is signalled behind them where the next queue goes behind
/// them ([`behind_copies`]). What the lists read and write (the upload
/// buffers and the destinations) is the caller's to keep until the
/// submission whose lists follow has finished.
#[allow(dead_code)]
pub(crate) fn copy_send(host: &Host, copies: &[CopyUp]) {
    let refs: Vec<CopyRef<'_>> = copies
        .iter()
        .map(|c| CopyRef { class: c.class, to: &c.to, from: &c.from, offset: c.offset, at: c.at, len: c.len })
        .collect();
    copy_send_refs(host, &refs);
}

/// [`copy_send`] of borrowed copies.
pub(crate) fn copy_send_refs(host: &Host, copies: &[CopyRef<'_>]) {
    if copies.is_empty() {
        return;
    }
    let spans: Vec<(usize, u64, u64)> = copies.iter().map(|c| (c.to.as_raw() as usize, c.at, c.len)).collect();
    let mut runs = copy_runs(&spans);
    if runs.is_empty() {
        return;
    }
    let mut guard = RELAY.lock().unwrap_or_else(|e| e.into_inner());
    let Some(relay) = guard.get_or_insert_with(|| make_relay(&host.device)).as_mut() else {
        fail(format_args!("DARNER_PORTED_CORE_UPLOAD: copies for the card with no copy queue"));
    };
    let mut local = [0u64; 2 * COPY_CLASSES];
    for run in &mut runs {
        // (Disjoint within a run: their order there is free.)
        if run.len() > 2 {
            run.sort_unstable_by_key(|&i| {
                let c = &copies[i];
                (c.to.as_raw() as usize, c.from.as_raw() as usize, c.at)
            });
        }
        // SAFETY: the list's last run finished; live buffers (the caller
        // keeps them until the submission that follows has finished).
        let sent = unsafe {
            (|| -> windows::core::Result<Kept> {
                let kept = relay.list(&host.device)?;
                {
                    let _m = crate::marks::copy(&kept.list, "ours: the copy-queue relay, title bytes up");
                    let mut i = 0;
                    while i < run.len() {
                        let first = &copies[run[i]];
                        let mut len = first.len;
                        while let Some(next) = run.get(i + 1).map(|&n| &copies[n])
                            && next.class == first.class
                            && next.to.as_raw() == first.to.as_raw()
                            && next.from.as_raw() == first.from.as_raw()
                            && first.at + len == next.at
                            && first.offset + len == next.offset
                        {
                            len += next.len;
                            i += 1;
                        }
                        kept.list.CopyBufferRegion(first.to, first.at, first.from, first.offset, len);
                        local[2 * first.class as usize] += 1;
                        local[2 * first.class as usize + 1] += len;
                        i += 1;
                    }
                }
                kept.list.Close()?;
                relay.queue.ExecuteCommandLists(&[Some(kept.list.cast()?)]);
                Ok(kept)
            })()
        };
        match sent {
            Ok(mut kept) => {
                // The next signal is behind it.
                kept.after = relay.sent + 1;
                relay.free.push(kept);
                relay.unsignalled = true;
                count(LISTS, 1);
            }
            Err(e) => fail(format_args!("copies could not be sent on the copy queue ({e})")),
        }
    }
    EVER.store(true, Ordering::Release);
    drop(guard);
    for (i, n) in local.into_iter().enumerate() {
        if n != 0 {
            count(i, n);
        }
    }
}

/// `queue` runs nothing sent to it from here on before the copy queue has
/// run everything sent to it so far ([`copy_send`]): the copy queue's fence
/// signalled behind what it was sent since its last signal, and a wait on
/// `queue` for that value, unless the queue was told to wait for that much
/// before or the fence has reached it. Called right before lists go to a
/// queue (`super::before_send`), by whichever thread sends them; taken
/// under the relay's lock, so that whatever is sent to the queue after it
/// returns is behind the copies.
pub(crate) fn behind_copies(queue: &ID3D12CommandQueue) {
    if !EVER.load(Ordering::Acquire) {
        return;
    }
    let mut guard = RELAY.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(relay)) = guard.as_mut() else { return };
    if queue.as_raw() == relay.queue.as_raw() {
        return;
    }
    if relay.unsignalled {
        relay.unsignalled = false;
        let value = relay.sent + 1;
        // SAFETY: our queue and its fence.
        if let Err(e) = unsafe { relay.queue.Signal(&relay.fence, value) } {
            fail(format_args!("the copy queue's fence could not be signalled ({e})"));
        }
        relay.sent = value;
        count(SIGNALS, 1);
        hang_watch::sent(hang_watch::COPY, &relay.fence, value);
    }
    let value = relay.sent;
    let key = queue.as_raw() as usize;
    let waited = match relay.waited.iter_mut().find(|(q, _)| *q == key) {
        Some((_, waited)) => waited,
        None => {
            relay.waited.push((key, 0));
            &mut relay.waited.last_mut().expect("just pushed").1
        }
    };
    if value <= *waited {
        return;
    }
    *waited = value;
    count(BEHIND, 1);
    // SAFETY: a plain query.
    if unsafe { relay.fence.GetCompletedValue() } >= value {
        return;
    }
    // SAFETY: a live queue and the copy queue's fence, at a value whose
    // signal is on the copy queue.
    if let Err(e) = unsafe { queue.Wait(&relay.fence, value) } {
        fail(format_args!("a host queue could not be told to wait for the copy queue ({e})"));
    }
    count(WAITS, 1);
    hang_watch::waited(0, value);
}

/// The copy queue runs nothing sent to it from here on before `fence` (one
/// signalled on another queue) has reached `value`: the tile mappings of the
/// pieces' buffers (`super::ported_core_pieces`). Under the relay's lock, so
/// that every signal of the copy queue's own fence made after this is behind
/// the wait.
pub(super) fn copy_queue_wait(host: &Host, fence: &ID3D12Fence, value: u64) {
    let mut guard = RELAY.lock().unwrap_or_else(|e| e.into_inner());
    let Some(relay) = guard.get_or_insert_with(|| make_relay(&host.device)).as_mut() else {
        fail(format_args!("DARNER_PORTED_CORE_PIECES: copies for the card with no copy queue"));
    };
    // SAFETY: our queue and a live fence, at a value whose signal is on its queue.
    if let Err(e) = unsafe { relay.queue.Wait(fence, value) } {
        fail(format_args!("the copy queue could not be told to wait for the tile mappings ({e})"));
    }
    hang_watch::waited(1, value);
}

/// The buffer objects lists used while a write lock on them was open, by
/// list (its host list's address, which stays as the list is moved), until the list's submission takes them
/// ([`take_open_uses`]). The port source keeps them in the list itself.
static OPEN_USES: Mutex<Vec<(usize, Vec<std::sync::Arc<crate::bufobj::Object>>)>> = Mutex::new(Vec::new());

/// Whether any list has an open use noted (asked at every submission).
static OPEN_USED: AtomicBool = AtomicBool::new(false);

/// `list` uses the buffer object `object` (`crate::bufobj`) while a write
/// lock on it is open: noted once per object. Whether this was the list's
/// first such use of it. Nothing is noted with the relay off.
pub(crate) fn note_open_use(list: &HostList, object: &std::sync::Arc<crate::bufobj::Object>) -> bool {
    if !on() {
        return false;
    }
    // (`DARNER_PORTED_CORE_FINDCACHE=1`) In the list itself, as the port
    // source keeps them.
    if crate::ported_core_findcache::on() {
        let first = list.findcache.note_open_use(object);
        if first {
            OPEN_USED.store(true, Ordering::Release);
        }
        return first;
    }
    let key = list.list.as_raw() as usize;
    let mut uses = OPEN_USES.lock().unwrap_or_else(|e| e.into_inner());
    let at = match uses.iter().position(|(l, _)| *l == key) {
        Some(at) => at,
        None => {
            uses.push((key, Vec::new()));
            uses.len() - 1
        }
    };
    let noted = &mut uses[at].1;
    if noted.iter().any(|o| std::sync::Arc::ptr_eq(o, object)) {
        return false;
    }
    noted.push(object.clone());
    OPEN_USED.store(true, Ordering::Release);
    true
}

/// The buffer objects noted for `list` by [`note_open_use`], taken (at the
/// list's submission).
fn take_open_uses(list: &HostList) -> Vec<std::sync::Arc<crate::bufobj::Object>> {
    // (`DARNER_PORTED_CORE_FINDCACHE=1`: [`OPEN_USED`] stays set once any
    // list noted one; each list's own flag says whether it has any.)
    if crate::ported_core_findcache::on() {
        return list.findcache.take_open_uses();
    }
    let key = list.list.as_raw() as usize;
    let mut uses = OPEN_USES.lock().unwrap_or_else(|e| e.into_inner());
    let taken = match uses.iter().position(|(l, _)| *l == key) {
        Some(at) => uses.swap_remove(at).1,
        None => Vec::new(),
    };
    if uses.is_empty() {
        OPEN_USED.store(false, Ordering::Release);
    }
    taken
}

/// A list of the drawing queue's for the readback objects' sends, and the
/// value of [`Direct::fence`] behind its last run.
struct Own {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    ran: u64,
}

struct Direct {
    fence: ID3D12Fence,
    signalled: u64,
    idle: Vec<Own>,
}

// SAFETY: free-threaded D3D12 objects, all used under DIRECT's lock.
unsafe impl Send for Direct {}
static DIRECT: Mutex<Option<Direct>> = Mutex::new(None);

/// Ahead of submission `number`'s lists and of everything else of it, under
/// the submission lock (the port source's `small_and_heap_send`, with the
/// open-use step of its `submit` before it):
///
/// - an object a list of `runs` used under an open write lock: the title
///   wrote the bytes the list reads before it recorded the use, and the
///   close that would send them up has not come or comes later. Its bytes
///   as they are now go up ahead of this submission, as the console's GPU
///   reads them when the list runs;
/// - the uploads of buffer objects and taken buffers waiting
///   (`crate::shadow::owned_sends`) and the fed heap's copies queued
///   (`crate::heapfeed`), whichever threads queued them, go to the copy
///   queue in one send, in the order they were taken; the submission's lists
///   go behind them where they are sent ([`behind_copies`]);
/// - a readback object's bytes go to the drawing queue (see the module's
///   text), behind every submission published before (`super::wait_sent`).
///
/// The upload buffers of their own and the copies they go into are kept
/// until this submission has finished (`super::retire`; an arena's piece is
/// kept by its arena until then, `crate::staging`).
pub(super) fn ahead(host: &Host, number: u64, runs: &[&HostList]) {
    if on() {
        // The pieces' uploads (`crate::pieces`, `DARNER_PORTED_CORE_PIECES=1`):
        // ahead of everything of this submission, as in the port source.
        ported_core_pieces::ahead(host);
        relay_ahead(host, number, runs);
    }
    // Tile mappings of reserved buffers (`crate::sparse`,
    // `DARNER_PORTED_CORE_SPARSE`): the memory of what the lists of this
    // submission and later ones use, on the drawing queue ahead of them.
    // (One load where no reserved buffer has work.)
    crate::sparse::send(host);
}

/// [`ahead`]'s sends of the relay's own classes.
fn relay_ahead(host: &Host, number: u64, runs: &[&HostList]) {
    if OPEN_USED.load(Ordering::Acquire) {
        for list in runs {
            for object in take_open_uses(list).iter().filter(|o| o.in_class()) {
                crate::bufobj::lock_event(object);
                if matches!(crate::shadow::object_written(object), crate::bufobj::Closed::Sent) {
                    crate::bufobj::sent_at_submission(object.len as u64);
                }
            }
        }
    }
    let owned_all = if crate::shadow::owned_sends_waiting() { crate::shadow::owned_sends(number) } else { Vec::new() };
    let (owned, up): (Vec<_>, Vec<_>) = owned_all.into_iter().partition(|send| send.copy.readback().is_some());
    let heap = if crate::heapfeed::queued() { crate::heapfeed::take_for_send(number) } else { None };
    let total = up.len() + heap.as_ref().map_or(0, |(q, _)| q.len());
    if total > 0 {
        let mut copies: Vec<CopyRef<'_>> = Vec::with_capacity(total);
        for send in &up {
            copies.push(CopyRef {
                class: if send.copy.uploaded() { CopyClass::Object } else { CopyClass::Taken },
                to: &send.copy.buffer,
                from: &send.upload,
                offset: send.offset,
                at: 0,
                len: send.len,
            });
        }
        if let Some((queued, buffer)) = &heap {
            for q in queued {
                copies.push(CopyRef { class: CopyClass::Heap, to: buffer, from: &q.buffer, offset: q.offset, at: q.at, len: q.len });
            }
        }
        copy_send_refs(host, &copies);
        drop(copies);
        for send in up {
            if send.own_buffer() {
                retire(send.upload);
            }
            retire(send.copy);
        }
        if let Some((queued, buffer)) = heap {
            for q in queued {
                if q.arena.is_none() {
                    retire(q.buffer);
                }
            }
            // (The fed heap's card buffer is the feed's for the run.)
            drop(buffer);
        }
    }
    if !owned.is_empty() {
        readbacks_send(host, owned);
    }
}

/// The readback objects' uploads `owned`, in the order they were made (a
/// later one holds later bytes), on the drawing queue behind what shaders
/// of the submissions before wrote.
fn readbacks_send(host: &Host, owned: Vec<crate::shadow::OwnedSend>) {
    // Behind every submission published and not yet sent: their shaders'
    // writes come first.
    wait_sent();
    let mut pool = DIRECT.lock().unwrap_or_else(|e| e.into_inner());
    if pool.is_none() {
        // SAFETY: a plain fence of our own.
        match unsafe { host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) } {
            Ok(fence) => *pool = Some(Direct { fence, signalled: 0, idle: Vec::new() }),
            Err(e) => fail(format_args!("no fence for the readback objects' sends ({e})")),
        }
    }
    let Some(direct) = pool.as_mut() else { return };
    // SAFETY: a kept list's last run finished (its value was reached); live
    // buffers, held until this submission has finished (below); our queue.
    let sent = unsafe {
        (|| -> windows::core::Result<Own> {
            let done = direct.fence.GetCompletedValue();
            let own = match direct.idle.iter().position(|o| o.ran <= done) {
                Some(i) => direct.idle.swap_remove(i),
                None => {
                    let allocator: ID3D12CommandAllocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                    let list: ID3D12GraphicsCommandList =
                        host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                    list.Close()?;
                    Own { allocator, list, ran: 0 }
                }
            };
            own.allocator.Reset()?;
            own.list.Reset(&own.allocator, None)?;
            // What shaders of submissions before wrote, first.
            own.list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, ..Default::default() }]);
            {
                let _m = crate::marks::copy(&own.list, "ours: readback objects' bytes up");
                for send in &owned {
                    own.list.CopyBufferRegion(&send.copy.buffer, 0, &send.upload, send.offset, send.len);
                }
            }
            own.list.Close()?;
            before_send(&host.queue);
            let _cq = compute_queue::to_queue(&host.queue);
            host.queue.ExecuteCommandLists(&[Some(own.list.cast()?)]);
            Ok(own)
        })()
    };
    match sent {
        Ok(mut own) => {
            direct.signalled += 1;
            own.ran = direct.signalled;
            // SAFETY: our queue and fence.
            let _ = unsafe { host.queue.Signal(&direct.fence, direct.signalled) };
            direct.idle.push(own);
        }
        Err(e) => fail(format_args!("readback objects' bytes could not be sent up ({e})")),
    }
    drop(pool);
    host.card_sent();
    count(READBACKS, owned.len() as u64);
    count(READBACKS + 1, owned.iter().map(|s| s.len).sum());
    for send in owned {
        if send.own_buffer() {
            retire(send.upload);
        }
        retire(send.copy);
    }
}

/// The frame line's part: what the relay sent since the last one.
pub(super) fn line(frames: f64) {
    if !on() {
        return;
    }
    let c: [f64; 2 * COPY_CLASSES + 6] = std::array::from_fn(|i| COUNTS[i].swap(0, Ordering::Relaxed) as f64 / frames);
    let class = |i: usize| format!("{:.1} copies {:.2} MB", c[2 * i], c[2 * i + 1] / 1e6);
    tracing::info!(
        "DARNER_PORTED_CORE_UPLOAD: the copy queue per frame: the fed heap {}, buffer objects {}, taken buffers {}, pieces {}; \
         {:.1} lists, {:.1} fence signals; queues went behind the copies {:.1} times, {:.1} of them with a wait on the queue; \
         readback objects on the drawing queue {:.1} copies {:.2} MB",
        class(0),
        class(1),
        class(2),
        class(3),
        c[LISTS],
        c[SIGNALS],
        c[BEHIND],
        c[WAITS],
        c[READBACKS],
        c[READBACKS + 1] / 1e6,
    );
    ported_core_pieces::line(frames);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_runs_drop_what_later_copies_cover_and_split_what_overlaps() {
        // One copy, and one of no bytes.
        assert_eq!(copy_runs(&[(1, 0, 16)]), vec![vec![0]]);
        assert!(copy_runs(&[(1, 0, 0)]).is_empty());
        assert!(copy_runs(&[]).is_empty());
        // Apart, or in other buffers: one run, in order.
        assert_eq!(copy_runs(&[(1, 0, 16), (1, 16, 16), (2, 0, 32)]), vec![vec![0, 1, 2]]);
        // All of an earlier copy's bytes written later: left out.
        assert_eq!(copy_runs(&[(1, 8, 8), (1, 0, 32)]), vec![vec![1]]);
        assert_eq!(copy_runs(&[(1, 0, 8), (1, 8, 8), (1, 0, 16)]), vec![vec![2]]);
        // Covered by two later copies together.
        assert_eq!(copy_runs(&[(1, 4, 8), (1, 0, 8), (1, 8, 8)]), vec![vec![1, 2]]);
        // A byte shared with an earlier copy of the run: the next run.
        assert_eq!(copy_runs(&[(1, 0, 16), (1, 8, 16)]), vec![vec![0], vec![1]]);
        assert_eq!(copy_runs(&[(1, 0, 16), (2, 0, 16), (1, 8, 16), (2, 16, 16)]), vec![vec![0, 1], vec![2, 3]]);
        // The same range of another buffer is no overlap.
        assert_eq!(copy_runs(&[(1, 0, 16), (2, 0, 16)]), vec![vec![0, 1]]);
        // A copy of no bytes among others is left out.
        assert_eq!(copy_runs(&[(1, 0, 16), (1, 4, 0), (1, 32, 16)]), vec![vec![0, 2]]);
    }

    /// Every byte ends as the last copy that wrote it left it, whatever the
    /// runs: the runs replayed in order against the copies replayed one by
    /// one.
    #[test]
    fn copy_runs_leave_the_bytes_of_the_copies_in_order() {
        let mut seed: u64 = 0x1234_5678_9ABC_DEF0;
        let mut next = || -> u64 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..400 {
            let n = (next() % 12) as usize + 1;
            let copies: Vec<(usize, u64, u64)> =
                (0..n).map(|_| ((next() % 2) as usize, next() % 48, next() % 17)).collect();
            let mut plain = [[0u8; 64]; 2];
            for (i, &(to, at, len)) in copies.iter().enumerate() {
                plain[to][at as usize..(at + len) as usize].fill(i as u8 + 1);
            }
            let mut by_runs = [[0u8; 64]; 2];
            let runs = copy_runs(&copies);
            for run in &runs {
                let mut seen = [[false; 64]; 2];
                for &i in run {
                    let (to, at, len) = copies[i];
                    for b in at as usize..(at + len) as usize {
                        assert!(!seen[to][b], "two copies of a run write one byte: {copies:?} {runs:?}");
                        seen[to][b] = true;
                    }
                    by_runs[to][at as usize..(at + len) as usize].fill(i as u8 + 1);
                }
            }
            assert_eq!(plain, by_runs, "{copies:?} {runs:?}");
        }
    }

    #[test]
    fn copies_land_before_the_drawing_queue_reads_them_and_later_bytes_win() {
        let host = host().expect("D3D12 device required for the copy-queue relay test");
        // SAFETY: test-owned buffers; every command finishes before reuse.
        unsafe {
            let (source, data) = host.upload_buffer(4096).unwrap();
            let (readback, result) = host.shared_buffer(4096).unwrap();
            let card = host.uav_buffer(4096).unwrap();
            let (allocator, list) = host.make_prelude().unwrap();
            let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            for round in 1..=3u64 {
                let bytes: Vec<u8> = (0..4096).map(|i| (i as u8).wrapping_mul(31).wrapping_add(round as u8)).collect();
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, 4096);
                // As sends make them: one covered by a later one, two that
                // overlap (the later wins), two that follow one another, one
                // of no bytes.
                let copies = [
                    (CopyClass::Object, 0u64, 100u64, 16u64),
                    (CopyClass::Object, 0, 200, 64),
                    (CopyClass::Heap, 1000, 300, 32),
                    (CopyClass::Heap, 1016, 400, 32),
                    (CopyClass::Taken, 2048, 500, 100),
                    (CopyClass::Taken, 2148, 600, 100),
                    (CopyClass::Heap, 3000, 0, 0),
                ]
                .map(|(class, at, offset, len)| CopyUp { class, to: card.clone(), from: source.clone(), offset, at, len });
                copy_send(host, &copies);
                allocator.Reset().unwrap();
                list.Reset(&allocator, None).unwrap();
                // The card's buffer is in the common state at the list's
                // start: the copy queue's lists left it so.
                list.CopyBufferRegion(&readback, 0, &card, 0, 4096);
                list.Close().unwrap();
                behind_copies(&host.queue);
                host.queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                host.queue.Signal(&fence, round).unwrap();
                fence.SetEventOnCompletion(round, HANDLE::default()).unwrap();
                let got = std::slice::from_raw_parts(result, 4096);
                assert_eq!(&got[..64], &bytes[200..264]);
                assert_eq!(&got[1000..1016], &bytes[300..316]);
                assert_eq!(&got[1016..1048], &bytes[400..432]);
                assert_eq!(&got[2048..2148], &bytes[500..600]);
                assert_eq!(&got[2148..2248], &bytes[600..700]);
            }
            // Nothing sent since: the queue is behind everything already.
            let before = COUNTS[BEHIND].load(Ordering::Relaxed);
            behind_copies(&host.queue);
            assert_eq!(COUNTS[BEHIND].load(Ordering::Relaxed), before);
        }
    }
}
