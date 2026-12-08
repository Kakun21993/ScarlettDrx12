//! `DARNER_BARRIER_BATCH=1` (off): the barriers the layer makes on a host list are queued and recorded
//! as one `ResourceBarrier` call just before the list's next piece of work, merged where that is the
//! same to the card.
//!
//! Why: at a standstill (853x480) a frame made 2,488 `ResourceBarrier` calls for 3,529 barriers
//! before 2,355 dispatches: one call per texture moved to its state (`crate::list::ensure_state`),
//! the title's waits each a global UAV barrier in a call of its own, the clamp of indirect arguments
//! before and after its pass. Each call is a wait the driver may make on the card; the barriers of one
//! call are one. `DARNER_BARRIER_STATS=1` counts what comes before each dispatch (`crate::barstat`).
//!
//! The queue lives with the host list (`crate::barstat::Shared`) and is reached through the thread
//! that records into the list now (`crate::barstat::home`, set where a title call takes its host
//! list). What queues: the title's barriers and waits (always), and, only inside the scope of a
//! title draw, dispatch, mesh dispatch or indirect execution (`crate::barstat::queue_here`, taken
//! by `crate::draw::State`), textures moved for a use (`ensure_state`), the clamp's barriers and
//! the depth twins' (`crate::barstat::rb_for`). Outside that scope these, and any other barrier of
//! ours on the list, are recorded at once with the queue before them, in order, in one call
//! (`crate::barstat::rb`), so the queue is empty after them; inside the layer's own work in the
//! title's list (`crate::list::run_external`: DLSS, frame generation's inputs, ray-tracing
//! structures) nothing queues at all (`crate::barstat::unqueued`): those libraries record into the
//! list themselves. Every piece of work on a host list that can follow queued barriers is preceded
//! by `crate::barstat::work`, which records the queue first: draws, dispatches, indirect
//! executions, copies (`crate::marks::copy` stands before each of ours), clears, resolves, queries,
//! predication, discards, enhanced barriers, the layer's work in the title's list, and the list's
//! close. A reset drops the queue with the recording.
//!
//! Merging (no work lies between queued barriers): A->B then B->A of one subresource is dropped,
//! leaving a UAV barrier on the resource if A is unordered access; A->B then B->C becomes A->C; a
//! global UAV barrier after another is dropped; a UAV barrier on one resource is dropped where a
//! global one (no flags) is queued before or after it (the global one orders every UAV access before
//! the next work after every one since the last, which is all the other did). Nothing else merges
//! across another barrier on the same resource, so barriers on one resource keep their order. Two
//! transitions of one subresource that are left (or one of all subresources and one of a part) go
//! into two calls.
//!
//! `DARNER_BARRIER_BATCH=check`: batched as with `1`, and the methods of the host lists' command
//! lists that record work (and `ResourceBarrier`, `Close`) are watched (their method table entries
//! replaced, in place): a call on a list whose queue holds barriers, outside of our own flush, is a
//! miss, counted on the frame line of `DARNER_BARRIER_STATS=1` (and logged once); the queue is then
//! recorded first, so the run stays right. The count must stay 0.

use std::ffi::c_void;
use windows::Win32::Graphics::Direct3D12::*;

/// The subresource number that stands for all of them.
const ALL: u32 = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;

/// A queued barrier, its resources by address (the queue's owner holds them).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Bar {
    Transition { res: usize, sub: u32, before: i32, after: i32, flags: i32 },
    /// `res` 0: on every resource.
    Uav { res: usize, flags: i32 },
    Aliasing { before: usize, after: usize, flags: i32 },
}

