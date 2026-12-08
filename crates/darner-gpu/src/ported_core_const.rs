//! The port source's constants: a table's constant view read in the fed
//! graphics heap where it lies (`DARNER_PORTED_CORE_CONST=1`; off by
//! default, and with it off nothing here is reached and every path below
//! answers as before).
//!
//! What the title does: its ring of constants, its transient pool and its
//! frame heaps are one buffer of some 174 MB in its graphics heap. It
//! writes a draw's constants there on the CPU and says so (a kick, a flip,
//! a write-back, a material set: `apps/darner` `heap_events`), and does not
//! write a byte again while lists that read it are still to run.
//!
//! What the layer did: every constant view of a table that is not on 256
//! bytes of a host buffer the card reads in place was copied afresh into
//! upload memory at each submission, in a table made afresh for the draw
//! (`crate::draw`, `HostList::constants_held`).
//!
//! What the port source does (`table_constants`), and what is done here
//! with the switch on, where the heap is fed (`crate::heapfeed`, whose
//! copies the copy-queue relay sends, `DARNER_PORTED_CORE_UPLOAD=1`; where
//! it is not fed nothing here answers): the fed heap's card buffer holds
//! the bytes the title announced before it submitted a list, so a table's
//! constant view in it is bound in that buffer where it lies
//! ([`table_constant`]). On 256 bytes with room for the view, as a constant
//! buffer view (the port source's way without its heap view; its hook
//! `hooks::constant_uploads` has the title's uploads allocate on 256
//! bytes). With constants read as raw bytes (`crate::port_cbv`,
//! `DARNER_PORT_CBV=1`: the counterpart here of the port source's heap
//! view, which Darner's draw path cannot bind without its table lists), on
//! any 16 bytes, as a raw view in the raw twin of the slot. Nothing is
//! copied or filled at submission for it, nothing of it is asked to be
//! brought up to date, and a table whose constant views all lie so is not
//! made afresh for the draw: it is left at its place like a table without
//! constants.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::descriptor::View;

/// `DARNER_PORTED_CORE_CONST=1`, read once.
pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("DARNER_PORTED_CORE_CONST").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "DARNER_PORTED_CORE_CONST=1: tables' constant views in the fed graphics heap are bound where they lie, with no copy at submission (the heap is fed with DARNER_PORTED_CORE_UPLOAD=1 and the heap events' hooks)"
            );
        }
        on
    })
}

/// Since the last line: tables' constant views bound in the fed heap as
/// constant buffer views, as raw views (in tables made afresh); asks about
/// one in the fed heap that could not be bound (off 256 or 16 bytes, or no
/// room: copied as before); tables with constant views left at their place.
static STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
const BOUND: usize = 0;
const BOUND_RAW: usize = 1;
const COPIED: usize = 2;
const TABLES: usize = 3;

/// How a constant view is bound in the fed heap's card buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bind {
    /// A constant buffer view at its host address (on 256 bytes, with room
    /// for the view's whole 256s).
    View,
    /// A raw view of its bytes in the raw twin of its slot (on 16 bytes;
    /// shaders translated to read constants raw).
    Raw,
}

/// How a constant view of `size` bytes at host address `gpu`, with `room`
/// bytes of its buffer from there on, is bound where it lies; `raw`:
/// shaders read constants as raw bytes. `None`: it is copied as before.
/// (The port source's `table_constants`, its fed heap's part: the heap view
/// takes any 16 bytes, a view of the card buffer 256 with the view's room.)
pub(crate) fn bind(gpu: u64, room: u64, size: u32, raw: bool) -> Option<Bind> {
    if size == 0 {
        return None;
    }
    if raw {
        return (gpu.is_multiple_of(16) && room >= 4).then_some(Bind::Raw);
    }
    // (At most the 64 KiB a host view shows, as `descriptor::host` cuts it.)
    let want = u64::from(size.min(64 << 10)).next_multiple_of(256);
    (gpu.is_multiple_of(256) && room >= want).then_some(Bind::View)
}

