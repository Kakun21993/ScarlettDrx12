//! The title's first-person view, which no control of its reaches
//! (`DARNER_FIRST_PERSON=1`, `darner_game::FirstPerson`). Ported from the port source
//! v1.1.0's `crates/*-hle/src/firstperson.rs` and the hook of
//! `apps/*/src/hooks.rs` (`first_person`; GPL-3.0, as ours), written as
//! an entry hook through `darner_loader::callhook`, like [`crate::tablefill`].
//!
//! The title's own test for that view is true when its view mode is 2; its
//! camera selector then picks the first-person camera. While the view is
//! held, the mode is kept at 2 from the selector's entry ([`selecting`]),
//! which runs on the title's camera thread; switched off, the value found
//! there is put back. A short black cut, as when the title changes view.
//!
//! What did not work (the port source `crates/*-game/src/hooks.rs`, `FirstPerson`):
//! the title's camera switch, the director's phone flags, and its class
//! factory for the camera; only the view mode answers.
//!
//! `install` is called from `apps/darner/src/run.rs` now, beside the
//! `DARNER_TABLEFILL` block (before the title's threads run), when
//! [`wanted`] and the matched build has `first_person`, with that table's
//! addresses (image base plus `select.rva` and `select.entry`, plus
//! `view_state`, and `view_mode_at`).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// The view mode the title's first-person test finds true (the port source
/// `firstperson.rs:14`).
const FIRST_PERSON: u32 = 2;

static ON: AtomicBool = AtomicBool::new(false);
/// The mode is ours, and what the title's was.
static HELD: AtomicBool = AtomicBool::new(false);
static SAVED: AtomicU32 = AtomicU32::new(0);

/// The option's value (also from the port source's settings `first_person`, its menu
/// row and F7: `crate::settings`).
pub fn set(on: bool) {
    ON.store(on, Ordering::Release);
}

pub fn on() -> bool {
    ON.load(Ordering::Acquire)
}

/// What to write over the title's mode `now`, given the option and what is
/// held (`Some(saved)`): `(write, held after)`. The port source `firstperson.rs:37-52`.
fn step(on: bool, now: u32, held: Option<u32>) -> (Option<u32>, Option<u32>) {
    if on {
        if now != FIRST_PERSON {
            // Only the first time saves the title's mode.
            return (Some(FIRST_PERSON), held.or(Some(now)));
        }
        (None, held)
    } else {
        match held {
            Some(saved) => (Some(saved), None),
            None => (None, None),
        }
    }
}

/// At the entry of the title's camera selector: the view mode at `mode`
/// is made first person while the option is on, and the title's own again
/// once it is off.
///
/// # Safety
/// `mode` is the title's view mode, readable and writable, on the thread
/// that selects the camera.
pub unsafe fn selecting(mode: *mut u32) {
    // SAFETY: the caller's view mode.
    let now = unsafe { mode.read_unaligned() };
    let held = HELD.load(Ordering::Relaxed).then(|| SAVED.load(Ordering::Relaxed));
    let (write, held) = step(on(), now, held);
    match held {
        Some(saved) => {
            SAVED.store(saved, Ordering::Relaxed);
            HELD.store(true, Ordering::Relaxed);
        }
        None => HELD.store(false, Ordering::Relaxed),
    }
    if let Some(value) = write {
        // SAFETY: as above.
        unsafe { mode.write_unaligned(value) };
    }
}

/// Whether `DARNER_FIRST_PERSON` is exactly `1`.
#[cfg(windows)]
pub fn wanted() -> bool {
    darner_gpu::asked_for!("DARNER_FIRST_PERSON")
}

