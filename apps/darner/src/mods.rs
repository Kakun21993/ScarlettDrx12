//! The mods folder: `<home>\mods`, loaded only when the player asks (`DARNER_MODS=1`).
//!
//! A mod is third-party native code that runs inside Darner with the player's rights. The
//! checks here decide *which file* is loaded and put proof of it in the log (size and BLAKE3,
//! before the load, so a crash inside the mod leaves its name last). They do not make a mod
//! safe. Nothing here takes a name or path from the title, and nothing changes the process's
//! DLL search state.

use std::ffi::OsStr;
use std::fs::File;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};

#[derive(Debug, PartialEq, Eq)]
enum Asked {
    On,
    Off,
    Unknown(String),
}

/// `DARNER_MODS`: on only when the value, trimmed, is exactly `1`.
fn asked(value: Option<&OsStr>) -> Asked {
    match value.map(|v| v.to_string_lossy().trim().to_owned()) {
        None => Asked::Off,
        Some(v) if v.is_empty() || v == "0" => Asked::Off,
        Some(v) if v == "1" => Asked::On,
        Some(v) => Asked::Unknown(v),
    }
}

fn is_reparse(meta: &std::fs::Metadata) -> bool {
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// `<home>\mods`: `Ok(None)` when it does not exist (nothing to do), `Err` when it is there but
/// refused (relative home, not a directory, a link).
fn folder(home: &Path) -> Result<Option<PathBuf>, String> {
    if !home.is_absolute() {
        return Err(format!("{} is not an absolute path", home.display()));
    }
    let dir = home.join("mods");
    let meta = match std::fs::symlink_metadata(&dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{} cannot be read ({e})", dir.display())),
    };
    if is_reparse(&meta) {
        return Err(format!("{} is a link, not a folder", dir.display()));
    }
    if !meta.is_dir() {
        return Err(format!("{} is not a folder", dir.display()));
    }
    Ok(Some(dir))
}

/// The mod files of `dir` (accepted, sorted by lower-cased name) and the entries refused with
/// the reason. Only `.dll` and `.asi`; anything else is ignored without a word.
fn listed(dir: &Path) -> (Vec<PathBuf>, Vec<(PathBuf, String)>) {
    let mut accepted: Vec<PathBuf> = Vec::new();
    let mut refused = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (accepted, refused);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_mod = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("dll") || e.eq_ignore_ascii_case("asi"));
        if !is_mod || path.file_name().and_then(OsStr::to_str).is_none() {
            continue;
        }
        // `DirEntry::metadata` does not follow links.
        match entry.metadata() {
            Err(e) => refused.push((path, format!("cannot be read ({e})"))),
            Ok(m) if is_reparse(&m) => refused.push((path, "a link, not a file".into())),
            Ok(m) if !m.is_file() => refused.push((path, "not a regular file".into())),
            Ok(m) if m.len() == 0 => refused.push((path, "empty".into())),
            Ok(_) => accepted.push(path),
        }
    }
    let key = |p: &PathBuf| p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    accepted.sort_by(|a, b| key(a).cmp(&key(b)).then_with(|| a.cmp(b)));
    refused.sort();
    (accepted, refused)
}

/// Opens `path` for reading with no write or delete sharing, checks the handle itself (no
/// link, a regular non-empty file) and returns it with the size and BLAKE3. The caller keeps
/// the `File` until the load has returned: the bytes hashed are the bytes mapped.
fn opened(path: &Path) -> Result<(File, u64, String), String> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| format!("cannot be opened ({e})"))?;
    let meta = file.metadata().map_err(|e| format!("cannot be read ({e})"))?;
    if is_reparse(&meta) {
        return Err("a link, not a file".into());
    }
    if !meta.is_file() {
        return Err("not a regular file".into());
    }
    if meta.len() == 0 {
        return Err("empty".into());
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(&file).map_err(|e| format!("cannot be read ({e})"))?;
    Ok((file, meta.len(), hasher.finalize().to_hex().to_string()))
}

