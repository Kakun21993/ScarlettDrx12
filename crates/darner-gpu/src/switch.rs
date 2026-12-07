//! The `DARNER_*` on/off switches (`DARNER_D3D12_DEBUG=1` and its siblings).

use std::ffi::OsStr;

/// Whether a switch's value turns it on: it is set, and is not `0`.
///
/// A switch used to be on whenever its variable existed, so `DARNER_D3D12_WARP=0` (typed to switch it off, or left
/// over from comparing two runs) still selected the software adapter. Any other value keeps the old meaning.
/// The value is trimmed first ([`is_zero`]).
fn value_is_on(value: Option<&OsStr>) -> bool {
    value.is_some_and(|v| !is_zero(v))
}

/// The value without the white space around it: `set DARNER_X=0 && darner ...` in a `.cmd` keeps the space
/// before `&&`, and `0 ` left the switch on. A value that is not Unicode is taken as it is. Ported from larp
/// (larpcity), commit 5e78821.
fn trimmed(value: &OsStr) -> &OsStr {
    value.to_str().map_or(value, |v| OsStr::new(v.trim()))
}

/// Whether a switch's value is `0`, the spaces around it left out (switched off). [`toggled!`] reads it so
/// too; [`asked_for!`] takes `1` with spaces around it (larp (larpcity), commit 39f2d1a: `DARNER_HDR=1 `
/// kept HDR off).
fn is_zero(value: &OsStr) -> bool {
    trimmed(value) == "0"
}

/// Whether the environment variable `name` switches something on.
pub(crate) fn on(name: &str) -> bool {
    value_is_on(std::env::var_os(name).as_deref())
}

/// A switch that is on unless its variable is `0`, read once; with
/// `DARNER_AB` naming it (diagnostics or `ab` builds, `crate::ab`), on and off
/// while the title runs.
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
                // (Trimmed as `is_zero` does: other crates expand this too.)
                None => Ok(std::env::var_os($name).is_none_or(|v| v.to_str().map_or(v != "0", |t| t.trim() != "0"))),
            }) {
                Ok(on) => *on,
                Err(bit) => $crate::ab::on(*bit),
            }
        }
        #[cfg(not(any(feature = "diagnostics", feature = "ab")))]
        {
            static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *ON.get_or_init(|| std::env::var_os($name).is_none_or(|v| v.to_str().map_or(v != "0", |t| t.trim() != "0")))
        }
    }};
}

/// A switch that is off unless its variable is `1`, read once; with
/// `DARNER_AB` naming it (diagnostics builds), on and off while the title
/// runs.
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
            // (Trimmed as `is_one` does: other crates expand this too.)
            Ok(std::env::var_os($name).is_some_and(|v| v.to_str().map_or(v == "1", |t| t.trim() == "1")))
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

/// A switch that is on when its variable is set and is not `0` ([`on`]),
/// read once; with `DARNER_AB` naming it (diagnostics or `ab` builds,
/// `crate::ab`), on and off while the title runs. Inside this crate only.
#[cfg(windows)]
#[macro_export]
#[doc(hidden)]
macro_rules! on_if_set {
    ($name:literal) => {{
        #[cfg(any(feature = "diagnostics", feature = "ab"))]
        {
            static BIT: std::sync::OnceLock<Result<bool, u32>> = std::sync::OnceLock::new();
            match BIT.get_or_init(|| match $crate::ab::bit($name) {
                Some(bit) => Err(bit),
                None => Ok($crate::switch::on($name)),
            }) {
                Ok(on) => *on,
                Err(bit) => $crate::ab::on(*bit),
            }
        }
        #[cfg(not(any(feature = "diagnostics", feature = "ab")))]
        {
            static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *ON.get_or_init(|| $crate::switch::on($name))
        }
    }};
}

/// A switch with values, read once into a `$t` by `$parse` (a function of
/// the variable's text, `None` when it is unset or not Unicode); with
/// `DARNER_AB` naming it as `NAME=a|b` (diagnostics or `ab` builds,
/// `crate::ab`), `$parse` of `a` in the phases with its bit off and of `b` in
/// the others, both parsed once. Named plainly there: `0` off, `1` on.
#[cfg(windows)]
#[macro_export]
#[doc(hidden)]
macro_rules! valued {
    ($name:literal, $t:ty, $parse:expr) => {{
        let parse: fn(Option<&str>) -> $t = $parse;
        #[cfg(any(feature = "diagnostics", feature = "ab"))]
        {
            static BOTH: std::sync::OnceLock<Result<$t, ($t, $t, u32)>> = std::sync::OnceLock::new();
            match BOTH.get_or_init(|| match $crate::ab::values($name) {
                Some((off, on, bit)) => Err((parse(Some(off)), parse(Some(on)), bit)),
                None => Ok(parse(std::env::var($name).ok().as_deref())),
            }) {
                Ok(value) => *value,
                Err((off, on, bit)) => {
                    if $crate::ab::on(*bit) {
                        *on
                    } else {
                        *off
                    }
                }
            }
        }
        #[cfg(not(any(feature = "diagnostics", feature = "ab")))]
        {
            static ONCE: std::sync::OnceLock<$t> = std::sync::OnceLock::new();
            *ONCE.get_or_init(|| parse(std::env::var($name).ok().as_deref()))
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
        for value in ["", "true", "yes", "2", "00"] {
            assert!(value_is_on(Some(OsStr::new(value))), "{value:?}");
        }
    }

    /// Ported from larp (larpcity), commit 5e78821.
    #[test]
    fn zero_turns_it_off_even_with_spaces() {
        for value in ["0", "0 ", " 0", "\t0\r\n"] {
            assert!(!value_is_on(Some(OsStr::new(value))), "{value:?} should turn the switch off");
        }
    }

    /// The macros read the values trimmed. Ported from larp (larpcity), commits 5e78821 and 39f2d1a.
    #[cfg(windows)]
    #[test]
    fn the_macros_read_values_trimmed() {
        // SAFETY: names no other code reads, set before they are read once.
        unsafe {
            std::env::set_var("DARNER_SWITCH_TEST_ASKED", "1 ");
            std::env::set_var("DARNER_SWITCH_TEST_TOGGLED", " 0\r\n");
            std::env::set_var("DARNER_SWITCH_TEST_SET", "0 ");
        }
        assert!(crate::asked_for!("DARNER_SWITCH_TEST_ASKED"), "`1 ` asks for it");
        assert!(!crate::toggled!("DARNER_SWITCH_TEST_TOGGLED"), "` 0` turns it off");
        assert!(!crate::on_if_set!("DARNER_SWITCH_TEST_SET"), "`0 ` leaves it off");
    }
}
