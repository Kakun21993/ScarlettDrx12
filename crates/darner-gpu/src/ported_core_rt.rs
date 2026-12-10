//! `DARNER_PORTED_CORE_RT=1` (off by default): top levels as the port source keeps them.
//!
//! The port source builds a top level at one place for as long as the title keeps it (the
//! title's own block, which is a host buffer there): every build of it is written in place,
//! and a copy of a top level is a real clone on the title's list, into the destination's own
//! place. Nothing is made per build, and the title's order (its lists, its waits between
//! queues) is what keeps a build from running under a reader, as on the console.
//!
//! This module (`hwrt`) made a copy an alias instead: the destination named the source's
//! buffer. A later build in place of the source then wrote under the copy's readers, so every
//! top-level build was given a new buffer of 4 MiB or more (`DARNER_HW_RT_TLAS_FRESH`, on):
//! one `CreateCommittedResource`, one rewrite of the views that name it and one retire per
//! build, four to five times a frame in a city scene.
//!
//! With the switch:
//! - a top-level copy is a clone on the list into a buffer of the destination's own
//!   ([`HwRtManager::clone_top_level`]); the source is not marked as shared;
//! - so a top-level build reuses the buffer that stands at its address ([`in_place`]), and
//!   takes a new one only when it no longer fits.
//!
//! Bottom-level copies stay aliases (they are never built in place under a holder:
//! `alloc_or_reuse_as` gives a held one a new buffer).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::{AsKind, HwRtManager};
use crate::host::{HostList, retire};

/// The switch, read once.
pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = asked(std::env::var_os("DARNER_PORTED_CORE_RT").as_deref());
        if on {
            tracing::info!(
                "DARNER_PORTED_CORE_RT=1: top levels are built in place and a top-level copy is a clone on the \
                 list (no buffer made per top-level build; DARNER_HW_RT_TLAS_FRESH is not used)"
            );
        }
        on
    })
}

fn asked(value: Option<&std::ffi::OsStr>) -> bool {
    value.and_then(std::ffi::OsStr::to_str).is_some_and(|v| v.trim() == "1")
}

/// Whether a top-level build writes the buffer that stands at its address
/// (`fresh`: what `DARNER_HW_RT_TLAS_FRESH` asks for without the switch).
pub(super) fn in_place(core: bool, fresh: bool) -> bool {
    core || !fresh
}

/// Top-level clones recorded, and those that took a new buffer for the destination.
static CLONES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

impl HwRtManager {
    /// A copy whose source is a top level, as the port source makes it: a clone recorded on
    /// `list` into a buffer of the destination's own, between two UAV barriers. `false` when
    /// the source is no top level of ours (the caller goes on as before).
    ///
    /// The destination keeps the bottom levels the source's last build may name, from when
    /// `list` is submitted (the source's own are set at its build's submission, before this
    /// step in the title's order).
    pub(super) fn clone_top_level(&self, list: &HostList, dest: u64, src: u64) -> bool {
        let from = {
            let map = self.as_map.read().unwrap_or_else(|e| e.into_inner());
            map.get(&src).filter(|e| e.kind == AsKind::Tlas).cloned()
        };
        let Some(from) = from else { return false };
        let Ok(list4) = list.list.cast::<ID3D12GraphicsCommandList4>() else {
            return true;
        };
        let standing = {
            let map = self.as_map.read().unwrap_or_else(|e| e.into_inner());
            map.get(&dest).map(|e| e.gpu_va)
        };
        let Some(to) = self.alloc_or_reuse_as(
            dest,
            AsKind::Tlas,
            from.size,
            from.allow_update,
            from.base_flags,
            0,
            Vec::new(),
            from.num_descs,
            false,
        ) else {
            return true;
        };
        if to.gpu_va == from.gpu_va {
            // Already one buffer (nothing to copy).
            return true;
        }
        list.keep(&from.buffer);
        list.keep(&to.buffer);
        list.hold(Box::new(from.clone()));
        list.hold(Box::new(to.clone()));
        // SAFETY: an open list; both buffers are kept on it, and the destination is at least
        // the source's size.
        unsafe {
            list4.ResourceBarrier(std::slice::from_ref(&super::uav_barrier_for(&from.buffer)));
            list4.CopyRaytracingAccelerationStructure(
                to.gpu_va,
                from.gpu_va,
                D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_CLONE,
            );
            list4.ResourceBarrier(std::slice::from_ref(&super::uav_barrier_for(&to.buffer)));
        }
        list.at_submit(move || {
            let Some(mgr) = super::manager() else { return };
            let map = mgr.as_map.read().unwrap_or_else(|e| e.into_inner());
            let named = |at: u64| map.get(&at).filter(|e| e.kind == AsKind::Tlas);
            let (Some(from), Some(to)) = (named(src), named(dest)) else { return };
            let refs = from.refs.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let old = std::mem::replace(&mut *to.refs.lock().unwrap_or_else(|e| e.into_inner()), refs);
            drop(map);
            if let Some(old) = old {
                retire(old);
            }
        });
        super::STATS[4].fetch_add(1, Ordering::Relaxed);
        let moved = standing != Some(to.gpu_va);
        let n = CLONES[0].fetch_add(1, Ordering::Relaxed) + 1;
        let new = CLONES[1].fetch_add(u64::from(moved), Ordering::Relaxed) + u64::from(moved);
        if n <= 3 || n.is_multiple_of(2000) {
            tracing::info!(
                clones = n,
                took_a_new_buffer = new,
                dest = format_args!("{dest:#x}"),
                src = format_args!("{src:#x}"),
                mb = from.size >> 20,
                "hardware RT: top-level copy made as a clone on the list (DARNER_PORTED_CORE_RT)"
            );
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn the_switch_is_off_unless_it_is_one() {
        assert!(!asked(None));
        assert!(!asked(Some(OsStr::new("0"))));
        assert!(!asked(Some(OsStr::new(""))));
        assert!(asked(Some(OsStr::new("1"))));
        assert!(asked(Some(OsStr::new(" 1 "))));
    }

    #[test]
    fn a_build_is_in_place_with_the_switch_whatever_fresh_says() {
        // Off: as before, the fresh switch decides.
        assert!(!in_place(false, true));
        assert!(in_place(false, false));
        // On: always in place.
        assert!(in_place(true, true));
        assert!(in_place(true, false));
    }
}
