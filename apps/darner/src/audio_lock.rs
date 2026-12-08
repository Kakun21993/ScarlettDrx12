//! The title's audio mixer gives its stream lock back when it has no output
//! (on by default; `DARNER_AUDIO_LOCK_FIX=0` leaves the title's code as it
//! is). Without a usable playback device the title's setup of its output
//! fails and the engine runs in its mode without an output; the mix then
//! returns early holding the stream manager's lock, the audio thread waits
//! for it for good, and the title breaks about 15 s in once an effect command
//! buffer is full (issue #305; `darner_hle` `audio::output` warns before the
//! start). The early return is pointed at the function's own unlocking exit,
//! and the mode is watched to say when the title runs without sound.
//!
//! Ported from CNF-Larp as carried by Gimzzy-Larp 2.0.0 (GPL-3.0-or-later),
//! `apps/larp/src/hooks.rs` `audio_mix_unlock`: same sites, same mechanism
//! (`darner_game::hooks::AudioMixUnlock`). New here: the switch and the info
//! line either way.

use std::sync::atomic::{AtomicBool, Ordering};

use darner_hle::heap_announce as log;

/// Whether the title is in its mode without an audio output, as the last
/// [`audio_output_mode`] saw it.
static NO_OUTPUT: AtomicBool = AtomicBool::new(false);

/// Entered at `aud_engine_set_no_output_q(engine, on)`: says when the title
/// gives up on an audio output, and when it has one again after that.
unsafe extern "C" fn audio_output_mode(regs: *mut darner_loader::callhook::Regs) {
    // SAFETY: the thunk passes its saved registers.
    let on = unsafe { (*regs).rdx } & 0xFF != 0;
    let was = NO_OUTPUT.swap(on, Ordering::Relaxed);
    if on && !was {
        log::say(true, format_args!(
            "audio: the title found no audio output it could use and runs without sound (it may stay silent until the playback device changes or the game restarts)"
        ));
    } else if !on && was {
        log::info(format_args!("audio: the title has an output again"));
    }
}

/// Whether `DARNER_AUDIO_LOCK_FIX=0` asks to leave the title's code as it is.
fn off() -> bool {
    std::env::var("DARNER_AUDIO_LOCK_FIX").is_ok_and(|v| v.trim() == "0")
}

/// Points the early return of the title's audio mix, taken when it has no
/// output stream, at the function's own exit that gives the stream manager's
/// lock back, and says when the title runs without an output, in the image at
/// `base`, if it is a build we have them for and the switch does not say 0.
/// Each part compares the bytes it replaces (and the exit's) first and is
/// left out alone, with a warning, when they differ. Call once, before the
/// title runs.
pub fn install(blake3_hex: &str, base: usize) {
    const WITHOUT: &str = "without a usable playback device the title's audio stalls and it breaks";
    if off() {
        log::info(format_args!("hook: audio mix lock left as the title has it (DARNER_AUDIO_LOCK_FIX=0)"));
        return;
    }
    let Some(p) = darner_game::hooks::hooks(blake3_hex).and_then(|h| h.audio_mix_unlock.as_ref()) else {
        log::say(true, format_args!("hook: none for this build (audio mix lock): {WITHOUT}"));
        return;
    };
    let f = &p.no_output;
    // SAFETY: the table is for this exact image (its hash), mapped at `base`,
    // and no title code runs yet; `hook_entry` compares the prologue, which is
    // whole instructions without a relative operand.
    let watched = match unsafe { darner_loader::callhook::hook_entry(base + f.rva, f.entry, audio_output_mode) } {
        Ok(()) => true,
        Err(e) => {
            log::say(true, format_args!("hook: audio output mode at title+{:#x} not watched: {e}", f.rva));
            false
        }
    };
    let patched = 'patch: {
        // SAFETY: the table is for this exact image (its hash), mapped at
        // `base`; a read of its code.
        let tail = unsafe { std::slice::from_raw_parts((base + p.tail) as *const u8, p.tail_bytes.len()) };
        if tail != p.tail_bytes {
            log::say(true, format_args!(
                "hook: audio mix lock not patched: the unlocking exit at title+{:#x} is {tail:02x?}, expected {:02x?}; {WITHOUT}",
                p.tail, p.tail_bytes
            ));
            break 'patch false;
        }
        let Some(new) = p.patched() else {
            log::say(true, format_args!("hook: audio mix lock not patched: the unlocking exit is out of a jump's reach; {WITHOUT}"));
            break 'patch false;
        };
        // SAFETY: as above, and no title code runs yet; a `je rel32` becomes
        // one of the same length to another exit of the same function, its
        // old bytes compared first.
        match unsafe { darner_loader::patch(base + p.rva, &p.bytes, &new) } {
            Ok(()) => true,
            Err(e) => {
                log::say(true, format_args!("hook: audio mix lock at title+{:#x} not patched: {e}; {WITHOUT}", p.rva));
                false
            }
        }
    };
    log::info(format_args!(
        "hook: audio mix lock fix on (DARNER_AUDIO_LOCK_FIX=0 turns it off): the mix without an output stream gives its lock back {}, the no-output mode {}",
        if patched { "patched" } else { "NOT patched" },
        if watched { "watched" } else { "NOT watched" }
    ));
}
