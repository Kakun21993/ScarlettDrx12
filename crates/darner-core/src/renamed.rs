//! What a PC keeps from before the program and some of its switches were renamed. [`carry_over`]
//! runs once at the very start so a player's settings, saves and shader cache are found under the
//! new names, and so scripts and settings files that still use an old name keep working.

use std::path::{Path, PathBuf};

/// Every name from before a rename that is still read, with the name that replaced it. This is
/// the one place the old names are written.
pub mod old {
    /// Setting-name prefixes, each with the prefix that replaced it. Applied in order, so a name
    /// renamed twice is carried through both.
    pub const PREFIXES: [(&str, &str); 2] = [("VICTORY_", "DARNER_"), ("DARNER_LARP_", "DARNER_PORTED_")];
    /// The program's name until v2026.12.01: its executable, its `%LOCALAPPDATA%` folder and the
    /// start of its settings file's name.
    pub const NAME: &str = "victory";
    /// The start of the built-in launcher's log names under that name.
    pub const LOG_PREFIX: &str = "victory-nvidia-play-";
}

const NEW_NAME: &str = "darner";

/// `name` (a setting's name) under its current name: unchanged unless it begins with an old prefix.
pub fn new_name(name: &str) -> String {
    let mut name = name.to_owned();
    for (old, new) in old::PREFIXES {
        if let Some(rest) = name.strip_prefix(old) {
            name = format!("{new}{rest}");
        }
    }
    name
}

/// `text` (a settings file) with every line that sets an old name setting the new one.
pub fn new_names(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 64);
    for line in text.split_inclusive('\n') {
        let indent = line.len() - line.trim_start().len();
        out.push_str(&line[..indent]);
        out.push_str(&new_name(&line[indent..]));
    }
    out
}

/// [`carry_over`], with the folder move only when `move_folder` (old tracker #171: `--help` and
/// `--version` moved the old folder before the arguments were read). Settings under old names
/// are copied either way.
pub fn carry_over_with(move_folder: bool) {
    let old: Vec<(String, std::ffi::OsString)> = std::env::vars_os()
        .filter_map(|(k, v)| {
            let k = k.to_str()?;
            let new = new_name(k);
            (new != k).then_some((new, v))
        })
        .collect();
    for (name, value) in old {
        if std::env::var_os(&name).is_none() {
            // SAFETY: called before any other thread is started.
            unsafe { std::env::set_var(name, value) };
        }
    }
    let home = match crate::config::home_override() {
        Some(home) => home,
        None => {
            let Some(base) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) else { return };
            if !move_folder {
                return;
            }
            move_home(&base.join(old::NAME), &base.join(NEW_NAME));
            base.join(NEW_NAME)
        }
    };
    carry_settings(&home);
}

fn move_home(old: &Path, new: &Path) {
    if new.exists() || !old.is_dir() {
        return;
    }
    if std::fs::rename(old, new).is_ok() {
        link(old, new);
    } else {
        link(new, old);
    }
}

/// `at` made a folder link (a junction, which needs no rights) to `to`. Best effort.
fn link(at: &Path, to: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(at)
            .arg(to)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    #[cfg(not(windows))]
    let _ = (at, to);
}

fn carry_settings(home: &Path) {
    let old = home.join(format!("{}-settings.txt", old::NAME));
    let new = home.join(format!("{NEW_NAME}-settings.txt"));
    if new.exists() {
        return;
    }
    if let Ok(text) = std::fs::read_to_string(&old) {
        let _ = std::fs::write(&new, new_names(&text));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = old::PREFIXES[0].0;
    const SECOND: &str = old::PREFIXES[1].0;

    #[test]
    fn old_setting_names_become_the_new_ones() {
        // Renamed twice: the first old prefix in front of the second's tail.
        let twice = format!("{FIRST}{}", &SECOND["DARNER_".len()..]);
        let text = format!(
            "{FIRST}MENU_RES=1440\r\n  {FIRST}TEX_PARK=1\n# {FIRST}NOTE\nOTHER={FIRST}X\nDARNER_A=2\n{SECOND}INPUT=1\n{twice}SDL=1"
        );
        assert_eq!(
            new_names(&text),
            format!(
                "DARNER_MENU_RES=1440\r\n  DARNER_TEX_PARK=1\n# {FIRST}NOTE\nOTHER={FIRST}X\nDARNER_A=2\nDARNER_PORTED_INPUT=1\nDARNER_PORTED_SDL=1"
            )
        );
        assert_eq!(new_name(&format!("{SECOND}SPLIT")), "DARNER_PORTED_SPLIT");
        assert_eq!(new_name("DARNER_PORTED_SPLIT"), "DARNER_PORTED_SPLIT");
        assert_eq!(new_name("DARNER_MENU_RES"), "DARNER_MENU_RES");
    }

    #[test]
    fn an_old_settings_file_is_copied_once_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join(format!("{}-settings.txt", old::NAME));
        let new = dir.path().join("darner-settings.txt");
        std::fs::write(&old, format!("{FIRST}MENU_RES=4k\n")).unwrap();
        carry_settings(dir.path());
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "DARNER_MENU_RES=4k\n");
        assert!(old.is_file());
        std::fs::write(&new, "DARNER_MENU_RES=1440\n").unwrap();
        carry_settings(dir.path());
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "DARNER_MENU_RES=1440\n");
    }

    #[test]
    fn the_old_folder_is_moved_whole_and_only_when_there_is_no_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join(old::NAME), dir.path().join("darner"));
        std::fs::create_dir_all(old.join("data")).unwrap();
        std::fs::write(old.join("data").join("save"), b"1").unwrap();
        move_home(&old, &new);
        assert_eq!(std::fs::read(new.join("data").join("save")).unwrap(), b"1");
        // A second start changes nothing.
        move_home(&old, &new);
        assert_eq!(std::fs::read(new.join("data").join("save")).unwrap(), b"1");
    }
}
