//! The `DARNER_*` on/off switches (`DARNER_D3D12_DEBUG=1` and its siblings).
//!
//! Each `toggled!` and `asked_for!` call site writes one INFO line the first time it reads its switch: the value
//! found and whether that turns it on, as the port source's `perf_flags.rs` does, so a log shows which switches a run reached.
//! `DARNER_LOG=darner::switch=off,info` hides them. A switch `DARNER_AB` names is left to `crate::ab`'s own lines.
//! `on()` writes nothing, since some callers read it every frame. Unlike the port source, `off` is not an off value: the
//! documented one is `0`.

use std::ffi::OsStr;

/// Whether a switch's value turns it on: it is set, and is not `0`.
///
/// A switch used to be on whenever its variable existed, so `DARNER_D3D12_WARP=0` (typed to switch it off, or left
/// over from comparing two runs) still selected the software adapter. Any other value keeps the old meaning.
fn value_is_on(value: Option<&OsStr>) -> bool {
    value.is_some_and(|v| v != "0")
}

/// Whether the environment variable `name` switches something on.
pub(crate) fn on(name: &str) -> bool {
    value_is_on(std::env::var_os(name).as_deref())
}

/// A switch that is on unless its variable is `0`, read once; with
/// `DARNER_AB` naming it (diagnostics builds, `crate::ab`), on and off while
/// the title runs. Logs through `::tracing`, so the calling crate depends on `tracing`.
#[cfg(windows)]
#[macro_export]
#[doc(hidden)]
macro_rules! toggled {
    ($name:literal) => {{
        #[cfg(any(feature = "diagnostics", feature = "ab"))]
        {
            static BIT: std::sync::OnceLock<Result<bool, u32>> = std::sync::OnceLock::new();
            match BIT.get_or_init(|| match $crate::ab::bit($name) {
                Some(bit) => Err(bit),
                None => {
                    let raw = std::env::var_os($name);
                    let on = raw.as_ref().is_none_or(|v| v != "0");
                    ::tracing::info!(target: "darner::switch", switch = $name, on, value = ?raw);
                    Ok(on)
                }
            }) {
                Ok(on) => *on,
                Err(bit) => $crate::ab::on(*bit),
            }
        }
        #[cfg(not(any(feature = "diagnostics", feature = "ab")))]
        {
            static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *ON.get_or_init(|| {
                let raw = std::env::var_os($name);
                let on = raw.as_ref().is_none_or(|v| v != "0");
                ::tracing::info!(target: "darner::switch", switch = $name, on, value = ?raw);
                on
            })
        }
    }};
}

/// A switch that is off unless its variable is `1`, read once; with
/// `DARNER_AB` naming it (diagnostics builds), on and off while the title
/// runs. Logs through `::tracing`, so the calling crate depends on `tracing`.
#[cfg(windows)]
#[macro_export]
#[doc(hidden)]
macro_rules! asked_for {
    ($name:literal) => {{
        static ASKED: std::sync::OnceLock<Result<bool, u32>> = std::sync::OnceLock::new();
        let asked = ASKED.get_or_init(|| {
            #[cfg(any(feature = "diagnostics", feature = "ab"))]
            if let Some(bit) = $crate::ab::bit($name) {
                return Err(bit);
            }
            let raw = std::env::var_os($name);
            let on = raw.as_ref().is_some_and(|v| v == "1");
            ::tracing::info!(target: "darner::switch", switch = $name, on, value = ?raw);
            Ok(on)
        });
        match *asked {
            Ok(on) => on,
            #[cfg(any(feature = "diagnostics", feature = "ab"))]
            Err(bit) => $crate::ab::on(bit),
            #[cfg(not(any(feature = "diagnostics", feature = "ab")))]
            Err(_) => false,
        }
    }};
}

#[cfg(test)]
mod tests {
    use super::value_is_on;
    use std::ffi::OsStr;

    #[test]
    fn unset_is_off() {
        assert!(!value_is_on(None));
    }

    #[test]
    fn zero_is_off() {
        assert!(!value_is_on(Some(OsStr::new("0"))));
    }

