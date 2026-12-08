//! Title query heaps and optional host occlusion measurements.
//!
//! Darner's measurements (`DARNER_QUERIES=1`, [`Recording`]) are the
//! default way. `DARNER_PORTED_QUERIES=1` instead runs the title's occlusion
//! queries the ported way, as host queries in segments ([`OnList`]): at every
//! title Begin or End the host query open on the host list is ended, and if
//! title queries are still open a new one is begun, so at most one host
//! occlusion query is active at a time although the title nests them. Each
//! segment's count is added to every title query that was open for it when
//! the list has run; the title's `ResolveQueryData` stores the answers
//! ([`Answers`]) into its buffer when the resolving list has run
//! (`crate::list` `resolve_queries`). With it on, `DARNER_QUERIES` is off.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, QUERY_HEAP, Table, This, guid};
use crate::resource::PAGEABLE_IIDS;

const HEAP_IIDS: [Iid; 4] = [
    guid(
        0x0d9658ae,
        0xed45,
        0x469e,
        [0xa6, 0x1d, 0x97, 0x0e, 0xc5, 0x83, 0xca, 0xb4],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

/// D3D12 query types.
pub(crate) const OCCLUSION: u32 = 0;
pub(crate) const BINARY_OCCLUSION: u32 = 1;
pub(crate) const TIMESTAMP: u32 = 2;
pub(crate) const PIPELINE_STATISTICS: u32 = 3;
/// D3D12's occlusion heap type.
const HEAP_OCCLUSION: u32 = 0;

/// The answer of an occlusion query the host did not count: a million
/// samples, visible to every test.
pub(crate) const OLD: u64 = 1 << 20;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Desc {
    kind: u32,
    count: u32,
    nodes: u32,
}

/// A heap's answers, one per query: the answer, then (diagnostics) a word
/// that is not 0 from the recording of the query's End until the list that
/// ended it has run. Held by the heap and by every host list whose steps
/// name them, until it is reset.
pub(crate) struct Answers {
    words: Box<[[AtomicU64; 2]]>,
}

impl Answers {
    fn answer(&self, index: u32) -> usize {
        std::ptr::from_ref(&self.words[index as usize][0]) as usize
    }
    #[cfg(feature = "diagnostics")]
    fn pending(&self, index: u32) -> &AtomicU64 {
        &self.words[index as usize][1]
    }
}

#[repr(C)]
struct Heap {
    object: Object,
    desc: Desc,
    #[cfg(windows)]
    native: std::sync::OnceLock<Option<windows::Win32::Graphics::Direct3D12::ID3D12QueryHeap>>,
    #[cfg(windows)]
    results: std::sync::Mutex<std::collections::HashMap<u32, std::sync::Arc<Slot>>>,
    /// The answers of the ported way (`DARNER_PORTED_QUERIES`), one per query.
    answers: Arc<Answers>,
}

/// Our query heap behind `this`, if it is one.
fn heap<'a>(this: This) -> Option<&'a Heap> {
    if this.is_null() {
        return None;
    }
    // SAFETY: the title passes an object of ours; its table says which.
    let ours = unsafe { &*this }.table() == FUNCTIONS.0.as_ptr();
    // SAFETY: a heap of ours.
    ours.then(|| unsafe { &*this.cast::<Heap>() })
}

/// The occlusion heap behind `this` and query `index` in it, if the layer
/// answers it (an occlusion heap, `index` in it).
fn occlusion_of<'a>(this: This, index: u32) -> Option<&'a Heap> {
    let heap = heap(this).filter(|h| h.desc.kind == HEAP_OCCLUSION)?;
    if index >= heap.desc.count {
        count(C_BEYOND, 1);
        return None;
    }
    Some(heap)
}

/// Device method.
pub(crate) extern "system" fn create(
    _: This,
    desc: *const Desc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(?desc, "query heap");
    let words = (0..desc.count).map(|_| [AtomicU64::new(OLD), AtomicU64::new(0)]).collect();
    let heap = Box::new(Heap {
        object: Object::new(&FUNCTIONS),
        desc,
        #[cfg(windows)]
        native: std::sync::OnceLock::new(),
        #[cfg(windows)]
        results: std::sync::Mutex::default(),
        answers: Arc::new(Answers { words }),
    });
    object::hand_out(QUERY_HEAP, heap, iid, &HEAP_IIDS, out)
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(
        QUERY_HEAP,
        iid,
        object::is(iid, &HEAP_IIDS).then_some(this),
        out,
    )
}
extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<Heap>(this)
}

/// IUnknown 3, object 4, device child 1.
static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<QUERY_HEAP, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    Table(f)
};
const _: () = assert!(object::slots(&FUNCTIONS) >= object::console_slots::QUERY_HEAP);

/// `DARNER_PORTED_QUERIES=1`: the title's occlusion queries are counted the
/// The port source way, in segments on each host list ([`OnList`]); Darner's
/// measurements (`DARNER_QUERIES`) are off then. Off by default.
pub(crate) fn ported_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_PORTED_QUERIES").is_some_and(|v| v == "1"))
}

