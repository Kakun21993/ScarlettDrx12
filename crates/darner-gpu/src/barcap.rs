//! For testing: card memory the CPU maps (GPU upload heaps, a resizable BAR) taken away
//! (`DARNER_GPU_UPLOAD=0`) or held to a budget (`DARNER_GPU_UPLOAD_MB=<n>`), so that the paths
//! of a PC without Resizable BAR, or with a stock 256 MiB BAR, can be measured on a PC with it.
//! Both off by default; read once (not by `DARNER_AB`: what was made while it said yes stays).
//!
//! `DARNER_GPU_UPLOAD=0`: `Host::mapped_card_memory` and `streamline::card_upload_heaps` (the
//! launcher's `darner hardware-rt` question) answer no, as on such a PC; nothing is asked of
//! the device's heaps. Every user of card memory the CPU maps asks one of the two first, so each
//! takes its way without it: the heap twin, the ReBAR pools, windows and title buffers in BAR,
//! list scratch on the card, the strides table on the card, shared aliases
//! (`DARNER_ALIAS_SHARE`), the residency's small-shared-budget rules.
//!
//! `DARNER_GPU_UPLOAD_MB=<n>`: the bytes alive in such memory made by `Host::mapped_card_buffer`
//! (windows, title buffers, scratch, the strides table and the rest), the heap twin and the
//! ReBAR pools are held to `n` MiB together; a request past that is refused ([`take`]) and its
//! caller takes the way it takes when such memory is not there. A committed buffer counts in
//! 64 KiB pieces, as the host places it; a heap counts whole. The bytes go back when the object
//! really goes ([`hang`]: private data the object releases after its last reference). 256
//! approximates a stock BAR's budget (it also holds the driver's own, which is not counted).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// `DARNER_GPU_UPLOAD=0`: card memory the CPU maps is taken as not there.
pub(crate) fn forced_off() -> bool {
    static OFF: OnceLock<bool> = OnceLock::new();
    *OFF.get_or_init(|| std::env::var("DARNER_GPU_UPLOAD").is_ok_and(|v| v.trim() == "0"))
}

/// `DARNER_GPU_UPLOAD_MB` in bytes (`None`: unset, no budget).
fn most() -> Option<u64> {
    static MOST: OnceLock<Option<u64>> = OnceLock::new();
    *MOST.get_or_init(|| {
        let mb = std::env::var("DARNER_GPU_UPLOAD_MB").ok()?.trim().parse::<u64>().ok()?;
        tracing::info!(mb, "card memory the CPU maps held to a budget, for testing (DARNER_GPU_UPLOAD_MB)");
        Some(mb << 20)
    })
}

/// Bytes alive under the budget.
static HELD: AtomicU64 = AtomicU64::new(0);
/// Requests refused, and their bytes.
static REFUSED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The bytes a committed buffer of `size` bytes takes: whole 64 KiB pieces.
pub(crate) fn committed(size: u64) -> u64 {
    size.max(1).next_multiple_of(64 << 10)
}

/// Whether `bytes` more fit under `most` with `held` alive: they are added if so.
fn reserve(held: &AtomicU64, most: u64, bytes: u64) -> bool {
    held.fetch_update(Ordering::AcqRel, Ordering::Acquire, |now| now.checked_add(bytes).filter(|&after| after <= most))
        .is_ok()
}

/// `bytes` of card memory the CPU maps are to be made: whether the budget lets them (always
/// without `DARNER_GPU_UPLOAD_MB`). A yes must be followed by [`hang`] on what is made, or
/// [`give_back`] if nothing is.
pub(crate) fn take(bytes: u64) -> bool {
    let Some(most) = most() else { return true };
    if reserve(&HELD, most, bytes) {
        return true;
    }
    let n = REFUSED[0].fetch_add(1, Ordering::Relaxed) + 1;
    REFUSED[1].fetch_add(bytes, Ordering::Relaxed);
    if n.is_power_of_two() {
        tracing::info!(
            asked_kb = bytes >> 10,
            held_mb = HELD.load(Ordering::Relaxed) >> 20,
            cap_mb = most >> 20,
            refused = n,
            refused_mb = REFUSED[1].load(Ordering::Relaxed) >> 20,
            "card memory the CPU maps refused: over the budget, the caller takes its way without it (DARNER_GPU_UPLOAD_MB)"
        );
    }
    false
}