    #[test]
    fn one_is_on() {
        assert!(value_is_on(Some(OsStr::new("1"))));
    }

    #[test]
    fn other_values_keep_their_old_meaning() {
        // Documented as `=1`; anything else that was on before stays on: only `0` is new.
        for value in ["", "true", "yes", "2", "00", " 0", "0 "] {
            assert!(value_is_on(Some(OsStr::new(value))), "{value:?}");
        }
    }

    #[cfg(windows)]
    mod macros {
        use std::sync::{Arc, Mutex};
        use tracing::span::{Attributes, Id, Record};
        use tracing::{Event, Metadata, Subscriber};

        #[test]
        fn toggled_is_on_unless_zero() {
            // SAFETY: tests of this module only; each variable is this test's own.
            unsafe {
                std::env::set_var("DARNER_TEST_SWITCH_TOGGLED_0", "0");
                std::env::set_var("DARNER_TEST_SWITCH_TOGGLED_1", "1");
                std::env::set_var("DARNER_TEST_SWITCH_TOGGLED_YES", "yes");
            }
            assert!(crate::toggled!("DARNER_TEST_SWITCH_TOGGLED_UNSET"));
            assert!(!crate::toggled!("DARNER_TEST_SWITCH_TOGGLED_0"));
            assert!(crate::toggled!("DARNER_TEST_SWITCH_TOGGLED_1"));
            assert!(crate::toggled!("DARNER_TEST_SWITCH_TOGGLED_YES"));
        }

        #[test]
        fn asked_for_is_on_only_at_one() {
            // SAFETY: tests of this module only; each variable is this test's own.
            unsafe {
                std::env::set_var("DARNER_TEST_SWITCH_ASKED_0", "0");
                std::env::set_var("DARNER_TEST_SWITCH_ASKED_1", "1");
                std::env::set_var("DARNER_TEST_SWITCH_ASKED_YES", "yes");
            }
            assert!(!crate::asked_for!("DARNER_TEST_SWITCH_ASKED_UNSET"));
            assert!(!crate::asked_for!("DARNER_TEST_SWITCH_ASKED_0"));
            assert!(crate::asked_for!("DARNER_TEST_SWITCH_ASKED_1"));
            assert!(!crate::asked_for!("DARNER_TEST_SWITCH_ASKED_YES"));
        }

        /// Keeps the fields of every `darner::switch` event, one string per event.
        #[derive(Clone, Default)]
        struct Lines(Arc<Mutex<Vec<String>>>);

        impl Subscriber for Lines {
            fn enabled(&self, _: &Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _: &Attributes<'_>) -> Id {
                Id::from_u64(1)
            }
            fn record(&self, _: &Id, _: &Record<'_>) {}
            fn record_follows_from(&self, _: &Id, _: &Id) {}
            fn event(&self, event: &Event<'_>) {
                if event.metadata().target() == "darner::switch" {
                    let mut line = Vec::new();
                    event.record(&mut |field: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                        line.push(format!("{field}={value:?}"));
                    });
                    self.0.lock().unwrap().push(line.join(" "));
                }
            }
            fn enter(&self, _: &Id) {}
            fn exit(&self, _: &Id) {}
        }

        #[test]
        fn first_read_writes_one_line() {
            // SAFETY: tests of this module only; the variable is this test's own.
            unsafe { std::env::set_var("DARNER_TEST_SWITCH_LOGGED", "1") };
            let lines = Lines::default();
            tracing::subscriber::with_default(lines.clone(), || {
                for _ in 0..2 {
                    assert!(crate::asked_for!("DARNER_TEST_SWITCH_LOGGED"));
                    assert!(crate::toggled!("DARNER_TEST_SWITCH_LOGGED_UNSET"));
                }
            });
            assert_eq!(
                *lines.0.lock().unwrap(),
                [
                    r#"switch="DARNER_TEST_SWITCH_LOGGED" on=true value=Some("1")"#,
                    r#"switch="DARNER_TEST_SWITCH_LOGGED_UNSET" on=true value=None"#,
                ]
            );
        }
    }
}
