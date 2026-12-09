//! Short key and mouse-button taps kept until the title reads the pad: on
//! every pad device with the port source's routing (`DARNER_PORTED_INPUT=1`),
//! on the keys' stand-in pad alone with `DARNER_KEY_TAPS=1` (both off by
//! default). Never replayed on another device. The stand-in pad is sampled every
//! 8 ms; a press and its release can both fall before the title's next
//! frame reads it, and the press is then never seen. A rising button stays
//! pressed on the stand-in pad until a current reading of it has shown it,
//! or 100 ms have passed. Never replayed after a long stall, nor while the
//! keys do not reach the title (F1 open, a scripted pad).
//!
//! From the port source (`gameinput/taps.rs`, GPL-3.0). Before it, Darner
//! latched mouse buttons only (`mnk::note_button`).
use super::PadState;

/// How long an unread tap is kept, in microseconds.
const KEEP_US: u64 = 100_000;

/// `DARNER_KEY_TAPS=1`.
pub(super) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("DARNER_KEY_TAPS").is_ok_and(|v| v.trim() == "1"))
}

#[derive(Default)]
pub(super) struct Taps {
    previous: u16,
    pending: u16,
    expires: [u64; 16],
}

/// The 14 buttons and the two triggers pressed past half, one bit each.
fn bits(p: PadState) -> u16 {
    (p.buttons & 0x3fff) as u16 | (u16::from(p.left_trigger > 0.5) << 14) | (u16::from(p.right_trigger > 0.5) << 15)
}

impl Taps {
    /// The keys' pad `keys` sampled at `now` (us), with every tap not yet
    /// read still pressed. `active` false forgets them all.
    pub(super) fn poll(&mut self, mut keys: PadState, active: bool, now: u64) -> PadState {
        if !active {
            self.previous = 0;
            self.pending = 0;
            return keys;
        }
        let down = bits(keys);
        let rising = down & !std::mem::replace(&mut self.previous, down);
        self.pending |= rising;
        let mut check = self.pending;
        while check != 0 {
            let i = check.trailing_zeros() as usize;
            let bit = 1u16 << i;
            check &= !bit;
            if rising & bit != 0 {
                self.expires[i] = now.saturating_add(KEEP_US);
            } else if now >= self.expires[i] {
                self.pending &= !bit;
            }
        }
        keys.buttons |= u32::from(self.pending & 0x3fff);
        if self.pending & (1 << 14) != 0 {
            keys.left_trigger = 1.0;
        }
        if self.pending & (1 << 15) != 0 {
            keys.right_trigger = 1.0;
        }
        keys
    }

    /// A current reading has shown `pad`: the taps it shows are done.
    pub(super) fn read(&mut self, pad: PadState) {
        self.pending &= !bits(pad);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::gameinput::A;

    #[test]
    fn a_16ms_press_reaches_a_30fps_reader_once() {
        let neutral = PadState::default();
        let held = PadState { buttons: A, right_trigger: 1., ..neutral };
        let mut t = Taps::default();
        t.poll(held, true, 8_000);
        assert_eq!(t.poll(neutral, true, 24_000), held);
        let read = t.poll(neutral, true, 32_000);
        assert_eq!(read, held);
        t.read(read);
        assert_eq!(t.poll(neutral, true, 40_000), neutral);
    }

    #[test]
    fn a_16ms_press_reaches_a_30fps_reader_once_on_its_own_device() {
        let neutral = PadState::default();
        let held = PadState { buttons: A, right_trigger: 1., ..neutral };
        let mut slots: [Taps; 2] = Default::default();
        for slot in &mut slots {
            slot.poll(held, true, 8_000);
            assert_eq!(slot.poll(neutral, true, 24_000), held);
        }
        slots[1].read(held);
        assert_eq!(slots[1].poll(neutral, true, 32_000), neutral);
        let read = slots[0].poll(neutral, true, 32_000);
        assert_eq!(read, held);
        slots[0].read(read);
        assert_eq!(slots[0].poll(neutral, true, 40_000), neutral);
    }

    #[test]
    fn unread_taps_expire_and_inactive_polls_forget_them() {
        let mut t = Taps::default();
        let rest = PadState::default();
        t.poll(PadState { left_trigger: 1., right_x: 0.8, ..rest }, true, 5);
        let second = PadState { buttons: A, ..rest };
        t.poll(second, true, 80_005);
        // The trigger's tap is past its 100 ms; the button's is not.
        assert_eq!(t.poll(rest, true, 100_005), second);
        assert_eq!(t.poll(rest, false, 105_005), rest);
        assert_eq!(t.poll(rest, true, 115_005), rest);
    }
}