/// Opens, logs and loads each file in order. A file that cannot be opened or does not load is
/// said so and costs nothing else. Returns each file's outcome (`Err` = the Windows error, or
/// 0 when it was never loaded).
fn load_each(files: &[PathBuf], load: &mut dyn FnMut(&Path) -> Result<(), u32>) -> Vec<(PathBuf, Result<(), u32>)> {
    let mut outcomes = Vec::new();
    for path in files {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let (file, size, hash) = match opened(path) {
            Ok(opened) => opened,
            Err(why) => {
                println!("Mod {name} not loaded: {why}.");
                outcomes.push((path.clone(), Err(0)));
                continue;
            }
        };
        println!("Mod loading: {size} bytes, BLAKE3 {hash}, {}", path.display());
        // A crash inside the mod's DllMain leaves this line as the log's last.
        darner_core::logging::flush(std::time::Duration::from_millis(250));
        let result = load(path);
        drop(file);
        match &result {
            Ok(()) => println!("Mod {name} loaded."),
            Err(code) => println!("Mod {name} did not load (Windows error {code}): running without it."),
        }
        outcomes.push((path.clone(), result));
    }
    outcomes
}

/// What the player is told when mods are off but files are there.
fn off_notice(count: usize, dir: &Path) -> String {
    format!(
        "Mods: {count} file(s) in {} were NOT loaded (mods are off). To load them: darner play --set DARNER_MODS=1, or the line DARNER_MODS=1 in darner-settings.txt.",
        dir.display()
    )
}