impl Bar {
    /// The barrier `b` names, by value.
    pub(crate) fn of(b: &D3D12_RESOURCE_BARRIER) -> Option<Bar> {
        use windows::core::Interface;
        let at = |r: &Option<ID3D12Resource>| r.as_ref().map_or(0, |r| r.as_raw() as usize);
        let flags = b.Flags.0;
        // SAFETY: the type says which member is set.
        unsafe {
            match b.Type {
                D3D12_RESOURCE_BARRIER_TYPE_TRANSITION => {
                    let t = &b.Anonymous.Transition;
                    Some(Bar::Transition {
                        res: at(&t.pResource),
                        sub: t.Subresource,
                        before: t.StateBefore.0,
                        after: t.StateAfter.0,
                        flags,
                    })
                }
                D3D12_RESOURCE_BARRIER_TYPE_UAV => Some(Bar::Uav { res: at(&b.Anonymous.UAV.pResource), flags }),
                D3D12_RESOURCE_BARRIER_TYPE_ALIASING => {
                    let a = &b.Anonymous.Aliasing;
                    Some(Bar::Aliasing { before: at(&a.pResourceBefore), after: at(&a.pResourceAfter), flags })
                }
                _ => None,
            }
        }
    }

    /// The barrier for the host, borrowing the resources (the queue's owner holds them).
    pub(crate) fn host(self) -> D3D12_RESOURCE_BARRIER {
        // SAFETY: an address of a live resource, or 0 for none; borrowed, never released through it.
        let res = |at: usize| -> std::mem::ManuallyDrop<Option<ID3D12Resource>> {
            std::mem::ManuallyDrop::new(unsafe { std::mem::transmute::<usize, Option<ID3D12Resource>>(at) })
        };
        match self {
            Bar::Transition { res: r, sub, before, after, flags } => D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAGS(flags),
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: res(r),
                        Subresource: sub,
                        StateBefore: D3D12_RESOURCE_STATES(before),
                        StateAfter: D3D12_RESOURCE_STATES(after),
                    }),
                },
            },
            Bar::Uav { res: r, flags } => D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                Flags: D3D12_RESOURCE_BARRIER_FLAGS(flags),
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: res(r) }),
                },
            },
            Bar::Aliasing { before, after, flags } => D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
                Flags: D3D12_RESOURCE_BARRIER_FLAGS(flags),
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                        pResourceBefore: res(before),
                        pResourceAfter: res(after),
                    }),
                },
            },
        }
    }

    /// Whether it names `res` (an aliasing barrier's 0 names every resource).
    fn names(self, res: usize) -> bool {
        match self {
            Bar::Transition { res: r, .. } => r == res,
            Bar::Uav { res: r, .. } => r == res,
            Bar::Aliasing { before, after, .. } => before == res || after == res || before == 0 || after == 0,
        }
    }
}

/// Barriers waiting for a host list's next piece of work, merged as they come.
#[derive(Default)]
pub(crate) struct Queue {
    bars: Vec<Bar>,
    /// Barriers asked for and dropped by merging, since the last [`Queue::take_merged`].
    merged: u32,
}

impl Queue {
    pub(crate) fn is_empty(&self) -> bool {
        self.bars.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.bars.len()
    }

    pub(crate) fn clear(&mut self) {
        self.bars.clear();
    }

    pub(crate) fn take_merged(&mut self) -> u32 {
        std::mem::take(&mut self.merged)
    }

    /// Adds `b` after what is queued, merged with it where that is the same to the card.
    pub(crate) fn push(&mut self, b: Bar) {
        match b {
            Bar::Uav { res: 0, flags } => {
                if self.bars.contains(&Bar::Uav { res: 0, flags }) {
                    self.merged += 1;
                    return;
                }
                if flags == 0 {
                    // It covers the UAV barriers on single resources queued before it.
                    let before = self.bars.len();
                    self.bars.retain(|q| !matches!(q, Bar::Uav { res, flags: 0 } if *res != 0));
                    self.merged += (before - self.bars.len()) as u32;
                }
            }
            // (A resource's own: the arm above takes the one on every resource.)
            Bar::Uav { flags: 0, .. } if self.bars.contains(&Bar::Uav { res: 0, flags: 0 }) => {
                // A UAV barrier on every resource is queued: it covers this one.
                self.merged += 1;
                return;
            }
            Bar::Transition { res, sub, before, after, flags: 0 } if res != 0 => {
                // The last barrier on the same resource, if it is this subresource's move into `before`.
                if let Some(i) = self.bars.iter().rposition(|q| q.names(res))
                    && let Bar::Transition { sub: s, before: first, after: a, flags: 0, .. } = self.bars[i]
                    && s == sub
                    && a == before
                {
                    self.merged += 1;
                    if first == after {
                        // Back where it was: a UAV barrier stays if it was in unordered access.
                        if first & D3D12_RESOURCE_STATE_UNORDERED_ACCESS.0 != 0 {
                            self.bars[i] = Bar::Uav { res, flags: 0 };
                        } else {
                            self.bars.remove(i);
                            self.merged += 1;
                        }
                    } else {
                        self.bars[i] = Bar::Transition { res, sub, before: first, after, flags: 0 };
                    }
                    return;
                }
            }
            _ => {}
        }
        self.bars.push(b);
    }