/// `bytes` taken were not made after all.
pub(crate) fn give_back(bytes: u64) {
    if most().is_some() {
        HELD.fetch_sub(bytes, Ordering::AcqRel);
    }
}

/// `object` (a resource or heap) holds `bytes` taken until it really goes.
pub(crate) fn hang(object: &impl windows::core::Interface, bytes: u64) {
    if most().is_some() {
        held::hang(object, bytes);
    }
}

/// The object a resource or heap made under the budget holds, and lets go of
/// when it goes: its bytes go back then.
mod held {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU32, Ordering};
    use windows::Win32::Graphics::Direct3D12::ID3D12Object;
    use windows::core::{GUID, HRESULT, IUnknown, Interface};

    const KEY: GUID = GUID::from_u128(0x3b7e2c41_9d05_4f8a_a6c2_51e0d4b8f927);

    #[repr(C)]
    struct Notice {
        methods: &'static [*const (); 3],
        references: AtomicU32,
        bytes: u64,
    }

    struct Methods([*const (); 3]);
    // SAFETY: function addresses only.
    unsafe impl Sync for Methods {}
    static NOTICE: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

    unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
        // SAFETY: COM's arguments.
        unsafe {
            if out.is_null() {
                return HRESULT(0x8000_4003_u32 as i32);
            }
            if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
                add_ref(this);
                *out = this;
                return HRESULT(0);
            }
            *out = std::ptr::null_mut();
        }
        HRESULT(0x8000_4002_u32 as i32)
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        // SAFETY: one of ours, alive while a reference to it is.
        unsafe { (*this.cast::<Notice>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        // SAFETY: as above; the last reference gives the bytes back and frees the box it was made as.
        unsafe {
            let left = (*this.cast::<Notice>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
            if left == 0 {
                let notice = Box::from_raw(this.cast::<Notice>());
                super::give_back(notice.bytes);
            }
            left
        }
    }

    pub(super) fn hang(object: &impl Interface, bytes: u64) {
        let Ok(object) = object.cast::<ID3D12Object>() else { return };
        let notice = Box::into_raw(Box::new(Notice { methods: &NOTICE.0, references: AtomicU32::new(1), bytes }));
        // SAFETY: a COM object of ours with one reference, which this drops at the end; the
        // object takes its own. (If it takes none, the bytes go back at once: the budget then
        // undercounts that one object.)
        unsafe {
            let notice = IUnknown::from_raw(notice.cast());
            let _ = object.SetPrivateDataInterface(&KEY, &notice);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{committed, reserve};
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn the_budget_takes_what_fits_and_refuses_the_rest() {
        const MIB: u64 = 1 << 20;
        let held = AtomicU64::new(0);
        assert!(reserve(&held, 256 * MIB, 200 * MIB));
        // Past the budget: refused, nothing added.
        assert!(!reserve(&held, 256 * MIB, 64 * MIB));
        assert_eq!(held.load(Ordering::Relaxed), 200 * MIB);
        // Exactly to the budget: taken.
        assert!(reserve(&held, 256 * MIB, 56 * MIB));
        assert!(!reserve(&held, 256 * MIB, 1));
        // Given back, room again.
        held.fetch_sub(56 * MIB, Ordering::Relaxed);
        assert!(reserve(&held, 256 * MIB, 32 * MIB));
        assert_eq!(held.load(Ordering::Relaxed), 232 * MIB);
        // No overflow past u64.
        assert!(!reserve(&held, u64::MAX, u64::MAX));
        // A budget of 0 takes nothing.
        assert!(!reserve(&AtomicU64::new(0), 0, 1));
    }

    #[test]
    fn a_committed_buffer_counts_in_64_kib_pieces() {
        assert_eq!(committed(0), 64 << 10);
        assert_eq!(committed(256), 64 << 10);
        assert_eq!(committed(64 << 10), 64 << 10);
        assert_eq!(committed((64 << 10) + 1), 128 << 10);
        assert_eq!(committed(4 << 20), 4 << 20);
    }
}
