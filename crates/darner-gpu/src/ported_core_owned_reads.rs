//! Constant views of memory the GPU owns read from its host copy
//! (`DARNER_PORTED_CORE_OWNED_READS=1`, with the owned path,
//! `DARNER_PORTED_OWNED`/`DARNER_PORTED_CORE_UPLOAD`; from the port source,
//! off by default, and with it off nothing here is reached).
//!
//! Memory the GPU owns (`crate::regions::owned`: the alias pool, the
//! write-combined heap's buffers taken from their creation, a piece of
//! `crate::pieces`) has its bytes in its host copy alone: title memory is
//! never written with what shaders and the title's copies on the card put
//! there. A taken buffer with a copy-destination bind and the constant bind
//! (0x104) is the title's constants on the card, filled by a copy from its
//! upload ring.
//!
//! What the layer did: a table's constant view was filled from title memory
//! at submission (`HostList::constants_held`, `place_constant`), and so was a
//! root constant view not on 256 bytes of its host copy (`fill_scratch`).
//! Over memory the GPU owns that is bytes nothing writes: zeros, or what was
//! there before the buffer was taken.
//!
//! What the port source does (`draw.rs` `table_constants` and `root_view`), and what
//! is done here with the switch on: a constant view that lies wholly in
//! memory the GPU owns reads its host copy. On 256 bytes of the copy with
//! room for the view, where it lies; elsewhere its bytes are copied on the
//! card, where the list stands, into a buffer of the list
//! (`HostList::owned_constants_at`), and the view reads them there. A view
//! partly over it is filled from title memory as before (counted, as the
//! port source counts it: `crate::regions::Refused::Constants`).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

/// `DARNER_PORTED_CORE_OWNED_READS=1` with the owned path on, read once.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let asked = std::env::var_os("DARNER_PORTED_CORE_OWNED_READS").is_some_and(|v| v == "1");
        let on = asked && crate::shadow::ported_owned();
        if on {
            tracing::info!(
                "DARNER_PORTED_CORE_OWNED_READS=1: constant views of memory the GPU owns read its host copy (where they \
                 lie on 256 bytes, else copied on the card where the list stands), not title memory"
            );
        } else if asked {
            tracing::warn!(
                "DARNER_PORTED_CORE_OWNED_READS=1 needs the owned path (DARNER_PORTED_OWNED=1 or DARNER_PORTED_CORE_UPLOAD=1): left off"
            );
        }
        on
    })
}

/// How a constant view of memory the GPU owns is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum How {
    /// Where it lies in the host copy: on 256 bytes, with room for the
    /// view's whole 256s.
    InPlace,
    /// Copied on the card into a buffer of the list.
    Copied,
}

/// How a constant view of `size` bytes at host address `gpu`, with `room`
/// bytes of its copy's buffer from there on, is read (the port source's
/// `on_card`). A view is cut at 64 KiB, as `descriptor::host` cuts it.
pub(crate) fn how(gpu: u64, room: u64, size: u64) -> How {
    let want = size.clamp(1, 64 << 10).next_multiple_of(256);
    if gpu.is_multiple_of(256) && room >= want { How::InPlace } else { How::Copied }
}

/// Since the last line: table views read in place, copied on the card, not
/// copied (no buffer); root views copied on the card, not copied; views
/// partly over memory the GPU owns (filled from title memory as before).
static STATS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
const TABLE_IN_PLACE: usize = 0;
const TABLE_COPIED: usize = 1;
const TABLE_NONE: usize = 2;
const ROOT_COPIED: usize = 3;
const ROOT_NONE: usize = 4;
const PARTLY: usize = 5;

/// Whether `[address, address + size)` is wholly memory the GPU owns or a
/// piece.
fn owned(address: u64, size: u64) -> bool {
    crate::regions::owned(address as usize, size as usize) || crate::pieces::holds(address, size)
}