    /// The queue as host calls, in order: one, unless two transitions of one subresource are left
    /// in it (each later one starts a call of its own). The queue is left empty.
    pub(crate) fn calls(&mut self) -> Vec<Vec<D3D12_RESOURCE_BARRIER>> {
        let mut calls: Vec<Vec<D3D12_RESOURCE_BARRIER>> = Vec::new();
        let mut moved: Vec<(usize, u32)> = Vec::new();
        for b in self.bars.drain(..) {
            if let Bar::Transition { res, sub, .. } = b {
                let clash = moved.iter().any(|&(r, s)| r == res && (s == sub || s == ALL || sub == ALL));
                if clash {
                    calls.push(Vec::new());
                    moved.clear();
                }
                moved.push((res, sub));
            }
            if calls.is_empty() {
                calls.push(Vec::new());
            }
            calls.last_mut().expect("a call").push(b.host());
        }
        calls
    }

    #[cfg(test)]
    fn bars(&self) -> &[Bar] {
        &self.bars
    }
}

/// The watch of `DARNER_BARRIER_BATCH=check`: method table entries of host command lists replaced in
/// place, each counting a call made while the list's queue holds barriers.
pub(crate) mod check {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::sync::{Mutex, RwLock};
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
    use windows::core::{HRESULT, Interface};

    /// Queued barriers found at a work call or close that did not record them first.
    pub(crate) static MISSES: AtomicU64 = AtomicU64::new(0);

    /// Method tables changed, each with what its entries held before (by slot; 0: not changed).
    static TABLES: RwLock<Vec<(usize, Vec<usize>)>> = RwLock::new(Vec::new());

    /// Host lists whose queue holds barriers, by command list address.
    #[allow(clippy::type_complexity)]
    pub(crate) static PENDING: Mutex<Vec<(usize, std::sync::Arc<crate::barstat::Shared>)>> = Mutex::new(Vec::new());