/// A table's constant view of `size` bytes at title `address`, if it lies in
/// the fed heap and is bound there: the card buffer, its host address and
/// how. `None`: not in the fed heap (or the switch is off), or not bindable
/// where it lies (counted; copied as before).
pub(crate) fn table_constant(address: u64, size: u32) -> Option<(&'static ID3D12Resource, u64, Bind)> {
    if !on() {
        return None;
    }
    let fed = crate::heapfeed::copy_holding(address, u64::from(size))?;
    let gpu = fed.gpu(address);
    match bind(gpu, fed.room(address), size, crate::port_cbv::on()) {
        Some(how) => Some((&fed.buffer, gpu, how)),
        None => {
            STATS[COPIED].fetch_add(1, Relaxed);
            None
        }
    }
}

/// Whether `view` is a constant view bound in the fed heap where it lies
/// ([`table_constant`]): nothing of it is brought up to date for a draw.
pub(crate) fn direct(view: &View) -> bool {
    matches!(view, &View::Constant(address, size) if table_constant(address, size).is_some())
}

/// A constant view was bound in the fed heap for a table made afresh.
pub(crate) fn bound(how: Bind) {
    STATS[if how == Bind::Raw { BOUND_RAW } else { BOUND }].fetch_add(1, Relaxed);
}

/// A table with constant views was left at its place (all of them lie in
/// the fed heap, bound there).
pub(crate) fn table_left() {
    STATS[TABLES].fetch_add(1, Relaxed);
}

/// For the frame-rate line.
pub(crate) fn log(frames: f64) {
    if !on() {
        return;
    }
    let s = STATS.each_ref().map(|s| s.swap(0, Relaxed) as f64 / frames);
    tracing::info!(
        "the port source's constants (DARNER_PORTED_CORE_CONST=1), per frame: the fed graphics heap {}; {:.0} tables with constant views left at their          place; in tables made afresh {:.0} constant views bound in the fed heap as views and {:.0} raw; {:.0} asks about one in the fed heap that is          copied as before (off {} bytes, or no room)",
        if crate::heapfeed::made() { "is made" } else if crate::heapfeed::on() { "is not made yet" } else { "is NOT fed (nothing is bound in it)" },
        s[TABLES],
        s[BOUND],
        s[BOUND_RAW],
        s[COPIED],
        if crate::port_cbv::on() { 16 } else { 256 },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A view is bound where it lies on 256 bytes with its room; raw, on 16.
    #[test]
    fn a_constant_view_is_bound_on_256_bytes_or_raw_on_16() {
        assert_eq!(bind(0x1000, 0x1000, 48, false), Some(Bind::View));
        assert_eq!(bind(0x1010, 0x1000, 48, false), None);
        // No room for the view's whole 256s.
        assert_eq!(bind(0x1000, 255, 48, false), None);
        assert_eq!(bind(0x1000, 256, 256, false), Some(Bind::View));
        assert_eq!(bind(0x1000, 256, 257, false), None);
        // A view is cut at 64 KiB.
        assert_eq!(bind(0x1000, 64 << 10, 1 << 20, false), Some(Bind::View));
        assert_eq!(bind(0x1010, 0x1000, 48, true), Some(Bind::Raw));
        assert_eq!(bind(0x1004, 0x1000, 48, true), None);
        assert_eq!(bind(0x1010, 0, 48, true), None);
        assert_eq!(bind(0x1000, 0x1000, 0, false), None);
        assert_eq!(bind(0x1000, 0x1000, 0, true), None);
    }

    /// Off (tests do not set the switch), or with no fed heap: nothing is bound.
    #[test]
    fn off_nothing_is_bound() {
        if !on() || !crate::heapfeed::made() {
            assert!(table_constant(0x34e1_0000, 64).is_none());
            assert!(!direct(&View::Constant(0x34e1_0000, 64)));
        }
    }
}
