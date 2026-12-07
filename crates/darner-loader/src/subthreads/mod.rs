//! What it takes to give the title more render recording threads than its
//! build has (`DARNER_RECORD_THREADS`, the `subrender` module of the
//! `darner` app): data tables moved out of the image with room behind them,
//! functions run again for the added threads' slots, calls followed by our
//! code, and small code patches. Ported from the port source's *-loader
//! (`relocate.rs`, `replay.rs`, `after.rs` and part of `detour.rs`).
//! Nothing here runs unless the caller asks.

mod after;
mod detour;
mod relocate;
mod replay;

pub use crate::tls::title_tls_index;
pub use after::call_after;
pub use detour::{DetourError, call_site, call_stub, detour, near_data, patch, replace};
pub use relocate::{MoveError, Moved, function_ends, move_data};
pub use replay::{
    MAX_ADDED, detour_found, replay_bytes, replay_dirty, replay_for, replay_install, replayed,
};

/// `len` writable, zeroed bytes within `rel32` reach of `[base, base +
/// size)`. Leaked: title code addresses them for the life of the process.
pub(crate) fn near_block(base: usize, size: usize, len: usize) -> anyhow::Result<*mut u8> {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc,
    };
    const GRANULE: usize = 0x1_0000;
    if size >= 1 << 30 {
        anyhow::bail!("range too large for a block of ours within rel32 reach");
    }
    let above = (base + size).next_multiple_of(GRANULE);
    for k in 0..(1usize << 14) {
        for hint in [
            base.checked_sub(len.next_multiple_of(GRANULE) + k * GRANULE),
            Some(above + k * GRANULE),
        ] {
            let Some(hint) = hint else { continue };
            // SAFETY: a fresh allocation at a free address, or null.
            let p = unsafe {
                VirtualAlloc(
                    hint as *const std::ffi::c_void,
                    len,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_READWRITE,
                )
            };
            if !p.is_null() {
                return Ok(p.cast());
            }
        }
    }
    anyhow::bail!("no free block near the image")
}
