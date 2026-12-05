//! The F1 menu's settings as a launcher outside the game reads and writes them: the rows
//! (`host::menu`'s `ITEMS`) with their pages and value lists, the presets, and
//! `darner-settings.txt` written by the menu's own merge (`merged_settings`) and its atomic
//! write. There is no second format: a launcher and F1 edit the same file the same way, and
//! `darner play` reads it at every start (its `parse_menu`: `DARNER_` lines, the last of a
//! name wins, an empty value is "unset").
//!
//! Every row is a closed list of (stored value, shown label) pairs; `""` is "not set: the
//! build's own default". The GPU row's list is the PC's cards, found at the first call.

use std::io;
use std::path::{Path, PathBuf};

/// The settings file's name, in the Darner folder (`DARNER_HOME`, else `%LOCALAPPDATA%\darner`).
pub const FILE_NAME: &str = "darner-settings.txt";
/// F1's PRESETS row: `custom` or one of [`presets`].
pub const PRESET: &str = "DARNER_MENU_PRESET";

/// One F1 row.
#[derive(Clone, Copy, Debug)]
pub struct Row {
    /// The variable, which is also the file's key (`DARNER_MENU_DLSS`).
    pub key: &'static str,
    /// Its name in the menu.
    pub label: &'static str,
    /// The page it is on (`picture`, `effects`, `lighting`, `memory`, `framegen`, `display`, `stats`,
    /// `controls`, `tools`, `advanced`; PRESETS and PAGE are on every page).
    pub page: &'static str,
    /// (stored value, shown label), in the menu's order. The first is what a start without
    /// the row saved shows.
    pub values: &'static [(&'static str, &'static str)],
    /// A change applies in a running game at once (else at the next start).
    pub live: bool,
    /// A preset sets it; a change by hand makes PRESETS `custom`.
    pub in_presets: bool,
    /// Kept in `darner-settings.txt` (not PAGE, KEY BINDINGS or the two folder rows, which
    /// go to `folders.txt` and `bindings.ini`).
    pub saved: bool,
}

impl Row {
    /// The value the row has with the file's `lines`: the last saved one, else the first listed.
    pub fn current<'a>(&self, lines: &'a [(String, String)]) -> &'a str {
        saved(lines, self.key).unwrap_or_else(|| self.values.first().map_or("", |(v, _)| v))
    }

    /// The label F1 shows for `value`: its listed label (in the menu's language), else the
    /// value itself.
    pub fn label_of<'a>(&self, value: &'a str) -> &'a str {
        self.values
            .iter()
            .find(|(v, _)| *v == value)
            .map_or(value, |(_, label)| darner_core::i18n::text(label))
    }

    /// The row's name as F1 shows it, in the menu's language.
    pub fn name(&self) -> &'static str {
        darner_core::i18n::text(self.label)
    }
}

/// Every F1 row, in the menu's order.
pub fn rows() -> Vec<Row> {
    crate::host::menu_rows()
        .into_iter()
        .map(|r| Row {
            key: r.var,
            label: r.label,
            page: r.page,
            values: r.values,
            live: r.live,
            in_presets: r.in_presets,
            saved: r.saved,
        })
        .collect()
}

/// The presets: (name, the rows it sets), from the most frames (`ultra`) to the best picture
/// (`max`). `darner play` also does more for `ultra` than its rows (`ULTRA_OFF`, a memory cap).
pub fn presets() -> &'static [(&'static str, &'static [(&'static str, &'static str)])] {
    crate::host::menu_presets()
}

/// The rows preset `name` sets; `None` for `custom` or an unknown name.
pub fn preset_rows(name: &str) -> Option<&'static [(&'static str, &'static str)]> {
    presets()
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, rows)| *rows)
}

/// The settings file in the Darner folder `home`.
pub fn file_in(home: &Path) -> PathBuf {
    home.join(FILE_NAME)
}

/// The file F1 saves to in this process (`DARNER_MENU_FILE`, else in `DARNER_HOME`, else in
/// `%LOCALAPPDATA%\darner`).
pub fn default_file() -> Option<PathBuf> {
    crate::host::settings_file()
}

/// The `DARNER_` lines of a settings file's text, in order, as `darner play` reads them.
pub fn parse(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .filter(|(k, _)| {
            k.starts_with("DARNER_")
                && k.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        })
        .collect()
}