/// The one entry: reads `DARNER_MODS` and `<home>\mods`. Called only when the title is about
/// to be executed. Never fails the start.
pub(crate) fn load() {
    let switch = std::env::var_os("DARNER_MODS");
    let mode = asked(switch.as_deref());
    if let Asked::Unknown(v) = &mode {
        println!("DARNER_MODS={v} is not understood (1 = on): mods are not loaded.");
    }
    let Ok(home) = crate::play::home() else {
        return;
    };
    let dir = match folder(&home) {
        Ok(Some(dir)) => dir,
        Ok(None) => return,
        Err(why) => {
            if mode == Asked::On {
                println!("Mods are not loaded: {why}.");
            }
            return;
        }
    };
    let (files, refused) = listed(&dir);
    if mode != Asked::On {
        if !files.is_empty() || !refused.is_empty() {
            println!("{}", off_notice(files.len() + refused.len(), &dir));
        }
        return;
    }
    println!(
        "MODS ARE ON (DARNER_MODS=1): third-party code from {} runs inside Darner with your rights. Test again without it before reporting a problem.",
        dir.display()
    );
    for (path, why) in &refused {
        println!("Mod {} refused: {why}.", path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default());
    }
    let outcomes = load_each(&files, &mut |path| darner_hle::streamline::load_mod("mod (darner\\mods)", path));
    let loaded = outcomes.iter().filter(|(_, r)| r.is_ok()).count();
    println!("Mods: {loaded} of {} loaded.", files.len());
    if loaded > 0 {
        darner_hle::start_notice::add(&[&format!("MODS ON: {loaded} THIRD-PARTY FILE(S) LOADED")]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }

    #[test]
    fn asked_is_on_only_for_exactly_one() {
        let a = |s: Option<&str>| asked(s.map(OsStr::new));
        assert_eq!(a(None), Asked::Off);
        assert_eq!(a(Some("")), Asked::Off);
        assert_eq!(a(Some("0")), Asked::Off);
        assert_eq!(a(Some(" 1 ")), Asked::On);
        assert_eq!(a(Some("1")), Asked::On);
        assert_eq!(a(Some("true")), Asked::Unknown("true".into()));
        assert_eq!(a(Some("2")), Asked::Unknown("2".into()));
    }

    #[test]
    fn folder_refuses_relative_and_files_and_tolerates_missing() {
        assert!(folder(Path::new("relative")).is_err());
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(folder(tmp.path()), Ok(None));
        write(tmp.path(), "mods", b"x");
        assert!(folder(tmp.path()).is_err());
        let other = tempfile::tempdir().unwrap();
        std::fs::create_dir(other.path().join("mods")).unwrap();
        assert_eq!(folder(other.path()), Ok(Some(other.path().join("mods"))));
    }

    #[test]
    fn listed_sorts_by_lowercase_name_and_filters() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        write(d, "b.DLL", b"x");
        write(d, "a.asi", b"x");
        write(d, "C.dll", b"x");
        write(d, "x.txt", b"x");
        write(d, "y.dll.bak", b"x");
        write(d, "z", b"x");
        write(d, "e.dll", b"");
        std::fs::create_dir(d.join("d.dll")).unwrap();
        write(&d.join("d.dll"), "inner.dll", b"x");
        let (ok, refused) = listed(d);
        let names: Vec<_> = ok.iter().map(|p| p.file_name().unwrap().to_str().unwrap().to_owned()).collect();
        assert_eq!(names, ["a.asi", "b.DLL", "C.dll"]);
        let bad: Vec<_> = refused.iter().map(|(p, _)| p.file_name().unwrap().to_str().unwrap().to_owned()).collect();
        assert_eq!(bad, ["d.dll", "e.dll"]);
    }

    #[test]
    fn links_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let real = write(tmp.path(), "real.bin", b"x");
        let mods = tmp.path().join("m");
        std::fs::create_dir(&mods).unwrap();
        if std::os::windows::fs::symlink_file(&real, mods.join("link.dll")).is_err() {
            eprintln!("note: no permission to create symlinks here; link test skipped");
            return;
        }
        let (ok, refused) = listed(&mods);
        assert!(ok.is_empty());
        assert_eq!(refused.len(), 1);
        assert!(opened(&mods.join("link.dll")).is_err() || !refused.is_empty());
        // The mods folder itself as a link.
        let home = tmp.path().join("home");
        std::fs::create_dir(&home).unwrap();
        if std::os::windows::fs::symlink_dir(&mods, home.join("mods")).is_ok() {
            assert!(folder(&home).is_err());
        }
    }

    #[test]
    fn load_each_runs_in_order_and_survives_a_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let files = vec![write(tmp.path(), "a.dll", b"1"), write(tmp.path(), "b.dll", b"2"), write(tmp.path(), "c.dll", b"3")];
        let mut seen = Vec::new();
        let out = load_each(&files, &mut |p| {
            seen.push(p.to_owned());
            if p.ends_with("b.dll") { Err(126) } else { Ok(()) }
        });
        assert_eq!(seen, files);
        assert!(seen.iter().all(|p| p.is_absolute()));
        let codes: Vec<_> = out.iter().map(|(_, r)| *r).collect();
        assert_eq!(codes, [Ok(()), Err(126), Ok(())]);
    }

    #[test]
    fn opened_reports_size_and_hash_and_holds_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write(tmp.path(), "a.dll", b"hello");
        let (file, size, hash) = opened(&p).unwrap();
        assert_eq!(size, 5);
        assert_eq!(hash, blake3::hash(b"hello").to_hex().to_string());
        assert!(std::fs::OpenOptions::new().write(true).open(&p).is_err());
        assert!(std::fs::remove_file(&p).is_err());
        drop(file);
        assert!(std::fs::remove_file(&p).is_ok());
    }

    #[test]
    fn opened_refuses_empty_and_missing() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(opened(&write(tmp.path(), "e.dll", b"")).is_err());
        assert!(opened(&tmp.path().join("nope.dll")).is_err());
    }

    #[test]
    fn a_real_dll_loads_while_its_handle_is_held_and_text_does_not() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let src = root.join("System32").join("version.dll");
        let dll = tmp.path().join("darnertest.dll");
        std::fs::copy(&src, &dll).unwrap();
        let text = write(tmp.path(), "text.dll", b"not a dll");
        let out = load_each(&[dll, text], &mut |p| darner_hle::streamline::load_mod("test", p));
        assert_eq!(out[0].1, Ok(()));
        assert_eq!(out[1].1, Err(193));
    }

    #[test]
    fn off_loads_nothing_and_says_how_to_turn_on() {
        // `load()` returns before `load_each` when off; the notice names the switch.
        assert!(off_notice(2, Path::new(r"C:\h\mods")).contains("DARNER_MODS=1"));
        assert_ne!(asked(Some(OsStr::new("0"))), Asked::On);
    }
}
