//! Constants read out of memory the GPU owns, copied on the card where the
//! list stands (`DARNER_PORTED_CORE_OWNED_READS=1`, `crate::ported_core_owned_reads`;
//! the port source's `HostList::card_constants_at`).
//!
//! A constant view the card cannot read where it lies in the host copy of
//! memory the GPU owns (not on 256 bytes there, or without room for the
//! view) was filled from title memory at submission, which holds none of
//! that copy's bytes. Here its bytes are copied on the card, from the host
//! copy into a buffer of the list, behind every write recorded before; the
//! view reads them there. The buffers are those of the placed constants
//! ([`HostList::place_constant`]): the same states, the same move back to
//! common at the close and the same return to the card's scratch pool at the
//! reset.

use super::*;

impl HostList {
    /// `len` bytes of the host copy `from` from title address `address`,
    /// copied on the card where the list stands into a buffer of the list:
    /// that buffer and the GPU address of the bytes there (on 256 bytes).
    /// `None` with no buffer, or a range outside the copy.
    pub(crate) fn owned_constants_at(
        &self,
        from: &crate::shadow::Shadow,
        address: u64,
        len: u64,
    ) -> Option<(ID3D12Resource, u64)> {
        let offset = from.offset_in(address)?;
        // (A copy of memory the GPU owns has the whole 64 KiB its buffer
        // takes, `Shadow::room`: what lies in its buffer is copied.)
        if len == 0 || offset.checked_add(len)? > from.width() {
            return None;
        }
        let host = host()?;
        let alloc = len.next_multiple_of(256);
        let mut slot = {
            let mut deferred = self.deferred();
            match deferred.placed_cbv.as_mut() {
                Some((buffer, cap, used)) if *used + alloc <= *cap => {
                    let at = *used;
                    *used += alloc;
                    Some((buffer.clone(), at, true))
                }
                _ => None,
            }
        };
        if slot.is_none() {
            let cap = uav_pool::uav_bucket_size(alloc.max(64 << 10));
            let buffer = uav_pool::take_uav(host, cap)?;
            name(&buffer, || "constants of memory the GPU owns, on the card".into());
            let unused = {
                let mut deferred = self.deferred();
                match deferred.placed_cbv.as_mut() {
                    Some((existing, existing_cap, used)) if *used + alloc <= *existing_cap => {
                        let at = *used;
                        *used += alloc;
                        slot = Some((existing.clone(), at, true));
                        Some(buffer)
                    }
                    _ => {
                        slot = Some((buffer.clone(), 0, false));
                        // (The one before stays the list's until it is reset.)
                        deferred.placed_uavs.push((buffer.clone(), cap));
                        deferred.placed_cbv = Some((buffer, cap, alloc));
                        None
                    }
                }
            };
            // Another thread of the list took one meanwhile: this one is as
            // it came, in the common state, and no list has named it.
            if let Some(buffer) = unused {
                uav_pool::give_uavs(vec![(buffer, cap)]);
            }
        }
        let (buffer, at, was_used) = slot?;
        // SAFETY: an open list; `buffer` is kept by the list until its reset,
        // `from` is a live host copy holding `[address, address + len)` (its
        // room, checked above), and `at..at + len` fits in `buffer`.
        unsafe {
            if was_used {
                crate::barstat::rb(&self.list, &[transition(
                    &buffer,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )]);
            }
            // What shaders and copies of this list wrote to the host copy
            // before, first.
            if self.list7().is_some() {
                crate::barriers::wait(self, crate::barriers::Wait::CopyBefore);
            } else {
                crate::barstat::rb(&self.list, &[D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                            pResource: std::mem::ManuallyDrop::new(None),
                        }),
                    },
                }]);
            }
            {
                let _m = crate::marks::copy(&*self.list, "ours: constants of memory the GPU owns");
                self.list.CopyBufferRegion(&buffer, at, &from.buffer, offset, len);
            }
            crate::barstat::rb(&self.list, &[transition(
                &buffer,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            )]);
            let gpu = buffer.GetGPUVirtualAddress() + at;
            Some((buffer, gpu))
        }
    }
}