/// The lines of the file at `path`; none when it is not there yet.
pub fn read(path: &Path) -> io::Result<Vec<(String, String)>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(parse(&text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// The value the file's `lines` give `key` (the last line wins); `None` when it has none.
pub fn saved<'a>(lines: &'a [(String, String)], key: &str) -> Option<&'a str> {
    lines
        .iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

/// The file's text `previous` with `changes` put in, exactly as F1 saves (the other lines
/// kept, a changed key's old lines replaced, a `DARNER_MENU_` row's unlisted empty value left
/// out).
pub fn merged(previous: &str, changes: &[(&str, &str)]) -> String {
    crate::host::merged_settings(previous, changes)
}

/// Writes `changes` into the settings file at `path` as F1 does: re-read, merged, written
/// beside it and put in its place (a link followed). The folder is made if missing. Rows not
/// kept in the file (PAGE, the folder rows) are left out.
pub fn write(path: &Path, changes: &[(&str, &str)]) -> io::Result<()> {
    let kept: Vec<(&str, &str)> = changes
        .iter()
        .copied()
        .filter(|(k, _)| {
            !matches!(
                *k,
                "DARNER_MENU_PAGE" | "DARNER_MENU_HOME" | "DARNER_MENU_CACHE_DIR"
            )
        })
        .collect();
    let target = crate::host::followed_link(path)?;
    let previous = match std::fs::read_to_string(&target) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    if let Some(dir) = target.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    crate::host::write_whole(&target, merged(&previous, &kept).as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_cover_the_menu_and_its_presets() {
        let all = rows();
        let key = |k: &str| all.iter().find(|r| r.key == k).copied();
        let dlss = key("DARNER_MENU_DLSS").unwrap();
        assert_eq!(dlss.page, "picture");
        assert!(dlss.in_presets && dlss.saved && !dlss.live);
        assert!(dlss.values.iter().any(|(v, _)| *v == "performance"));
        assert!(!key("DARNER_MENU_PAGE").unwrap().saved);
        // Every preset row is a row, with a listed value.
        for (name, rows) in presets() {
            for (k, v) in *rows {
                let row = key(k).unwrap_or_else(|| panic!("{name}: {k}"));
                assert!(
                    row.values.iter().any(|(listed, _)| listed == v),
                    "{name}: {k}={v}"
                );
            }
        }
        assert!(preset_rows("custom").is_none());
        assert!(preset_rows("low").is_some());
    }

    #[test]
    fn screen_effects_are_on_until_their_switch_is_set() {
        let all = rows();
        for k in ["DARNER_NO_VIGNETTE", "DARNER_NO_AIM_VIGNETTE", "DARNER_NO_SCREEN_GRADIENT", "DARNER_NO_SCREEN_OVERLAY", "DARNER_NO_LENS_FLARE", "DARNER_NO_DOF"] {
            let row = all.iter().find(|r| r.key == k).unwrap();
            assert_eq!((row.page, row.current(&[])), ("effects", ""), "{k}");
            assert!(row.saved && !row.live && row.values.iter().any(|(v, _)| *v == "1"), "{k}");
        }
    }

    #[test]
    fn current_value_is_the_last_saved_else_the_first_listed() {
        let all = rows();
        let fps = all.iter().find(|r| r.key == "DARNER_MENU_FPS").unwrap();
        let lines =
            parse("DARNER_MENU_FPS=60\r\nDARNER_MENU_FPS=120\r\n# note=1\r\nnot a line\r\n");
        assert_eq!(fps.current(&lines), "120");
        assert_eq!(fps.label_of("120"), "120");
        assert_eq!(fps.current(&[]), "1000");
        assert_eq!(fps.label_of(fps.current(&[])), "NONE");
    }

    #[test]
    fn writes_as_the_menu_does() {
        let dir = tempfile::tempdir().unwrap();
        let file = file_in(&dir.path().join("home"));
        write(
            &file,
            &[
                ("DARNER_MENU_DLSS", "quality"),
                ("DARNER_MENU_PAGE", "memory"),
            ],
        )
        .unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.starts_with("# Saved by the F1 menu"));
        assert!(text.contains("DARNER_MENU_DLSS=quality\r\n"));
        assert!(!text.contains("DARNER_MENU_PAGE"));
        // Kept lines stay, a changed one is replaced, an old name is carried over, an
        // unlisted empty launcher choice is left out, an empty switch is written.
        std::fs::write(
            &file,
            "VICTORY_PANEL=1\r\nDARNER_MENU_DLSS=off\r\nDARNER_THIN=1\r\n",
        )
        .unwrap();
        write(
            &file,
            &[
                ("DARNER_MENU_DLSS", "performance"),
                ("DARNER_MENU_CONSOLE", ""),
                ("DARNER_AMBIENT", ""),
            ],
        )
        .unwrap();
        let lines = read(&file).unwrap();
        assert_eq!(
            lines,
            [
                ("DARNER_PANEL", "1"),
                ("DARNER_THIN", "1"),
                ("DARNER_MENU_DLSS", "performance"),
                ("DARNER_AMBIENT", "")
            ]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
        );
        assert_eq!(saved(&lines, "DARNER_MENU_CONSOLE"), None);
        assert_eq!(read(&dir.path().join("none.txt")).unwrap(), Vec::new());
    }
}
