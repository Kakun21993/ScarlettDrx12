//! The mip handles' copies ahead of a submission's lists, and their levels read back (from the
//! port source's `Host::texture_send`, `Host::mips_send` and `Host::read_now`, GPL-3.0 as ours).
//!
//! Only with the mip streaming replacements placed (`crate::mips::installed`): Darner's
//! submission calls [`Host::texture_send`] then, and not otherwise.
//!
//! The port source records these copies on a list of its small-list pool, sent on the graphics
//! queue ahead of the submission's lists. Darner's submission has no such pool: the copies go on
//! a list of this module's own (a few kept, each reused once the card has run it, by a fence of
//! its own), sent on the same queue before the submission's lists are, so every list of the
//! submission and after runs behind them. The registry's textures are read only through views
//! in Darner's host heaps, by lists of that queue. (With `DARNER_TWO_QUEUES` a list may run on the
//! compute queue as well: not ordered behind these copies. Not with the arena so far.)

use std::collections::VecDeque;
use std::sync::Mutex;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::Interface;

use super::{Host, fail, finished, retire};

/// A list of this module's, its allocator, and the fence value its last run signals.
struct Own {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    ran: u64,
}

// SAFETY: D3D12 objects, used under the pool's lock or by the one thread that took one.
unsafe impl Send for Own {}

struct Pool {
    fence: ID3D12Fence,
    signaled: u64,
    idle: VecDeque<Own>,
}

// SAFETY: as above.
unsafe impl Send for Pool {}

static POOL: Mutex<Option<Pool>> = Mutex::new(None);

/// Lists of this module's kept at most.
const KEPT: usize = 8;

fn transition(texture: &ID3D12Resource, from: D3D12_RESOURCE_STATES, to: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer, not released by the barrier (`ManuallyDrop`).
                pResource: unsafe { std::mem::transmute_copy(texture) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: from,
                StateAfter: to,
            }),
        },
    }
}

