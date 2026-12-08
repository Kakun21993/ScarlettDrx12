//! `DARNER_PORTED_CORE_TEX=1`: device method 0x230 for a texture view the
//! texture registry takes (`crate::ported_core_tex::takes`), as the port
//! source's `create_placed_srv` and `event_record`: the levels the view
//! shows go up now (`crate::texevents::placed`), and the view's record is
//! written as an event's, the slot's own, its host slot made from the
//! registry after the texture's copy.

use super::{VIEW_TAG, View, ported_record_stripes, words_for, writing};

/// The title wrote the shader view `view` of placed memory at the slot
/// `handle` (0: none). True if the view was the registry's and is written;
/// false: the caller records it as before.
pub(super) fn placed_srv(handle: u64, view: &View) -> bool {
    if !crate::ported_core_tex::takes(view) {
        crate::ported_core_tex::left(view);
        return false;
    }
    // Before the record is written, so a copy of the record finds the entry.
    crate::texevents::placed(view);
    crate::ported_core_tex::taken();
    if handle != 0 {
        event_record(handle, view.clone());
    }
    true
}

/// The record of a texture event's `view` written at the title slot
/// `handle`, noted as the slot's own (`crate::texevents::slot_writing`: a
/// making judges a record of the registry by whether it is the slot's own
/// or copied into it), and the slot made from it: it keeps what it shows
/// until the new texture's copy runs before every list that can read it
/// (`crate::texevents::hold`), and the drain makes it again then
/// (`crate::texevents::slot_written`). As `super::write_mip_view` for a
/// mip handle's view.
fn event_record(handle: u64, view: View) {
    let [i, generation] = words_for(view);
    let words = [VIEW_TAG, i, generation];
    crate::texevents::slot_writing(handle, u64::from(generation) << 32 | u64::from(i));
    {
        let _writing = ported_record_stripes().then(|| writing(handle));
        #[cfg(windows)]
        let hooked = {
            let mut bytes = [0u8; 12];
            for (k, word) in words.iter().enumerate() {
                bytes[4 * k..4 * k + 4].copy_from_slice(&word.to_le_bytes());
            }
            crate::heap_hooks::write(handle, &bytes)
        };
        #[cfg(not(windows))]
        let hooked = false;
        if !hooked {
            // SAFETY: the handle is a descriptor slot, at least 16 bytes.
            unsafe { (handle as *mut [u32; 3]).write_unaligned(words) };
        }
    }
    crate::texevents::slot_written(handle);
    #[cfg(windows)]
    super::mirror(handle);
}