#[cfg(windows)]
pub(crate) use occlusion::*;

#[cfg(windows)]
mod occlusion {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, OnceLock};
    use std::sync::atomic::{AtomicU64, Ordering::{Acquire, Relaxed, Release}};
    use windows::Win32::Graphics::Direct3D12::*;

    const READBACK_SLOTS: usize = 1024;
    static MEASURED: AtomicU64 = AtomicU64::new(0);
    static FALLBACK: AtomicU64 = AtomicU64::new(0);
    static LAST_REPORT: AtomicU64 = AtomicU64::new(0);
    const UNAVAILABLE: u64 = u64::MAX;

    pub(crate) struct Slot([AtomicU64; 2]);

    impl Default for Slot {
        fn default() -> Self {
            Self([const { AtomicU64::new(UNAVAILABLE) }; 2])
        }
    }

    impl Slot {
        pub(crate) fn invalidate(&self) {
            for value in &self.0 {
                value.store(UNAVAILABLE, Release);
            }
        }

        pub(crate) fn publish(&self, kind: u32, value: u64) {
            self.0[kind as usize].store(value, Release);
        }

        pub(crate) fn result(&self, kind: u32) -> Option<u64> {
            let value = self.0[kind as usize].load(Acquire);
            (value != UNAVAILABLE).then_some(value)
        }
    }

    pub(crate) fn enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var_os("DARNER_QUERIES").is_some_and(|v| v == "1") && !super::ported_enabled()
        })
    }

    pub(crate) fn note_result(measured: bool) {
        if !enabled() {
            return;
        }
        let counter = if measured { &MEASURED } else { &FALLBACK };
        counter.fetch_add(1, Relaxed);
        let frame = crate::frame::current();
        let last = LAST_REPORT.load(Relaxed);
        if (last == 0 || frame >= last + 60)
            && LAST_REPORT.compare_exchange(last, frame.max(1), Relaxed, Relaxed).is_ok()
        {
            tracing::info!(
                frame,
                measured = MEASURED.load(Relaxed),
                fallback = FALLBACK.load(Relaxed),
                "occlusion query results (cumulative)"
            );
        }
    }

    /// Retains a title heap or buffer across deferred recording and execution.
    pub(crate) struct Reference(usize, extern "system" fn(This) -> u32);

    impl Reference {
        fn new(object: This, release: extern "system" fn(This) -> u32) -> Self {
            object::add_ref(object);
            Self(object as usize, release)
        }

        pub(crate) fn heap(object: This) -> Self {
            Self::new(object, super::release)
        }

        pub(crate) fn buffer(object: This) -> Self {
            Self::new(object, crate::resource::resource_release)
        }

        pub(crate) fn get(&self) -> This {
            self.0 as This
        }
    }

    impl Drop for Reference {
        fn drop(&mut self) {
            (self.1)(self.get());
        }
    }

    fn occlusion_heap(heap: This, index: u32) -> Option<&'static Heap> {
        // SAFETY: the caller holds a title query heap for the duration of its call.
        let heap = unsafe { heap.cast::<Heap>().as_ref() }?;
        (heap.desc.kind == 0 && index < heap.desc.count).then_some(heap)
    }

    fn native(heap: &Heap) -> Option<ID3D12QueryHeap> {
        let host = crate::host::host_made()?;
        heap.native.get_or_init(|| {
            let desc = D3D12_QUERY_HEAP_DESC {
                Type: D3D12_QUERY_HEAP_TYPE_OCCLUSION,
                Count: heap.desc.count,
                NodeMask: 0,
            };
            // SAFETY: an occlusion heap description for the host device.
            let mut result = None;
            unsafe { host.device.CreateQueryHeap(&desc, &mut result) }.ok()?;
            result
        }).clone()
    }

    fn kind(value: u32) -> D3D12_QUERY_TYPE {
        D3D12_QUERY_TYPE(value as i32)
    }

    struct Open {
        heap: ID3D12QueryHeap,
        kind: u32,
        dropped: bool,
    }

    #[derive(Default)]
    pub(crate) struct Recording {
        open: HashMap<(usize, u32), Open>,
        slots: HashMap<usize, Arc<Slot>>,
        destinations: HashMap<usize, Reference>,
        used: usize,
    }

    impl Recording {
        fn hold_slot(&mut self, heap: &Heap, index: u32) -> usize {
            let mut results = heap.results.lock().unwrap_or_else(|e| e.into_inner());
            let slot = results.entry(index).or_default();
            let address = Arc::as_ptr(slot) as usize;
            self.slots.entry(address).or_insert_with(|| Arc::clone(slot));
            address
        }

        pub(crate) fn result_slot(&mut self, heap: This, index: u32) -> Option<usize> {
            Some(self.hold_slot(occlusion_heap(heap, index)?, index))
        }

        pub(crate) fn begin(&mut self, list: &crate::host::HostList, heap: This, ty: u32, index: u32, direct: bool) {
            use crate::queue::Written;
            let Some(title) = occlusion_heap(heap, index) else { return };
            let slot = self.hold_slot(title, index);
            list.defer_write(slot as *mut u8, Written::InvalidateOcclusion, size_of::<Slot>());
            let Some(native) = direct.then(|| native(title)).flatten() else { return };
            let key = (slot, index);
            if let Some(open) = self.open.get_mut(&key) {
                open.dropped = true;
                return;
            }
            crate::barstat::work(&list.list, crate::barstat::Work::Other);
            // SAFETY: open direct list and a validated occlusion heap index.
            unsafe { list.list.BeginQuery(&native, kind(ty), index) };
            list.keep(&native);
            self.open.insert(key, Open { heap: native, kind: ty, dropped: false });
        }

        pub(crate) fn end(&mut self, list: &crate::host::HostList, heap: This, ty: u32, index: u32) {
            use crate::queue::Written;
            let Some(slot) = self.result_slot(heap, index) else { return };
            let Some(open) = self.open.remove(&(slot, index)) else {
                list.defer_write(slot as *mut u8, Written::InvalidateOcclusion, size_of::<Slot>());
                return;
            };
            crate::barstat::work(&list.list, crate::barstat::Work::Other);
            // SAFETY: the matching begin was recorded in this same list.
            unsafe { list.list.EndQuery(&open.heap, kind(open.kind), index) };
            if !complete(open.kind, ty, open.dropped) || self.used == READBACK_SLOTS {
                return;
            }
            let Some((buffer, base)) = list.query_readback() else { return };
            let offset = self.used * size_of::<u64>();
            self.used += 1;
            crate::barstat::work(&list.list, crate::barstat::Work::Other);
            // SAFETY: this list ended the query and owns this readback slot through completion.
            unsafe { list.list.ResolveQueryData(&open.heap, kind(ty), index, 1, buffer, offset as u64) };
            list.defer_write(slot as *mut u8, Written::PublishOcclusion { address: base + offset, kind: ty }, size_of::<Slot>());
        }

        pub(crate) fn taint(&mut self) {
            for open in self.open.values_mut() {
                open.dropped = true;
            }
        }

        pub(crate) fn hold_destination(&mut self, destination: This) {
            self.destinations.entry(destination as usize).or_insert_with(|| Reference::buffer(destination));
        }

        pub(crate) fn close(&mut self, list: &ID3D12GraphicsCommandList) {
            for ((_, index), open) in self.open.drain() {
                crate::barstat::work(list, crate::barstat::Work::Other);
                // SAFETY: balance begins before closing a split list. These
                // partial measurements are never eligible for a resolve.
                unsafe { list.EndQuery(&open.heap, kind(open.kind), index) };
            }
        }

    }

    fn complete(begin_kind: u32, end_kind: u32, dropped: bool) -> bool {
        begin_kind == end_kind && !dropped
    }

    pub(crate) fn readback() -> Option<(ID3D12Resource, usize)> {
        let buffer = crate::host::host_made()?.read_back_buffer((READBACK_SLOTS * size_of::<u64>()) as u64)?;
        let mut data = std::ptr::null_mut();
        // SAFETY: CPU-readable readback memory. Kept mapped for the lifetime of the buffer.
        unsafe { buffer.Map(0, None, Some(&mut data)) }.ok()?;
        (!data.is_null()).then_some((buffer, data as usize))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn dropped_draw_or_mismatched_end_invalidates_occlusion() {
            assert!(complete(0, 0, false));
            assert!(complete(1, 1, false));
            assert!(!complete(0, 0, true));
            assert!(!complete(0, 1, false));
        }

        #[test]
        fn later_resolves_see_only_the_completed_query_kind() {
            let slot = Slot::default();
            assert_eq!(slot.result(0), None);
            slot.publish(0, 17);
            assert_eq!(slot.result(0), Some(17));
            assert_eq!(slot.result(1), None);
            slot.invalidate();
            assert_eq!(slot.result(0), None);
            slot.publish(1, 0);
            assert_eq!(slot.result(1), Some(0));
        }

        #[test]
        fn deferred_recording_owns_its_heap_reference() {
            let mut heap = std::ptr::null();
            assert_eq!(
                create(std::ptr::null(), &Desc { kind: 0, count: 1, nodes: 0 }, &HEAP_IIDS[0], &mut heap),
                object::S_OK
            );
            let reference = Reference::heap(heap);
            assert_eq!(release(heap), 1);
            assert_eq!(reference.get(), heap);
        }
    }
}