#[cfg(windows)]
static VIEW_STATE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(windows)]
static MODE_AT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Hooks the entry of the title's camera selector (`select`: its address
/// and first whole instructions) and turns the view on. `view_state` is the
/// address of the accessor (no arguments) that returns the object holding
/// the view mode, a u32 `mode_at` bytes into it. The accessor is called,
/// not hooked, and the port source gives no bytes for it to check.
///
/// # Safety
/// The addresses are this build's, in its mapped image, the prologue
/// position independent, and no title code runs yet.
#[cfg(windows)]
pub unsafe fn install(select: (usize, &[u8]), view_state: usize, mode_at: usize) -> Result<(), String> {
    VIEW_STATE.store(view_state, Ordering::Release);
    MODE_AT.store(mode_at, Ordering::Release);
    // SAFETY: by the caller's promise.
    unsafe { darner_loader::callhook::hook_entry(select.0, select.1, select_entered) }
        .map_err(|e| format!("{:#x}: {e}", select.0))?;
    set(true);
    tracing::info!("first person: held from the camera selector at {:#x}", select.0);
    Ok(())
}

/// At the selector's entry. Its arguments are not known: the thunk keeps
/// every volatile register (the port source `hooks.rs:2151-2159`).
#[cfg(windows)]
unsafe extern "C" fn select_entered(_regs: *mut darner_loader::callhook::Regs) {
    let accessor = VIEW_STATE.load(Ordering::Acquire);
    if accessor == 0 {
        return;
    }
    // SAFETY: `install`'s address of the title's accessor, a function of no
    // arguments that returns its object's address.
    let view_state: unsafe extern "C" fn() -> usize = unsafe { std::mem::transmute(accessor) };
    // SAFETY: as above, on the camera thread, where the title calls it too.
    let state = unsafe { view_state() };
    if state == 0 {
        return;
    }
    // SAFETY: the title's view mode, at the offset `install` was given.
    unsafe { selecting((state + MODE_AT.load(Ordering::Acquire)) as *mut u32) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_holds_first_person_and_gives_the_titles_mode_back() {
        assert_eq!(step(false, 1, None), (None, None));
        assert_eq!(step(true, 1, None), (Some(FIRST_PERSON), Some(1)));
        assert_eq!(step(true, FIRST_PERSON, Some(1)), (None, Some(1)));
        assert_eq!(step(false, FIRST_PERSON, Some(1)), (Some(1), None));
        // The sequence of the port source's test: 1, on, 2, 2, off, 1, 1.
        let (w, held) = step(true, 1, None);
        assert_eq!(w, Some(2));
        let (w, held) = step(true, 2, held);
        assert_eq!((w, held), (None, Some(1)));
        let (w, held) = step(false, 2, held);
        assert_eq!((w, held), (Some(1), None));
        assert_eq!(step(false, 1, held), (None, None));
    }

    #[test]
    fn step_keeps_the_first_saved_mode() {
        // The title changed the mode while it was held: the first one stays.
        let (w, held) = step(true, 1, None);
        assert_eq!((w, held), (Some(FIRST_PERSON), Some(1)));
        let (w, held) = step(true, 0, held);
        assert_eq!((w, held), (Some(FIRST_PERSON), Some(1)));
        assert_eq!(step(false, FIRST_PERSON, held), (Some(1), None));
    }

    /// The only test that touches `ON`, `HELD` and `SAVED`.
    #[test]
    fn selecting_writes_through_the_pointer() {
        let mut mode = 1u32;
        let mut select = || {
            // SAFETY: a u32 of the test's own.
            unsafe { selecting(&mut mode) };
            mode
        };
        assert_eq!(select(), 1);
        set(true);
        assert_eq!(select(), FIRST_PERSON);
        assert_eq!(select(), FIRST_PERSON);
        set(false);
        assert_eq!(select(), 1);
        assert_eq!(select(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn install_refuses_other_bytes() {
        let mut code = [0x90u8; 16];
        let before = code;
        let prologue = [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53];
        // SAFETY: a heap buffer of the test's own; the bytes differ, so
        // nothing is written.
        let result = unsafe { install((code.as_mut_ptr() as usize, &prologue), 0, 0x98) };
        assert!(result.is_err());
        assert_eq!(code, before);
    }
}