    thread_local! {
        /// Our own flush is recording the queue: its calls are not misses.
        pub(crate) static FLUSHING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// A watched method was called on `this`: a miss if its queue holds barriers (they are recorded
    /// now, before the call).
    fn missed(this: *mut c_void) {
        if FLUSHING.get() {
            return;
        }
        let shared = {
            let pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
            pending.iter().find(|(at, _)| *at == this as usize).map(|(_, s)| s.clone())
        };
        let Some(shared) = shared else { return };
        // SAFETY: `this` is the live command list the method was called on.
        let Some(list) = (unsafe { ID3D12GraphicsCommandList::from_raw_borrowed(&this) }) else { return };
        let n = shared.flush_now(list);
        if n > 0 {
            static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if MISSES.fetch_add(n as u64, Relaxed) == 0 && !SAID.swap(true, Relaxed) {
                tracing::warn!(
                    queued = n,
                    backtrace = %std::backtrace::Backtrace::force_capture(),
                    "DARNER_BARRIER_BATCH=check: a host list recorded work while barriers waited in its queue"
                );
            }
        }
    }

    /// What the table of `this` held at `slot` before.
    fn original(this: *mut c_void, slot: usize) -> usize {
        // SAFETY: a live COM object starts with its table's address.
        let table = unsafe { *this.cast::<usize>() };
        let tables = TABLES.read().unwrap_or_else(|e| e.into_inner());
        tables.iter().find(|(t, _)| *t == table).map_or(0, |(_, o)| o[slot])
    }

    macro_rules! slot {
        ($vtbl:ident . $name:ident) => {
            std::mem::offset_of!($vtbl, $name) / size_of::<usize>()
        };
    }

    macro_rules! watched {
        ($($vtbl:ident . $name:ident ( $($a:ident : $t:ty),* ) $(-> $r:ty)?;)*) => {
            $(
                #[allow(non_snake_case)]
                unsafe extern "system" fn $name(this: *mut c_void $(, $a: $t)*) $(-> $r)? {
                    missed(this);
                    // SAFETY: the entry the object's table held for this method, of its type.
                    let f: unsafe extern "system" fn(*mut c_void $(, $t)*) $(-> $r)? =
                        unsafe { std::mem::transmute::<usize, _>(original(this, slot!($vtbl.$name))) };
                    // SAFETY: the caller's.
                    unsafe { f(this $(, $a)*) }
                }
            )*
            /// The entries replaced: slot, ours, whether only a table of `ID3D12GraphicsCommandList7` has it.
            fn entries() -> Vec<(usize, usize, bool)> {
                vec![$({
                    // The compiler checks the function's type here.
                    let _ = |v: &mut $vtbl| v.$name = $name;
                    (slot!($vtbl.$name), $name as *const () as usize, stringify!($vtbl) != "ID3D12GraphicsCommandList_Vtbl")
                }),*]
            }
        };
    }

    watched! {
        ID3D12GraphicsCommandList_Vtbl.Close() -> HRESULT;
        ID3D12GraphicsCommandList_Vtbl.DrawInstanced(a: u32, b: u32, c: u32, d: u32);
        ID3D12GraphicsCommandList_Vtbl.DrawIndexedInstanced(a: u32, b: u32, c: u32, d: i32, e: u32);
        ID3D12GraphicsCommandList_Vtbl.Dispatch(a: u32, b: u32, c: u32);
        ID3D12GraphicsCommandList_Vtbl.CopyBufferRegion(a: *mut c_void, b: u64, c: *mut c_void, d: u64, e: u64);
        ID3D12GraphicsCommandList_Vtbl.CopyTextureRegion(a: *const D3D12_TEXTURE_COPY_LOCATION, b: u32, c: u32, d: u32, e: *const D3D12_TEXTURE_COPY_LOCATION, f: *const D3D12_BOX);
        ID3D12GraphicsCommandList_Vtbl.CopyResource(a: *mut c_void, b: *mut c_void);
        ID3D12GraphicsCommandList_Vtbl.ResolveSubresource(a: *mut c_void, b: u32, c: *mut c_void, d: u32, e: DXGI_FORMAT);
        ID3D12GraphicsCommandList_Vtbl.ResourceBarrier(a: u32, b: *const D3D12_RESOURCE_BARRIER);
        ID3D12GraphicsCommandList_Vtbl.ClearDepthStencilView(a: D3D12_CPU_DESCRIPTOR_HANDLE, b: D3D12_CLEAR_FLAGS, c: f32, d: u8, e: u32, f: *const RECT);
        ID3D12GraphicsCommandList_Vtbl.ClearRenderTargetView(a: D3D12_CPU_DESCRIPTOR_HANDLE, b: *const f32, c: u32, d: *const RECT);
        ID3D12GraphicsCommandList_Vtbl.ClearUnorderedAccessViewUint(a: D3D12_GPU_DESCRIPTOR_HANDLE, b: D3D12_CPU_DESCRIPTOR_HANDLE, c: *mut c_void, d: *const u32, e: u32, f: *const RECT);
        ID3D12GraphicsCommandList_Vtbl.ClearUnorderedAccessViewFloat(a: D3D12_GPU_DESCRIPTOR_HANDLE, b: D3D12_CPU_DESCRIPTOR_HANDLE, c: *mut c_void, d: *const f32, e: u32, f: *const RECT);
        ID3D12GraphicsCommandList_Vtbl.DiscardResource(a: *mut c_void, b: *const D3D12_DISCARD_REGION);
        ID3D12GraphicsCommandList_Vtbl.BeginQuery(a: *mut c_void, b: D3D12_QUERY_TYPE, c: u32);
        ID3D12GraphicsCommandList_Vtbl.EndQuery(a: *mut c_void, b: D3D12_QUERY_TYPE, c: u32);
        ID3D12GraphicsCommandList_Vtbl.ResolveQueryData(a: *mut c_void, b: D3D12_QUERY_TYPE, c: u32, d: u32, e: *mut c_void, f: u64);
        ID3D12GraphicsCommandList_Vtbl.SetPredication(a: *mut c_void, b: u64, c: D3D12_PREDICATION_OP);
        ID3D12GraphicsCommandList_Vtbl.ExecuteIndirect(a: *mut c_void, b: u32, c: *mut c_void, d: u64, e: *mut c_void, f: u64);
        ID3D12GraphicsCommandList1_Vtbl.ResolveSubresourceRegion(a: *mut c_void, b: u32, c: u32, d: u32, e: *mut c_void, f: u32, g: *const RECT, h: DXGI_FORMAT, i: D3D12_RESOLVE_MODE);
        ID3D12GraphicsCommandList2_Vtbl.WriteBufferImmediate(a: u32, b: *const D3D12_WRITEBUFFERIMMEDIATE_PARAMETER, c: *const D3D12_WRITEBUFFERIMMEDIATE_MODE);
        ID3D12GraphicsCommandList4_Vtbl.BuildRaytracingAccelerationStructure(a: *const D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC, b: u32, c: *const D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC);
        ID3D12GraphicsCommandList4_Vtbl.EmitRaytracingAccelerationStructurePostbuildInfo(a: *const D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC, b: u32, c: *const u64);
        ID3D12GraphicsCommandList4_Vtbl.CopyRaytracingAccelerationStructure(a: u64, b: u64, c: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE);
        ID3D12GraphicsCommandList6_Vtbl.DispatchMesh(a: u32, b: u32, c: u32);
        ID3D12GraphicsCommandList7_Vtbl.Barrier(a: u32, b: *const D3D12_BARRIER_GROUP);
    }

    /// Watches the methods of `list`'s table (once per table).
    pub(crate) fn watch(list: &ID3D12GraphicsCommandList) {
        use crate::memcalls::sys::{PAGE_READWRITE, VirtualProtect};
        let this = list.as_raw();
        // SAFETY: a live COM object starts with its table's address.
        let table = unsafe { *this.cast::<usize>() };
        if TABLES.read().unwrap_or_else(|e| e.into_inner()).iter().any(|(t, _)| *t == table) {
            return;
        }
        // The newer methods only where the same object, with the same table, answers for the newer list.
        let newer = list
            .cast::<ID3D12GraphicsCommandList7>()
            // SAFETY: as above.
            .is_ok_and(|l7| l7.as_raw() == this && unsafe { *l7.as_raw().cast::<usize>() } == table);
        let entries: Vec<_> = entries().into_iter().filter(|e| newer || !e.2).collect();
        let most = entries.iter().map(|e| e.0).max().unwrap_or(0);
        let mut before = vec![0usize; most + 1];
        for &(slot, _, _) in &entries {
            // SAFETY: the table holds this method (the object answers for the interface).
            before[slot] = unsafe { *(table as *const usize).add(slot) };
        }
        {
            let mut tables = TABLES.write().unwrap_or_else(|e| e.into_inner());
            if tables.iter().any(|(t, _)| *t == table) {
                return;
            }
            tables.push((table, before));
        }
        for (slot, ours, _) in entries {
            let at = (table as *mut usize).wrapping_add(slot);
            let mut was = 0;
            // SAFETY: the entry's own bytes, made writable for the write and protected again; a
            // pointer-sized aligned store, seen whole by threads calling through the table.
            unsafe {
                if VirtualProtect(at.cast(), size_of::<usize>(), PAGE_READWRITE, &mut was) == 0 {
                    continue;
                }
                std::ptr::write_volatile(at, ours);
                let mut ignored = 0;
                VirtualProtect(at.cast(), size_of::<usize>(), was, &mut ignored);
            }
        }
        tracing::info!(table = format_args!("{table:#x}"), "DARNER_BARRIER_BATCH=check: a host list method table watched");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: i32 = 0x40 | 0x80;
    const U: i32 = 0x8;
    const T: i32 = 0x4;
    const C: i32 = 0x800;

    fn t(res: usize, before: i32, after: i32) -> Bar {
        Bar::Transition { res, sub: ALL, before, after, flags: 0 }
    }

    #[test]
    fn a_move_and_its_return_go_and_a_uav_barrier_stays_where_it_was_unordered() {
        let mut q = Queue::default();
        q.push(t(1, R, T));
        q.push(t(1, T, R));
        assert!(q.is_empty());
        q.push(t(2, U, R));
        q.push(t(2, R, U));
        assert_eq!(q.bars(), [Bar::Uav { res: 2, flags: 0 }]);
    }

    #[test]
    fn two_moves_become_one_and_a_second_global_wait_goes() {
        let mut q = Queue::default();
        q.push(Bar::Uav { res: 0, flags: 0 });
        q.push(t(1, R, U));
        q.push(Bar::Uav { res: 0, flags: 0 });
        q.push(t(1, U, C));
        assert_eq!(q.bars(), [Bar::Uav { res: 0, flags: 0 }, t(1, R, C)]);
        assert_eq!(q.take_merged(), 2);
    }

    #[test]
    fn nothing_merges_across_another_barrier_on_the_resource() {
        let mut q = Queue::default();
        q.push(t(1, R, U));
        q.push(Bar::Uav { res: 1, flags: 0 });
        q.push(t(1, U, R));
        q.push(Bar::Aliasing { before: 0, after: 3, flags: 0 });
        q.push(t(4, R, U));
        // A part of a texture, then all of it: kept apart.
        q.push(Bar::Transition { res: 5, sub: 2, before: R, after: U, flags: 0 });
        q.push(t(5, U, R));
        assert_eq!(q.len(), 7);
        // The aliasing barrier names every resource: what follows it on 4 keeps its place.
        assert_eq!(q.bars()[4], t(4, R, U));
    }

    #[test]
    fn two_moves_of_one_subresource_left_in_the_queue_go_in_two_calls_in_order() {
        let mut q = Queue::default();
        q.push(t(1, R, U));
        q.push(Bar::Uav { res: 1, flags: 0 });
        q.push(t(1, U, R));
        q.push(t(2, R, U));
        let calls = q.calls();
        assert!(q.is_empty());
        let shape: Vec<Vec<Option<Bar>>> = calls.iter().map(|c| c.iter().map(Bar::of).collect()).collect();
        assert_eq!(
            shape,
            vec![vec![Some(t(1, R, U)), Some(Bar::Uav { res: 1, flags: 0 })], vec![Some(t(1, U, R)), Some(t(2, R, U))]]
        );
        // The borrowed fake addresses are never released: the barriers are forgotten.
        for call in calls {
            std::mem::forget(call);
        }
    }

    #[test]
    fn a_global_uav_barrier_covers_those_on_single_resources_before_and_after_it() {
        let mut q = Queue::default();
        q.push(Bar::Uav { res: 1, flags: 0 });
        q.push(t(2, R, U));
        q.push(Bar::Uav { res: 0, flags: 0 });
        q.push(Bar::Uav { res: 3, flags: 0 });
        assert_eq!(q.bars(), [t(2, R, U), Bar::Uav { res: 0, flags: 0 }]);
        assert_eq!(q.take_merged(), 2);
        // A split one is not a plain wait: kept.
        q.push(Bar::Uav { res: 4, flags: 1 });
        assert_eq!(q.len(), 3);
        // Without a global one, a resource's own stays.
        let mut q = Queue::default();
        q.push(Bar::Uav { res: 1, flags: 0 });
        q.push(Bar::Uav { res: 2, flags: 0 });
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn split_barriers_are_never_merged() {
        let mut q = Queue::default();
        q.push(Bar::Transition { res: 1, sub: ALL, before: R, after: U, flags: 1 });
        q.push(Bar::Transition { res: 1, sub: ALL, before: U, after: R, flags: 2 });
        assert_eq!(q.len(), 2);
    }
}