impl Host {
    /// A list of this module's, reset and open: one the card has finished, or a new one.
    fn mips_list(&self) -> Option<Own> {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        if pool.is_none() {
            // SAFETY: a plain fence of our own.
            let fence: ID3D12Fence = unsafe { self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
            *pool = Some(Pool { fence, signaled: 0, idle: VecDeque::new() });
        }
        let p = pool.as_mut()?;
        // SAFETY: our fence.
        let done = unsafe { p.fence.GetCompletedValue() };
        let reusable = p.idle.front().is_some_and(|o| o.ran <= done);
        let own = if reusable {
            p.idle.pop_front()?
        } else {
            drop(pool);
            // SAFETY: plain objects of our own.
            unsafe {
                let allocator: ID3D12CommandAllocator = self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).ok()?;
                let list: ID3D12GraphicsCommandList =
                    self.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).ok()?;
                // Named, so device-removed data says which list stopped when one of these did
                // (without markers, which only diagnostics builds keep).
                let _ = list.SetName(windows::core::w!("darner mips: the mip handles' copies"));
                list.Close().ok()?;
                Own { allocator, list, ran: 0 }
            }
        };
        // SAFETY: the card has finished the list's last run (its fence value is reached).
        unsafe {
            own.allocator.Reset().ok()?;
            own.list.Reset(&own.allocator, None).ok()?;
        }
        Some(own)
    }

    /// Closes `own`, sends it on the graphics queue, and keeps it for reuse once it has run.
    fn mips_send_list(&self, mut own: Own, what: &str) {
        // SAFETY: an open list of ours, recorded with live objects held until it has run.
        let sent = unsafe {
            (|| -> windows::core::Result<()> {
                // Named in device-removed data's breadcrumbs when they are kept
                // (`DARNER_D3D12_DRED`).
                if super::dred_kept().1 {
                    let text: Vec<u16> = format!("darner mips: {what}").encode_utf16().chain([0]).collect();
                    own.list.SetMarker(0, Some(text.as_ptr().cast()), 2 * text.len() as u32);
                }
                own.list.Close()?;
                // The layer's own work on the direct queue: a compute
                // submission on the second queue waits for it
                // (`super::compute_queue`, `WHY_MAIN`).
                let _cq = super::compute_queue::to_queue(&self.queue);
                self.queue.ExecuteCommandLists(&[Some(own.list.cast::<ID3D12CommandList>()?)]);
                Ok(())
            })()
        };
        if let Err(e) = sent {
            fail(format_args!("{what} could not be sent ({e})"));
        }
        self.card_sent();
        super::mipsguard::add(super::mipsguard::LISTS, 1);
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        let Some(p) = pool.as_mut() else { return };
        p.signaled += 1;
        own.ran = p.signaled;
        // SAFETY: our queue and fence.
        let _ = unsafe { self.queue.Signal(&p.fence, p.signaled) };
        // Always kept until the card has run it: letting go of a list and its allocator the
        // card is still running frees memory under it (the device is lost). Only lists the card
        // has finished are let go once more than `KEPT` wait here.
        p.idle.push_back(own);
        // SAFETY: our fence.
        let done = unsafe { p.fence.GetCompletedValue() };
        while p.idle.len() > KEPT && p.idle.front().is_some_and(|o| o.ran <= done) {
            p.idle.pop_front();
        }
    }

    /// Ahead of submission `number`'s lists (the port source's `texture_send`): the mip
    /// handles' uploads and card copies ([`Host::mips_send`]), what the registry's events queued
    /// (the slots of released textures left to linger, the slots to make again), the held slots
    /// whose texture's copy now runs before every list that may read them, and last the slots
    /// whose released texture no list reads any more, made null.
    pub(crate) fn texture_send(&self, number: u64) {
        self.mips_send(number);
        if let Some(drained) = crate::texevents::take() {
            self.texture_drain(number, drained);
        }
        let due = crate::texevents::due();
        if !due.is_empty() {
            let began = std::time::Instant::now();
            for handle in due {
                crate::descriptor::mirror_now(handle);
                crate::texevents::tried(handle);
            }
            crate::texevents::flips_took(began.elapsed().as_micros() as u64);
        }
        for (handle, hosted) in crate::texevents::lingered(finished()) {
            if let Some(texture) = hosted.made()
                && crate::descriptor::unmake_shown(handle, texture)
            {
                crate::texevents::nulled();
            }
        }
    }

    /// [`Host::texture_send`]'s drain of what the events queued (the port source's
    /// `texture_drain`). In Darner only the mip handles are the registry's, and their copies are
    /// [`Host::mips_send`]'s; uploads of placed memory's events would come here too.
    fn texture_drain(&self, number: u64, drained: crate::texevents::Drained) {
        for (handle, hosted) in drained.unbind {
            crate::texevents::linger(handle, hosted, number);
        }
        if !drained.uploads.is_empty() {
            let read = crate::texevents::shader_read();
            let Some(own) = self.mips_list() else {
                fail(format_args!("no host list for the texture events' uploads"));
            };
            let mut seen = std::collections::BTreeSet::new();
            let textures: Vec<(&crate::texevents::Hosted, &ID3D12Resource)> = drained
                .uploads
                .iter()
                .map(|u| &*u.hosted)
                .filter(|h| seen.insert(std::ptr::from_ref(*h) as usize))
                .filter_map(|h| Some((h, h.texture(crate::texevents::Maker::Drain)?)))
                .collect();
            let to_copy: Vec<D3D12_RESOURCE_BARRIER> = textures
                .iter()
                .filter(|(h, _)| h.ready())
                .map(|(_, texture)| transition(texture, read, D3D12_RESOURCE_STATE_COPY_DEST))
                .collect();
            let to_read: Vec<D3D12_RESOURCE_BARRIER> =
                textures.iter().map(|(_, texture)| transition(texture, D3D12_RESOURCE_STATE_COPY_DEST, read)).collect();
            // SAFETY: an open list of ours; live textures and upload buffers (retired below),
            // footprints inside them.
            unsafe {
                if !to_copy.is_empty() {
                    own.list.ResourceBarrier(&to_copy);
                }
                for upload in &drained.uploads {
                    let Some((buffer, copies)) = upload.copies() else { continue };
                    let Some(texture) = upload.hosted.made() else { continue };
                    for (subresource, footprint) in copies {
                        let to = D3D12_TEXTURE_COPY_LOCATION {
                            pResource: std::mem::transmute_copy(texture),
                            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: subresource },
                        };
                        let from = D3D12_TEXTURE_COPY_LOCATION {
                            pResource: std::mem::transmute_copy(buffer),
                            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
                        };
                        own.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                    }
                }
                if !to_read.is_empty() {
                    own.list.ResourceBarrier(&to_read);
                }
            }
            drop(to_copy);
            drop(to_read);
            self.mips_send_list(own, "the texture events' uploads");
            for (h, _) in &textures {
                h.set_sent(number);
            }
        }
        for upload in drained.uploads {
            if let Some(buffer) = upload.buffer() {
                retire(buffer);
            }
        }
        for handle in drained.mirrors {
            crate::descriptor::mirror_now(handle);
        }
    }

    /// The mip handles' queued uploads and card copies, in the order they were queued, on one
    /// list ahead of submission `number`'s (the port source's `mips_send`): each texture moved to
    /// the copy state it needs from the state the last op left it in, and every texture to its
    /// resting state at the end. A texture that became a handle's is recorded as copied ahead of
    /// this submission and becomes the handle's entry if it waited behind it, and the slots
    /// showing the handle are made again (`crate::texevents::hold` keeps each on its old texture
    /// until the new one's copies run before every list that can read it).
    fn mips_send(&self, number: u64) {
        use crate::mips::Op;
        use crate::texevents::Hosted;
        crate::mips::submission();
        super::mipsguard::tick();
        let ops = crate::mips::take();
        if ops.is_empty() {
            return;
        }
        struct Seen {
            hosted: std::sync::Arc<Hosted>,
            texture: ID3D12Resource,
            state: D3D12_RESOURCE_STATES,
            /// The state it ends the list in: its resting state, or for the
            /// host copy of an object at a loaded handle the state the
            /// title's lists left it in (Darner's lists move that object's
            /// copy by the title's barriers, from the state they recorded).
            end: D3D12_RESOURCE_STATES,
            /// Whether an object's host copy tracks its state.
            object: bool,
            /// Cut from a block and never drained: an aliasing barrier goes ahead of its first
            /// copy ([`super::mipsguard`]).
            fresh: bool,
        }
        // Where the card has each texture: held from the first look to the
        // textures' `drained`, so an object made meanwhile starts where this
        // list leaves the card (`crate::resource::HandleStates`).
        let mut states = crate::resource::handle_states();
        let mut find = |seen: &mut Vec<Seen>, hosted: &std::sync::Arc<Hosted>| -> Option<usize> {
            if let Some(i) = seen.iter().position(|s| std::sync::Arc::ptr_eq(&s.hosted, hosted)) {
                return Some(i);
            }
            let texture = hosted.texture(crate::texevents::Maker::Drain)?.clone();
            let (now, end, object) = states.drain_states(&texture, hosted.ready(), hosted.rest().0 as u32);
            if object {
                // The registry's views read it in the shader-read states.
                const SHADER_READ: u32 = 0x40 | 0x80;
                super::mipsguard::add(super::mipsguard::FROM_OBJECT, 1);
                if now & SHADER_READ != SHADER_READ {
                    super::mipsguard::add(super::mipsguard::OBJECT_AWAY, 1);
                }
            }
            let fresh = !hosted.ready() && !object && crate::pool::is_pooled(&texture);
            let (state, end) = (D3D12_RESOURCE_STATES(now as i32), D3D12_RESOURCE_STATES(end as i32));
            seen.push(Seen { hosted: hosted.clone(), texture, state, end, object, fresh });
            Some(seen.len() - 1)
        };
        /// A fresh texture's aliasing barrier, once, ahead of its first copy.
        fn activate(seen: &mut [Seen], i: usize, barriers: &mut Vec<D3D12_RESOURCE_BARRIER>) {
            if std::mem::take(&mut seen[i].fresh) {
                super::mipsguard::add(super::mipsguard::ALIASED, 1);
                barriers.push(D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                            pResourceBefore: std::mem::ManuallyDrop::new(None),
                            // SAFETY: a borrowed pointer the barrier never releases.
                            pResourceAfter: unsafe { std::mem::transmute_copy(&seen[i].texture) },
                        }),
                    },
                });
            }
        }
        fn move_to(seen: &mut [Seen], i: usize, state: D3D12_RESOURCE_STATES, barriers: &mut Vec<D3D12_RESOURCE_BARRIER>) {
            if seen[i].state != state {
                barriers.push(transition(&seen[i].texture, seen[i].state, state));
                seen[i].state = state;
            }
        }
        let Some(own) = self.mips_list() else {
            fail(format_args!("no host list for the mip handles' copies"));
        };
        let list = &own.list;
        let mut seen: Vec<Seen> = Vec::new();
        let mut shows = Vec::new();
        let mut buffers = Vec::new();
        // SAFETY: an open list of ours; live textures and upload buffers (retired below, held
        // until then), footprints and subresources inside them.
        unsafe {
            let mut barriers = Vec::new();
            for op in &ops {
                match op {
                    Op::Upload { into, buffer, copies } => {
                        buffers.push(buffer.clone());
                        let Some(i) = find(&mut seen, into) else { continue };
                        move_to(&mut seen, i, D3D12_RESOURCE_STATE_COPY_DEST, &mut barriers);
                        activate(&mut seen, i, &mut barriers);
                        if !barriers.is_empty() {
                            list.ResourceBarrier(&std::mem::take(&mut barriers));
                        }
                        // SAFETY: a plain query of a live buffer.
                        let buffer_len = buffer.GetDesc().Width;
                        for &(subresource, footprint) in copies {
                            if !super::mipsguard::upload_ok(&self.device, &seen[i].texture, subresource, &footprint, buffer_len) {
                                super::mipsguard::add(super::mipsguard::UPLOAD_LEFT_OUT, 1);
                                continue;
                            }
                            super::mipsguard::add(super::mipsguard::COPIES, 1);
                            let to = D3D12_TEXTURE_COPY_LOCATION {
                                pResource: std::mem::transmute_copy(&seen[i].texture),
                                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: subresource },
                            };
                            let from = D3D12_TEXTURE_COPY_LOCATION {
                                pResource: std::mem::transmute_copy(buffer),
                                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
                            };
                            list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                        }
                    }
                    Op::Copy { from, into, subresources } => {
                        let (Some(f), Some(i)) = (find(&mut seen, from), find(&mut seen, into)) else {
                            continue;
                        };
                        move_to(&mut seen, f, D3D12_RESOURCE_STATE_COPY_SOURCE, &mut barriers);
                        move_to(&mut seen, i, D3D12_RESOURCE_STATE_COPY_DEST, &mut barriers);
                        activate(&mut seen, i, &mut barriers);
                        if !barriers.is_empty() {
                            list.ResourceBarrier(&std::mem::take(&mut barriers));
                        }
                        for &(source, destination) in subresources {
                            if !super::mipsguard::copy_ok(&seen[f].texture, source, &seen[i].texture, destination) {
                                super::mipsguard::add(super::mipsguard::COPY_LEFT_OUT, 1);
                                continue;
                            }
                            super::mipsguard::add(super::mipsguard::COPIES, 1);
                            let to = D3D12_TEXTURE_COPY_LOCATION {
                                pResource: std::mem::transmute_copy(&seen[i].texture),
                                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: destination },
                            };
                            let from = D3D12_TEXTURE_COPY_LOCATION {
                                pResource: std::mem::transmute_copy(&seen[f].texture),
                                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: source },
                            };
                            list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                        }
                    }
                    Op::Shows { handle, hosted } => {
                        let _ = find(&mut seen, hosted);
                        shows.push((*handle, hosted.clone()));
                    }
                }
            }
            for i in 0..seen.len() {
                let end = seen[i].end;
                move_to(&mut seen, i, end, &mut barriers);
            }
            if !barriers.is_empty() {
                list.ResourceBarrier(&barriers);
            }
        }
        self.mips_send_list(own, "the mip handles' copies");
        for s in &seen {
            if !s.object {
                states.drained_to_rest(&s.texture);
            }
            s.hosted.drained();
        }
        drop(states);
        crate::resource::handle_states_release();
        for (handle, hosted) in &shows {
            hosted.set_sent(number);
            crate::texevents::handle_sent(*handle, hosted);
            crate::mips::sent(*handle);
        }
        for buffer in buffers {
            retire(buffer);
        }
        drop(seen);
        drop(ops);
        for (handle, _) in shows {
            let slots = crate::texevents::slots_showing(handle);
            crate::mips::remade(slots.len() as u64);
            for slot in slots {
                crate::descriptor::remake(slot);
            }
        }
    }

    /// `texture`'s subresources `parts` read back now, `total` bytes laid out as their
    /// footprints say, with a list of this module's and a wait for the card (the port source's
    /// `read_now`, for a loaded handle's level a CPU reader asks for).
    pub(crate) fn read_now(
        &self,
        texture: &ID3D12Resource,
        parts: &[(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)],
        total: u64,
    ) -> Option<Vec<u8>> {
        struct Event(HANDLE);
        // SAFETY: an event handle, used under the lock below.
        unsafe impl Send for Event {}
        static EVENT: Mutex<Option<Event>> = Mutex::new(None);
        let mut event = EVENT.lock().unwrap_or_else(|e| e.into_inner());
        if event.is_none() {
            // SAFETY: a plain event of our own, kept for the process's life.
            *event = Some(Event(unsafe { CreateEventW(None, false, false, None) }.ok()?));
        }
        let wake = event.as_ref()?.0;
        let buffer = self.read_back_buffer(total)?;
        let own = self.mips_list()?;
        // SAFETY: an open list of ours; a live texture and buffer, footprints inside the buffer,
        // subresources of the texture.
        unsafe {
            for (sub, footprint) in parts {
                let to = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&buffer),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: *footprint },
                };
                let from = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(texture),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: *sub },
                };
                own.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            }
        }
        self.mips_send_list(own, "a mip level's read back");
        {
            let pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
            let p = pool.as_ref()?;
            // SAFETY: our fence and event.
            unsafe { p.fence.SetEventOnCompletion(p.signaled, wake) }.ok()?;
        }
        // SAFETY: our event, signaled when the card has run the list.
        unsafe { WaitForSingleObject(wake, INFINITE) };
        let mut data = std::ptr::null_mut();
        let read = D3D12_RANGE { Begin: 0, End: total as usize };
        let written = D3D12_RANGE::default();
        // SAFETY: a read-back buffer of `total` bytes the card has written and finished with.
        unsafe {
            buffer.Map(0, Some(&raw const read), Some(&mut data)).ok()?;
            let bytes = std::slice::from_raw_parts(data.cast::<u8>(), total as usize).to_vec();
            buffer.Unmap(0, Some(&raw const written));
            Some(bytes)
        }
    }
}