/// The title's `ResolveQueryData(heap, OCCLUSION, first, n)` with the
/// queries answered: the heap's answers (to be held by the resolving list)
/// and the address of each answer of `first..first + n` that is in the heap
/// (the rest are not resolved, counted). `None`: not one the layer answers.
pub(crate) fn resolved(this: This, kind: u32, first: u32, n: u32) -> Option<(Arc<Answers>, Vec<usize>)> {
    count(C_RESOLVES + type_place(kind), 1);
    count(C_RESOLVED + type_place(kind), u64::from(n));
    if kind != OCCLUSION || !ported_enabled() {
        return None;
    }
    let heap = heap(this).filter(|h| h.desc.kind == HEAP_OCCLUSION)?;
    let end = first.saturating_add(n);
    let inside = end.min(heap.desc.count);
    count(C_RESOLVED_BEYOND, u64::from(end - inside.max(first)));
    let at = (first..inside).map(|i| heap.answers.answer(i)).collect();
    Some((heap.answers.clone(), at))
}

/// The answer at `at` (one of [`Answers`]), as the resolving list's landing
/// stores it into the title's buffer (`crate::queue::Written::Answer`);
/// counted by value (diagnostics).
pub(crate) fn landed(at: usize) -> u64 {
    // SAFETY: an answer of a heap the resolving list holds.
    let value = unsafe { &*(at as *const AtomicU64) }.load(Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    {
        // SAFETY: the answer's pending word follows it.
        let pending = unsafe { &*((at + 8) as *const AtomicU64) }.load(Ordering::Relaxed);
        if pending != 0 {
            count(C_LATE, 1);
        }
        let band = match value {
            0 => 0,
            1..=16 => 1,
            17..=1023 => 2,
            _ => 3,
        };
        count(C_BANDS + band, 1);
    }
    value
}

#[cfg(windows)]
pub(crate) use segments::*;

/// The ported way of counting the title's occlusion queries
/// (`DARNER_PORTED_QUERIES`), on the host lists.
#[cfg(windows)]
mod segments {
    use super::*;

    /// Host queries a chunk of a list's slots holds.
    const CHUNK: u32 = 512;

    /// The most title queries open on one host list at once; a Begin beyond is
    /// not counted (the old answer).
    const OPEN_MOST: usize = 64;

    /// A host list's occlusion queries (`crate::host::HostList::queries`).
    #[derive(Default)]
    pub(crate) struct OnList {
        state: std::sync::Mutex<Queries>,
        /// A title query is open on the list: its draws are told
        /// ([`drawn`]).
        open: std::sync::atomic::AtomicBool,
    }

    impl OnList {
        pub(crate) fn open(&self) -> bool {
            self.open.load(Ordering::Relaxed)
        }
        /// The list's steps name `answers` (a resolve's): held until its reset.
        pub(crate) fn hold(&self, answers: Arc<Answers>) {
            self.state().hold(&answers);
        }
        fn state(&self) -> std::sync::MutexGuard<'_, Queries> {
            self.state.lock().unwrap_or_else(|e| e.into_inner())
        }
    }

    #[derive(Default)]
    struct Queries {
        /// Host query heaps and their mapped read-back buffers, kept over
        /// resets.
        chunks: Vec<Chunk>,
        /// Slots taken since the reset, from the first chunk's first on.
        used: u32,
        /// The title queries open on the list.
        open: Vec<Open>,
        /// The host slot of the segment open now.
        segment: Option<u32>,
        /// Answers the list's steps name, each once.
        held: Vec<Arc<Answers>>,
    }

    struct Chunk {
        heap: windows::Win32::Graphics::Direct3D12::ID3D12QueryHeap,
        back: windows::Win32::Graphics::Direct3D12::ID3D12Resource,
        data: *const u64,
    }

    // SAFETY: D3D12 objects are free-threaded; `data` is a persistent mapping
    // read once the list has run.
    unsafe impl Send for Chunk {}

    /// A title query open on a host list.
    pub(crate) struct Open {
        answers: Arc<Answers>,
        index: u32,
        /// The title's draws while it was open, and those that reached the
        /// host.
        draws: u64,
        recorded: u64,
        /// The host slots of its segments on this list whose steps are not
        /// recorded yet ([`Queries::flush`]).
        slots: Vec<u32>,
        /// Begun on this list, its step from zero not recorded yet.
        fresh: bool,
        segments: u32,
        /// It was begun in an earlier part of its title list ([`hand_over`]).
        cut: bool,
        /// A segment could not be had for it (no host slot).
        lost: bool,
    }

    impl Queries {
        fn hold(&mut self, answers: &Arc<Answers>) {
            if !self.held.iter().any(|a| Arc::ptr_eq(a, answers)) {
                self.held.push(answers.clone());
            }
        }

        /// The steps that give query `o` its count on this list, done when the
        /// list has run: from zero if it was begun here, then each segment's
        /// count added. Recorded when it ends or goes on in the next part, not
        /// at each segment: a query the title never ends on the list (the
        /// per-item queries of a context whose +0xC is not 1) gets only the old
        /// answer at the close.
        fn flush(&self, list: &crate::host::HostList, o: &mut Open) {
            let at = o.answers.answer(o.index) as *mut u8;
            if std::mem::take(&mut o.fresh) {
                list.defer_write(at, crate::queue::Written::Own(0), 8);
            }
            for slot in o.slots.drain(..) {
                let chunk = &self.chunks[(slot / CHUNK) as usize];
                // SAFETY: inside the chunk's mapping.
                let from = unsafe { chunk.data.add((slot % CHUNK) as usize) } as usize;
                list.defer_write(at, crate::queue::Written::Add(from), 8);
            }
        }

        /// Ends the open segment, if any: its count goes to every open query.
        fn end_segment(&mut self, list: &crate::host::HostList) {
            let Some(slot) = self.segment.take() else { return };
            let chunk = &self.chunks[(slot / CHUNK) as usize];
            // SAFETY: an open list; our heap, the slot begun on it.
            unsafe {
                list.list
                    .EndQuery(&chunk.heap, windows::Win32::Graphics::Direct3D12::D3D12_QUERY_TYPE_OCCLUSION, slot % CHUNK)
            };
            for q in &mut self.open {
                q.segments += 1;
                q.slots.push(slot);
            }
        }

        /// Begins a segment for the open queries, if there are any.
        fn begin_segment(&mut self, list: &crate::host::HostList) {
            if self.open.is_empty() {
                return;
            }
            let slot = self.used;
            if (slot / CHUNK) as usize >= self.chunks.len() {
                match chunk() {
                    Some(c) => self.chunks.push(c),
                    None => {
                        for q in &mut self.open {
                            q.lost = true;
                        }
                        return;
                    }
                }
            }
            self.used += 1;
            #[cfg(feature = "diagnostics")]
            {
                count(C_SEGMENTS, 1);
                SLOTS_MOST.fetch_max(u64::from(self.used), Ordering::Relaxed);
            }
            let chunk = &self.chunks[(slot / CHUNK) as usize];
            // SAFETY: an open list and our heap; no other host occlusion query
            // is active on it.
            unsafe {
                list.list
                    .BeginQuery(&chunk.heap, windows::Win32::Graphics::Direct3D12::D3D12_QUERY_TYPE_OCCLUSION, slot % CHUNK)
            };
            self.segment = Some(slot);
        }
    }

    /// Query `q`, no longer open on `list`, is answered: the old answer if the
    /// host could not count it.
    fn finish(list: &crate::host::HostList, q: &Open) {
        #[cfg(feature = "diagnostics")]
        {
            if q.segments > 1 {
                count(C_SPLIT, 1);
            }
            if q.cut {
                count(C_CUT, 1);
            }
            if q.recorded < q.draws {
                count(C_SOME_DROPPED, 1);
            }
        }
        let why = if q.lost {
            Some(C_NO_SLOT)
        } else if q.draws > 0 && q.recorded == 0 {
            Some(C_NONE_DRAWN)
        } else {
            None
        };
        if let Some(why) = why {
            count(why, 1);
            list.defer_write(q.answers.answer(q.index) as *mut u8, crate::queue::Written::Own(OLD), 8);
        }
    }

    /// A chunk of host slots: an occlusion heap and a mapped read-back buffer.
    fn chunk() -> Option<Chunk> {
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
        let device = &crate::host::host()?.device;
        let mut heap: Option<ID3D12QueryHeap> = None;
        let mut back: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        let readback = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: u64::from(CHUNK) * 8,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        // SAFETY: plain object creation; a read-back buffer stays mapped (it
        // is read only after the lists that resolve into it have run).
        let made = unsafe {
            device
                .CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_OCCLUSION, Count: CHUNK, NodeMask: 0 },
                    &mut heap,
                )
                .and_then(|()| {
                    device.CreateCommittedResource(
                        &readback,
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        None,
                        &mut back,
                    )
                })
                .and_then(|()| back.as_ref().ok_or_else(windows::core::Error::empty)?.Map(0, None, Some(&mut data)))
        };
        if let Err(e) = made {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!(error = %e, "occlusion queries: no host query heap, the title's queries answer a million samples"));
            return None;
        }
        count(C_CHUNKS, 1);
        crate::hostmem::committed(crate::hostmem::Pool::ReadBack, &readback, back.as_ref()?);
        crate::host::name(back.as_ref()?, || "host occlusion query results".into());
        Some(Chunk { heap: heap?, back: back?, data: data.cast() })
    }

    /// The title's `BeginQuery(heap, kind, index)` on host list `list`.
    pub(crate) fn begin(list: &crate::host::HostList, heap: This, kind: u32, index: u32) {
        count(C_BEGINS + type_place(kind), 1);
        if kind != OCCLUSION || !ported_enabled() {
            return;
        }
        let Some(heap) = occlusion_of(heap, index) else { return };
        let mut q = list.ported_queries().state();
        q.hold(&heap.answers);
        q.end_segment(list);
        // Begun again while open: what it counted so far is not its answer.
        if let Some(at) = q.open.iter().position(|o| Arc::ptr_eq(&o.answers, &heap.answers) && o.index == index) {
            q.open.remove(at);
            count(C_TWICE, 1);
        }
        if q.open.len() >= OPEN_MOST {
            count(C_FULL, 1);
            list.defer_write(heap.answers.answer(index) as *mut u8, crate::queue::Written::Own(OLD), 8);
            q.begin_segment(list);
            return;
        }
        #[cfg(feature = "diagnostics")]
        if !q.open.is_empty() {
            count(C_NESTED, 1);
            DEEPEST.fetch_max(q.open.len() as u64 + 1, Ordering::Relaxed);
        }
        q.open.push(Open {
            answers: heap.answers.clone(),
            index,
            draws: 0,
            recorded: 0,
            slots: Vec::new(),
            fresh: true,
            segments: 0,
            cut: false,
            lost: false,
        });
        q.begin_segment(list);
        list.ported_queries().open.store(true, Ordering::Relaxed);
    }

    /// The title's `EndQuery(heap, kind, index)` on host list `list`.
    pub(crate) fn end(list: &crate::host::HostList, heap: This, kind: u32, index: u32) {
        count(C_ENDS + type_place(kind), 1);
        if kind != OCCLUSION || !ported_enabled() {
            return;
        }
        let Some(heap) = occlusion_of(heap, index) else { return };
        let mut q = list.ported_queries().state();
        q.hold(&heap.answers);
        match q.open.iter().position(|o| Arc::ptr_eq(&o.answers, &heap.answers) && o.index == index) {
            None => {
                // Begun on another list, or not at all: not counted here.
                count(C_UNBEGUN, 1);
                list.defer_write(heap.answers.answer(index) as *mut u8, crate::queue::Written::Own(OLD), 8);
            }
            Some(at) => {
                q.end_segment(list);
                let mut o = q.open.remove(at);
                q.flush(list, &mut o);
                finish(list, &o);
                q.begin_segment(list);
            }
        }
        list.ported_queries().open.store(!q.open.is_empty(), Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        {
            heap.answers.pending(index).store(1, Ordering::Relaxed);
            let at = std::ptr::from_ref(heap.answers.pending(index)) as *mut u8;
            list.defer_write(at, crate::queue::Written::Own(0), 8);
        }
    }

    /// A title draw on `list` (`ran`: recorded on the host), with title
    /// queries open there: they note it. `what` describes the host pipeline
    /// and targets it drew with (diagnostics).
    pub(crate) fn drawn(list: &crate::host::HostList, ran: bool, what: impl FnOnce() -> String) {
        if !list.ported_queries().open() {
            return;
        }
        let mut q = list.ported_queries().state();
        if q.open.is_empty() {
            return;
        }
        for o in &mut q.open {
            o.draws += 1;
            o.recorded += u64::from(ran);
        }
        drop(q);
        #[cfg(feature = "diagnostics")]
        {
            count(C_DRAWS, 1);
            if !ran {
                count(C_DRAWS_DROPPED, 1);
            }
            *INSIDE.lock().unwrap_or_else(|e| e.into_inner()).entry(what()).or_default() += 1;
        }
        #[cfg(not(feature = "diagnostics"))]
        let _ = what;
    }

    /// Records `work`, a draw of the layer's own, into `list` outside the
    /// title's queries: the open segment ends before it and another begins
    /// after, so no query counts its samples.
    pub(crate) fn outside(list: &crate::host::HostList, work: impl FnOnce()) {
        if !list.ported_queries().open() {
            return work();
        }
        list.ported_queries().state().end_segment(list);
        work();
        list.ported_queries().state().begin_segment(list);
    }

    /// `list` is closed where its title list waits for a memory value
    /// (`crate::list` `cut`): the open segment ends there, and the open
    /// queries go on in the next part ([`take_over`]).
    pub(crate) fn hand_over(list: &crate::host::HostList) -> Vec<Open> {
        let mut q = list.ported_queries().state();
        q.end_segment(list);
        list.ported_queries().open.store(false, Ordering::Relaxed);
        let mut open = std::mem::take(&mut q.open);
        for o in &mut open {
            q.flush(list, o);
            o.cut = true;
        }
        open
    }

    /// The queries `open` of the part before `list` go on in it.
    pub(crate) fn take_over(list: &crate::host::HostList, open: Vec<Open>) {
        if open.is_empty() {
            return;
        }
        let mut q = list.ported_queries().state();
        for o in &open {
            q.hold(&o.answers);
        }
        q.open = open;
        q.begin_segment(list);
        list.ported_queries().open.store(true, Ordering::Relaxed);
    }

    /// Before `list` closes: its open segment ends, queries still open get the
    /// old answer, and the counts are resolved into the chunks' buffers.
    pub(crate) fn close(list: &crate::host::HostList) {
        use windows::Win32::Graphics::Direct3D12::D3D12_QUERY_TYPE_OCCLUSION;
        let mut q = list.ported_queries().state();
        if q.used == 0 && q.open.is_empty() {
            return;
        }
        q.end_segment(list);
        list.ported_queries().open.store(false, Ordering::Relaxed);
        for o in std::mem::take(&mut q.open) {
            count(C_OPEN_AT_CLOSE, 1);
            list.defer_write(o.answers.answer(o.index) as *mut u8, crate::queue::Written::Own(OLD), 8);
        }
        let used = q.used;
        for (i, chunk) in q.chunks.iter().enumerate() {
            let from = i as u32 * CHUNK;
            if from >= used {
                break;
            }
            // SAFETY: an open list; our heap and read-back buffer, the slots
            // begun and ended on this list.
            unsafe {
                list.list
                    .ResolveQueryData(&chunk.heap, D3D12_QUERY_TYPE_OCCLUSION, 0, (used - from).min(CHUNK), &chunk.back, 0)
            };
        }
    }

    /// `list` is reset: its slots are free, the answers it held let go.
    pub(crate) fn reset(list: &crate::host::HostList) {
        let mut q = list.ported_queries().state();
        q.used = 0;
        q.segment = None;
        q.open.clear();
        q.held.clear();
        list.ported_queries().open.store(false, Ordering::Relaxed);
    }
}

