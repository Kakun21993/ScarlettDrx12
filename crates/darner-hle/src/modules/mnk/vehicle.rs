//! Opt-in keyboard driving for the native mouse path (`DARNER_KEYBOARD_DRIVING=1`).
//!
//! Darner already maps forward/back to throttle/brake and sends mouse inputs
//! through a separate overlay. With the shipped bindings, Space instead sends
//! X and the lean keys also send their on-foot buttons. Like the port source
//! (`modules/gameinput/mouse.rs`), reserve these keys before building the pad
//! so a different key bound to the same button can still press it.

use super::super::{
    A, KeyState, PadState, VehicleSeat, bindings_only, bound_only_pad, same_key,
    scale_key_sticks_live, stand_in_pad,
};
use super::Bindings;
use darner_core::pad::letter_position;

pub(super) const DEFAULT_HANDBRAKE: u8 = 0x20; // Space

/// `DriverHandbrake` names a keyboard key. Shift and Ctrl are reserved for lean.
pub(super) fn handbrake_key(input: &str) -> Option<u8> {
    super::key(input).filter(|&vk| {
        vk >= 0x08 && !matches!(vk, super::WHEEL_UP | super::WHEEL_DOWN) && lean_direction(vk) == 0
    })
}

fn lean_direction(vk: u8) -> i8 {
    match vk {
        0x10 | 0xA0 | 0xA1 => 1,  // Shift, either side
        0x11 | 0xA2 | 0xA3 => -1, // Ctrl, either side
        _ => 0,
    }
}

pub(in super::super) fn native_pad(keys: &[KeyState], seat: VehicleSeat) -> Option<PadState> {
    if seat != VehicleSeat::Driver || !darner_gpu::asked_for!("DARNER_KEYBOARD_DRIVING") {
        return None;
    }
    let bindings = super::config();
    Some(driver_pad(keys, bindings.as_deref(), bindings_only()))
}

