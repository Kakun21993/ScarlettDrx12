//! The masked 32-bit wait for a memory value ([`super::ValueWait`]): the
//! mask applies to the word read only, a 64-bit wait compares all its bits,
//! and a full mask compares as before the mask was read. Ported from
//! CNF-Larp as carried by Gimzzy-Larp 2.0.0 (GPL-3.0-or-later), its
//! `masks_the_observed_word_only`; the reference's device test
//! (`wait32_mask_on_guest_queues`, two host queues and a pending masked write
//! of another queue) is left out: it needs an adapter and its host test
//! support, which Darner does not have.

use super::ValueWait;

/// The comparison functions' codes the waits use.
const EQUAL: u32 = 3;
const GREATER_EQUAL: u32 = 7;

#[test]
fn masks_the_observed_word_only() {
    let word = 0x0000_0002_ABCD_0001_u64;

    let wait = ValueWait {
        address: std::ptr::from_ref(&word) as u64,
        comparison: EQUAL,
        reference: 1,
        mask: Some(0xffff),
    };
    assert!(wait.met());
    assert!(wait.holds_for(word));

    let unmasked_reference = ValueWait {
        reference: 0xABCD_0001,
        ..wait
    };
    assert!(!unmasked_reference.met());
    assert!(!unmasked_reference.holds_for(word));

    let zero_mask = ValueWait {
        mask: Some(0),
        ..wait
    };
    assert!(!zero_mask.holds_for(u64::MAX));
    let zero_reference = ValueWait {
        reference: 0,
        ..zero_mask
    };
    assert!(zero_reference.holds_for(u64::MAX));
}

#[test]
fn full_mask_compares_the_low_word_as_before() {
    let word = 0x0000_0002_ABCD_0001_u64;
    let wait = ValueWait {
        address: std::ptr::from_ref(&word) as u64,
        comparison: EQUAL,
        reference: 0xABCD_0001,
        mask: Some(u32::MAX),
    };
    assert!(wait.met());
    assert!(wait.holds_for(word));
    assert!(!ValueWait { reference: 1, ..wait }.holds_for(word));
    let at_least = ValueWait {
        comparison: GREATER_EQUAL,
        reference: 0xABCD_0002,
        ..wait
    };
    assert!(!at_least.holds_for(word), "the high half is not read");
    assert_eq!(wait.place().1, 4);
}

#[test]
fn wide_wait_compares_all_bits() {
    let word = 0x0000_0002_0000_0001_u64;
    let wait = ValueWait {
        address: std::ptr::from_ref(&word) as u64,
        comparison: EQUAL,
        reference: 0x0000_0001_0000_0001,
        mask: None,
    };
    assert!(!wait.met());
    assert!(!wait.holds_for(word));
    assert!(wait.holds_for(0x0000_0001_0000_0001));
    assert_eq!(wait.place().1, 8);
}