// The counters (diagnostics builds).
const C_BEGINS: usize = 0;
const C_ENDS: usize = 5;
const C_RESOLVES: usize = 10;
const C_RESOLVED: usize = 15;
const C_BEYOND: usize = 20;
const C_RESOLVED_BEYOND: usize = 21;
#[cfg(feature = "diagnostics")]
const C_NESTED: usize = 22;
#[cfg(feature = "diagnostics")]
const C_SEGMENTS: usize = 23;
#[cfg(feature = "diagnostics")]
const C_SPLIT: usize = 24;
#[cfg(feature = "diagnostics")]
const C_CUT: usize = 25;
const C_OPEN_AT_CLOSE: usize = 26;
const C_UNBEGUN: usize = 27;
const C_NONE_DRAWN: usize = 28;
const C_NO_SLOT: usize = 29;
const C_FULL: usize = 30;
const C_TWICE: usize = 31;
#[cfg(feature = "diagnostics")]
const C_SOME_DROPPED: usize = 32;
#[cfg(feature = "diagnostics")]
const C_BANDS: usize = 33;
#[cfg(feature = "diagnostics")]
const C_LATE: usize = 37;
#[cfg(feature = "diagnostics")]
const C_DRAWS: usize = 38;
#[cfg(feature = "diagnostics")]
const C_DRAWS_DROPPED: usize = 39;
const C_CHUNKS: usize = 40;
#[cfg(feature = "diagnostics")]
const COUNTERS: usize = 41;