fn driver_pad(keys: &[KeyState], bindings: Option<&Bindings>, only: bool) -> PadState {
    let to_pad = |keys: &[KeyState]| {
        if let Some(b) = bindings.filter(|_| only) {
            scale_key_sticks_live(bound_only_pad(keys, &b.buttons, &b.axes, true), true)
        } else {
            stand_in_pad(keys, VehicleSeat::Driver, bindings.map(|b| b.buttons.as_slice()))
        }
    };
    let mut pad = to_pad(keys);
    let handbrake = bindings.map_or(DEFAULT_HANDBRAKE, |b| b.driver_handbrake);
    let handbrake_scan = letter_position(handbrake);
    let mut regular = Vec::with_capacity(keys.len());
    let (mut lean_up, mut lean_down, mut brake) = (false, false, false);
    for &key in keys {
        match lean_direction(key.virtual_key) {
            1 => lean_up = true,
            -1 => lean_down = true,
            _ if handbrake_scan.map_or_else(
                || same_key(handbrake, key.virtual_key),
                |scan| scan == key.scan_code,
            ) => brake = true,
            _ => regular.push(key),
        }
    }

    if regular.len() == keys.len() {
        return pad;
    }
    // Only the buttons consume those keys. Keep the triggers and steering
    // from the original keyboard sample, including explicit axis binds.
    pad.buttons = to_pad(&regular).buttons;
    let lean = PadState { left_y: f32::from(lean_up) - f32::from(lean_down), ..Default::default() };
    pad.left_y = scale_key_sticks_live(lean, false).left_y;
    if brake {
        pad.buttons |= A;
    }
    pad
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::gameinput::{LEFT_STICK, RIGHT_SHOULDER, X};

    fn key(virtual_key: u8) -> KeyState {
        KeyState {
            scan_code: letter_position(virtual_key).unwrap_or_default(),
            virtual_key,
            ..Default::default()
        }
    }

    #[test]
    fn native_fallback_obeys_drive_switch() {
        // Environment-backed switches and bindings are cached for the process.
        const CHILD: &str = "DARNER_TEST_DRIVING_CHILD";
        if let Some(enabled) = std::env::var_os(CHILD) {
            use crate::modules::gameinput::fallback_for_seat;
            let keys = [key(b'W'), key(0x20), key(0xA0)];
            let driver = fallback_for_seat(&keys, VehicleSeat::Driver);
            assert_eq!(driver.buttons, if enabled == "1" { A } else { A | X });
            assert_eq!(driver.right_trigger, 1.0);
            let passenger = fallback_for_seat(&[key(0x20)], VehicleSeat::Passenger);
            assert_eq!(passenger.buttons, X);
            return;
        }

        let (_, module) = module_path!().split_once("::").unwrap();
        let name = format!("{module}::native_fallback_obeys_drive_switch");
        let bindings = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bindings.ini");
        for (only, enabled) in [("0", "0"), ("0", "1"), ("1", "0"), ("1", "1")] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &name])
                .env(CHILD, enabled)
                .env("DARNER_MNK", "1")
                .env("DARNER_NATIVE_MOUSE", "1")
                .env("DARNER_MNK_BINDINGS", &bindings)
                .env("DARNER_BINDINGS_ONLY", only)
                .env("DARNER_KEYBOARD_DRIVING", enabled)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}");
        }
    }

    #[test]
    fn driver_handbrake_and_lean_keep_throttle_and_brake() {
        let shipped = super::super::parse(include_str!("../../../../../bindings.ini")).unwrap();
        for only in [false, true] {
            let throttle = driver_pad(&[key(b'W'), key(0x20), key(0xA0)], Some(&shipped), only);
            assert_eq!(throttle.buttons, A);
            assert_eq!((throttle.left_trigger, throttle.right_trigger, throttle.left_y), (0.0, 1.0, 1.0));

            let brake = driver_pad(&[key(b'S'), key(0xA3)], Some(&shipped), only);
            assert_eq!(brake.buttons, 0);
            assert_eq!((brake.left_trigger, brake.right_trigger, brake.left_y), (1.0, 0.0, -1.0));

            let opposite = driver_pad(&[key(0xA1), key(0xA2)], Some(&shipped), only);
            assert_eq!((opposite.buttons, opposite.left_y), (0, 0.0));
        }
        assert_eq!(driver_pad(&[key(0x20)], None, false).buttons, A);
        assert_eq!(stand_in_pad(&[key(0x20)], VehicleSeat::Driver, Some(&shipped.buttons)).buttons, X);
    }

    #[test]
    fn handbrake_and_lean_consume_the_key_and_preserve_other_bindings() {
        let bindings = super::super::parse(
            "A = Shift, Enter\nLS = Ctrl, G\nX = Space, H\nRB = V, Q\nDriverHandbrake = V",
        ).unwrap();
        for only in [false, true] {
            let handbrake = driver_pad(&[key(b'V')], Some(&bindings), only);
            assert_eq!(handbrake.buttons, A);

            let keys = [key(0xA1), key(0xA2), key(13), key(b'G'), key(b'Q'), key(0x20)];
            let pad = driver_pad(&keys, Some(&bindings), only);
            assert_eq!(pad.buttons, A | LEFT_STICK | RIGHT_SHOULDER | X);
            assert_eq!(pad.left_y, 0.0);
        }
    }

    #[test]
    fn button_remap_preserves_explicit_axis_bindings() {
        let bindings = super::super::parse("RT = Space\nLT = Ctrl").unwrap();
        let pad = driver_pad(&[key(0x20), key(0xA2)], Some(&bindings), true);
        assert_eq!(pad.buttons, A);
        assert_eq!((pad.left_trigger, pad.right_trigger, pad.left_y), (1.0, 1.0, -1.0));
    }

    #[test]
    fn letter_handbrake_uses_its_position_without_stealing_throttle() {
        let bindings = super::super::parse("MoveUp = W\nDriverHandbrake = Z").unwrap();
        // On AZERTY the key printed Z occupies the US W position.
        let throttle = KeyState { virtual_key: b'Z', ..key(b'W') };
        let handbrake = KeyState { virtual_key: b'W', ..key(b'Z') };
        for only in [false, true] {
            let pad = driver_pad(&[throttle], Some(&bindings), only);
            assert_eq!(pad.buttons & A, 0);
            assert_eq!(pad.right_trigger, 1.0);
            assert_eq!(driver_pad(&[handbrake], Some(&bindings), only).buttons & A, A);
        }
    }

    #[test]
    fn driver_handbrake_parses_keyboard_keys_only() {
        assert_eq!(handbrake_key("Space"), Some(DEFAULT_HANDBRAKE));
        assert_eq!(handbrake_key("0xA4"), Some(0xA4));
        for key in ["Shift", "0xA3", "Mouse4", "WheelUp", "Space, V"] {
            assert!(handbrake_key(key).is_none(), "{key}");
        }
    }

    #[test]
    fn native_vehicle_map_leaves_other_seats_to_the_normal_path() {
        for seat in [VehicleSeat::None, VehicleSeat::Passenger, VehicleSeat::AircraftPilot] {
            assert_eq!(native_pad(&[key(0x20)], seat), None);
        }
    }
}
