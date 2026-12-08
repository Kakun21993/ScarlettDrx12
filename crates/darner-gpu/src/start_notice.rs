//! Lines the start adds to the notice at the top of the picture
//! (`host::panel::Notice`), above the warm-up and frame generation lines.

use std::sync::Mutex;

static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The build this program is (`DARNER_BUILD_NAME`, else the release tag it
/// was built at, with the commits since: `v2026.12.02.01-3`).
pub const BUILD: &str = env!("DARNER_BUILD");

static TITLE_BUILD: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Sets the build number the window's title bar shows (the program's own, stamped with the
/// date it was made; [`BUILD`] is what the rest of the program goes by). Once, at the start.
pub fn set_title_build(text: String) {
    let _ = TITLE_BUILD.set(text);
}

/// What the window's title bar shows for the build: what [`set_title_build`] was given, else
/// [`BUILD`].
pub fn title_build() -> &'static str {
    TITLE_BUILD.get().map_or(BUILD, String::as_str)
}

/// Adds `lines` to the start's notice. Call before the title makes its swap
/// chain: the notice is put together once, when the first frame is shown.
pub fn add(lines: &[&str]) {
    LINES.lock().unwrap_or_else(|e| e.into_inner()).extend(lines.iter().map(|l| l.to_string()));
}

/// What [`add`] was given, in order.
pub(crate) fn lines() -> Vec<String> {
    LINES.lock().unwrap_or_else(|e| e.into_inner()).clone()
}