/// A table's constant view of `size` bytes at title `address`, for a draw of
/// `list`: if it lies wholly in memory the GPU owns, the buffer and host
/// address it is read at. `None`: the switch is off, the view is not over
/// memory the GPU owns (or partly, counted), or no buffer for the copy:
/// filled as before.
pub(crate) fn table_constant(list: &crate::host::HostList, address: u64, size: u32) -> Option<(ID3D12Resource, u64)> {
    if !on() || size == 0 {
        return None;
    }
    let len = u64::from(size);
    if !owned(address, len) {
        if crate::regions::touches_owned(address as usize, size as usize) {
            STATS[PARTLY].fetch_add(1, Relaxed);
            crate::regions::refused(crate::regions::Refused::Constants, address as usize, size as usize);
        }
        return None;
    }
    let shadow = crate::shadow::find(address, len).filter(|s| s.owned())?;
    shadow.refresh(list, address, len);
    let gpu = shadow.gpu(address);
    if how(gpu, shadow.room(address), len) == How::InPlace {
        STATS[TABLE_IN_PLACE].fetch_add(1, Relaxed);
        return Some((shadow.buffer.clone(), gpu));
    }
    match list.owned_constants_at(&shadow, address, len) {
        Some(at) => {
            STATS[TABLE_COPIED].fetch_add(1, Relaxed);
            Some(at)
        }
        None => {
            STATS[TABLE_NONE].fetch_add(1, Relaxed);
            crate::regions::refused(crate::regions::Refused::Constants, address as usize, size as usize);
            None
        }
    }
}

/// A root constant view at title `address` whose host copy `shadow` does not
/// hold it on 256 bytes, `len` bytes read: if the copy is of memory the GPU
/// owns, the host address of its bytes copied on the card. `None`: filled
/// from title memory as before.
pub(crate) fn root_constant(
    list: &crate::host::HostList,
    shadow: &crate::shadow::Shadow,
    address: u64,
    len: u64,
) -> Option<u64> {
    if !on() || !shadow.owned() {
        return None;
    }
    match list.owned_constants_at(shadow, address, len) {
        Some((_, gpu)) => {
            STATS[ROOT_COPIED].fetch_add(1, Relaxed);
            Some(gpu)
        }
        None => {
            STATS[ROOT_NONE].fetch_add(1, Relaxed);
            crate::regions::refused(crate::regions::Refused::Constants, address as usize, len as usize);
            None
        }
    }
}

/// For the frame-rate line.
pub(crate) fn log(frames: f64) {
    if !on() {
        return;
    }
    let s = STATS.each_ref().map(|s| s.swap(0, Relaxed) as f64 / frames.max(1e-9));
    tracing::info!(
        "DARNER_PORTED_CORE_OWNED_READS per frame: tables' constant views of memory the GPU owns {:.1} read where they \
         lie, {:.1} copied on the card, {:.1} with no buffer (filled from title memory); root constant views {:.1} \
         copied on the card, {:.1} with no buffer; {:.1} views partly over it (filled from title memory)",
        s[TABLE_IN_PLACE],
        s[TABLE_COPIED],
        s[TABLE_NONE],
        s[ROOT_COPIED],
        s[ROOT_NONE],
        s[PARTLY],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On 256 bytes with room for the view's whole 256s: where it lies;
    /// anything else is copied.
    #[test]
    fn a_view_is_read_in_place_on_256_bytes_with_its_room() {
        assert_eq!(how(0x1_0000, 0x1_0000, 48), How::InPlace);
        assert_eq!(how(0x1_0010, 0x1_0000, 48), How::Copied);
        assert_eq!(how(0x1_0000, 255, 48), How::Copied);
        assert_eq!(how(0x1_0000, 256, 256), How::InPlace);
        assert_eq!(how(0x1_0000, 256, 257), How::Copied);
        // Cut at 64 KiB.
        assert_eq!(how(0x1_0000, 64 << 10, 1 << 20), How::InPlace);
        // A view of no bytes still takes 256.
        assert_eq!(how(0x1_0000, 255, 0), How::Copied);
    }
}