#[cfg(feature = "diagnostics")]
static C: [AtomicU64; COUNTERS] = [const { AtomicU64::new(0) }; COUNTERS];

/// The most slots one host list took, the deepest nesting (since the last
/// report).
#[cfg(feature = "diagnostics")]
static SLOTS_MOST: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "diagnostics")]
static DEEPEST: AtomicU64 = AtomicU64::new(0);

/// The host pipelines and targets of draws inside queries, by description
/// (since the last report).
#[cfg(feature = "diagnostics")]
static INSIDE: std::sync::Mutex<std::collections::BTreeMap<String, u64>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn count(at: usize, n: u64) {
    #[cfg(feature = "diagnostics")]
    C[at].fetch_add(n, Ordering::Relaxed);
    #[cfg(not(feature = "diagnostics"))]
    let _ = (at, n);
}

/// A query type's place among the counters of each kind: the four types,
/// then the rest.
fn type_place(kind: u32) -> usize {
    match kind {
        OCCLUSION | BINARY_OCCLUSION | TIMESTAMP | PIPELINE_STATISTICS => kind as usize,
        _ => 4,
    }
}

/// The report's line (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    let c: Vec<u64> = C.iter().map(|v| v.swap(0, Ordering::Relaxed)).collect();
    let per = |i: usize| c[i] as f64 / frames;
    let types = |from: usize| {
        format!(
            "occlusion {:.1}, binary {:.1}, timestamp {:.1}, statistics {:.1}, other {:.1}",
            per(from),
            per(from + 1),
            per(from + 2),
            per(from + 3),
            per(from + 4)
        )
    };
    let mut inside: Vec<(String, u64)> =
        std::mem::take(&mut *INSIDE.lock().unwrap_or_else(|e| e.into_inner())).into_iter().collect();
    inside.sort_by(|a, b| b.1.cmp(&a.1));
    let shown: Vec<String> =
        inside.iter().take(6).map(|(what, n)| format!("{:.1} [{what}]", *n as f64 / frames)).collect();
    tracing::debug!(
        "  occlusion queries on the host, per frame: begins {}; ends {}; resolves {} of queries {}; outside the \
         heap's count: begun or ended {:.1}, resolved {:.1}; nesting: begins with another open {:.1}, deepest {}; \
         segments {:.1}; queries in more than one segment {:.1}, spanning a cut {:.1}; not counted (old answer): \
         open at a host list's close {:.1}, ended without a begin on the list {:.1}, no title draw reached the host \
         {:.1}, no host slot {:.1}, open set full {:.1}, begun again while open {:.1}; queries with some draws \
         dropped {:.1}; answers stored by value: 0 {:.1}, 1-16 {:.1}, 17-1023 {:.1}, 1024 or more {:.1}, with the \
         ending list not landed {:.1}; host slots at most {} a list, chunks made {:.1}; draws inside {:.1} (dropped \
         {:.1}), by host pipeline: {}",
        types(C_BEGINS),
        types(C_ENDS),
        types(C_RESOLVES),
        types(C_RESOLVED),
        per(C_BEYOND),
        per(C_RESOLVED_BEYOND),
        per(C_NESTED),
        DEEPEST.swap(0, Ordering::Relaxed),
        per(C_SEGMENTS),
        per(C_SPLIT),
        per(C_CUT),
        per(C_OPEN_AT_CLOSE),
        per(C_UNBEGUN),
        per(C_NONE_DRAWN),
        per(C_NO_SLOT),
        per(C_FULL),
        per(C_TWICE),
        per(C_SOME_DROPPED),
        per(C_BANDS),
        per(C_BANDS + 1),
        per(C_BANDS + 2),
        per(C_BANDS + 3),
        per(C_LATE),
        SLOTS_MOST.swap(0, Ordering::Relaxed),
        per(C_CHUNKS),
        per(C_DRAWS),
        per(C_DRAWS_DROPPED),
        if shown.is_empty() { "none".to_owned() } else { shown.join(", ") },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{E_NOINTERFACE, E_POINTER, S_FALSE, S_OK, slot};

    #[test]
    fn null_descriptions_are_rejected() {
        let mut heap = std::ptr::null();
        assert_eq!(
            create(std::ptr::null(), std::ptr::null(), &HEAP_IIDS[0], &mut heap),
            E_INVALIDARG
        );
        assert!(heap.is_null());
        // The description is checked first: a probe with no room for the
        // heap fails on it rather than answering S_FALSE.
        assert_eq!(
            create(
                std::ptr::null(),
                std::ptr::null(),
                &HEAP_IIDS[0],
                std::ptr::null_mut()
            ),
            E_INVALIDARG
        );
    }

    #[test]
    fn creation_without_an_out_pointer_only_probes() {
        let desc = Desc {
            kind: 1, // timestamps
            count: 64,
            nodes: 0,
        };
        // A known interface with no out pointer asks whether creation would
        // succeed; the heap is dropped instead of handed out.
        assert_eq!(
            create(std::ptr::null(), &desc, &HEAP_IIDS[0], std::ptr::null_mut()),
            S_FALSE
        );
        // A null interface id is tolerated: no interface, no heap.
        let mut heap = std::ptr::null();
        assert_eq!(
            create(std::ptr::null(), &desc, std::ptr::null(), &mut heap),
            E_NOINTERFACE
        );
        assert!(heap.is_null());
    }

    #[test]
    fn heaps_answer_their_interfaces_and_count_references() {
        let desc = Desc {
            kind: 0, // occlusion
            count: 8,
            nodes: 0,
        };
        let null = std::ptr::null();
        let mut heap = null;
        assert_eq!(create(null, &desc, &HEAP_IIDS[0], &mut heap), S_OK);
        assert!(!heap.is_null());
        let query = slot::<extern "system" fn(This, *const Iid, *mut This) -> HRESULT>(heap, 0x0);
        // Every interface the heap answers to hands out the same object.
        for iid in &HEAP_IIDS {
            let mut out = null;
            assert_eq!(query(heap, iid, &mut out), S_OK);
            assert_eq!(out as usize, heap as usize);
        }
        // An unknown interface writes null behind and reports it missing.
        let unknown = [0u8; 16];
        let mut out = heap;
        assert_eq!(query(heap, &unknown, &mut out), E_NOINTERFACE);
        assert!(out.is_null());
        // A null interface id is tolerated rather than matched.
        let mut out = heap;
        assert_eq!(query(heap, std::ptr::null(), &mut out), E_NOINTERFACE);
        assert!(out.is_null());
        // No room for the answer is a pointer error.
        assert_eq!(query(heap, &unknown, std::ptr::null_mut()), E_POINTER);
        // References: one from creation, four from the queries, one added;
        // each release hands back what is left, the last frees the heap.
        assert_eq!(slot::<extern "system" fn(This) -> u32>(heap, 0x8)(heap), 6);
        let release = slot::<extern "system" fn(This) -> u32>(heap, 0x10);
        for left in [5, 4, 3, 2, 1, 0] {
            assert_eq!(release(heap), left);
        }
    }
}
