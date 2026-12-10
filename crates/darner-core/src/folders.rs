//! The folders F1 picks (TOOLS page: DARNER FOLDER, SHADER CACHE FOLDER).
//!
//! The menu writes them to `%LOCALAPPDATA%\darner\folders.txt`, always there: the settings file
//! lives in the Darner folder, so it cannot say where that folder is. At a start, [`apply`] puts
//! them into the environment as `DARNER_HOME` and `DARNER_CACHE_DIR`, and moves what was in the
//! old folders on startup. If the home copy fails, that run uses the old home and the next
//! start retries. A variable set in Windows (`setx DARNER_HOME ...`, a bench's own)
//! wins over the file, and then nothing is moved.
//!
//! The file's lines (`KEY=value`):
//! - `DARNER_HOME`, `DARNER_CACHE_DIR`: the picked folders, empty for the default;
//! - `MOVE_HOME_FROM`, `MOVE_CACHE_FROM`: the folders in use when the pick was saved, until the
//!   next start has moved their files.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// The file's name, in `%LOCALAPPDATA%\darner`.
pub const FILE: &str = "folders.txt";
/// Set beside `DARNER_HOME` / `DARNER_CACHE_DIR` when [`apply`] put it there from the file, so a
/// restart (which inherits the environment) reads the file again instead of taking the
/// variable as set in Windows.
pub const PICKED_HOME: &str = "DARNER_HOME_PICKED";
pub const PICKED_CACHE: &str = "DARNER_CACHE_DIR_PICKED";
pub const HOME: &str = "DARNER_HOME";
pub const CACHE: &str = "DARNER_CACHE_DIR";
pub const MOVE_HOME_FROM: &str = "MOVE_HOME_FROM";
pub const MOVE_CACHE_FROM: &str = "MOVE_CACHE_FROM";

/// `%LOCALAPPDATA%\darner\folders.txt`.
#[must_use]
pub fn file() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()).map(|base| PathBuf::from(base).join("darner").join(FILE))
}

/// The file's `KEY=value` lines (the last of a key wins).
#[must_use]
pub fn parse(text: &str) -> Vec<(String, String)> {
    let mut all: Vec<(String, String)> = Vec::new();
    for (k, v) in text.lines().filter_map(|l| l.split_once('=')) {
        let (k, v) = (k.trim().to_owned(), v.trim().to_owned());
        if k.starts_with('#') {
            continue;
        }
        all.retain(|(old, _)| *old != k);
        all.push((k, v));
    }
    all
}

#[must_use]
pub fn value<'a>(lines: &'a [(String, String)], key: &str) -> Option<&'a str> {
    lines.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// Whether `DARNER_CACHE_DIR` names a folder someone set for this run (a bench, a test, the
/// Windows variable): then a start keeps an older translator's shaders and preloads only for
/// missing pipelines. A folder picked in F1 is the player's cache like the default one.
#[must_use]
pub fn cache_named() -> bool {
    std::env::var_os(CACHE).is_some() && !picked(PICKED_CACHE)
}

fn picked(marker: &str) -> bool {
    std::env::var_os(marker).is_some_and(|v| v == "1")
}

/// Set from the outside: present and not put there by [`apply`].
fn outside(var: &str, marker: &str) -> bool {
    std::env::var_os(var).is_some_and(|v| !v.is_empty()) && !picked(marker)
}

/// At a start, before anything reads the folders: puts F1's picked folders into the environment
/// and, the first start after a pick, moves the old folders' files. Returns lines to show.
///
/// # Safety
/// Sets environment variables: call before any other thread is started.
pub unsafe fn apply() -> Vec<String> {
    let Some(file) = file() else { return Vec::new() };
    let Ok(text) = std::fs::read_to_string(&file) else { return Vec::new() };
    let lines = parse(&text);
    let mut said = Vec::new();
    let home_outside = outside(HOME, PICKED_HOME);
    let cache_outside = outside(CACHE, PICKED_CACHE);
    for (var, marker, from_outside) in [(HOME, PICKED_HOME, home_outside), (CACHE, PICKED_CACHE, cache_outside)] {
        if from_outside {
            continue;
        }
        match value(&lines, var).filter(|v| !v.is_empty()) {
            // SAFETY: the caller's: no other thread yet.
            Some(v) => unsafe {
                std::env::set_var(var, v);
                std::env::set_var(marker, "1");
            },
            // SAFETY: the caller's: no other thread yet.
            None => unsafe {
                std::env::remove_var(var);
                std::env::remove_var(marker);
            },
        }
    }
    let home_from = value(&lines, MOVE_HOME_FROM).filter(|v| !v.is_empty()).map(PathBuf::from);
    let cache_from = value(&lines, MOVE_CACHE_FROM).filter(|v| !v.is_empty()).map(PathBuf::from);
    if home_from.is_none() && cache_from.is_none() {
        return said;
    }
    // A folder set in Windows decides this run: its move waits. So does the cache's when it is
    // the one in a Darner folder set in Windows (a bench's own home).
    let cache_picked = value(&lines, CACHE).is_some_and(|v| !v.is_empty());
    let home_from = home_from.filter(|_| !home_outside);
    let cache_from = cache_from.filter(|_| !cache_outside && (cache_picked || !home_outside));
    let Some(home) = crate::config::home_override().or_else(|| file.parent().map(Path::to_path_buf)) else { return said };
    let mut retry_home = None;
    if let Some(from) = home_from.as_deref().filter(|from| !same(from, &home)) {
        said.push(format!("Darner folder: copying settings, saves and downloads from {} to {} ...", from.display(), home.display()));
        match copy_home(from, &home) {
            Ok(()) => said.push(format!("Darner folder: done. The old folder {} is kept; delete it once all is well.", from.display())),
            Err(e) => {
                said.push(format!("Darner folder: copying failed ({e}). Using {} for this run. The next start will retry.", from.display()));
                retry_home = Some(from);
            }
        }
    }
    // A cache that follows the home waits with it. An independently picked cache can move now.
    let cache_from = cache_from.filter(|_| retry_home.is_none() || cache_picked);
    if let Some(from) = cache_from.as_deref().filter(|from| from.is_dir()) {
        match move_picked_cache(from, home_from.as_deref(), &home) {
            Ok(Some(message)) => said.push(message),
            Ok(None) => {}
            Err(e) => said.push(format!("Shader cache: could not verify the folders ({e:#}). Kept {} in place.", from.display())),
        }
    }
    if let Some(from) = retry_home {
        // SAFETY: the caller starts no other threads until apply returns. An inherited restart
        // must still read the pending pick, including when the destination is the default home.
        unsafe {
            std::env::set_var(HOME, from);
            std::env::set_var(PICKED_HOME, "1");
        }
    }
    let home_done = home_from.is_some() && retry_home.is_none();
    let cache_tried = cache_from.is_some();
    if (home_done || cache_tried) && let Err(e) = finish_moves(&file, &text, &lines, home_done, cache_tried) {
        said.push(format!("Darner folder: could not update {} ({e}). The saved picks are kept.", file.display()));
    }
    said
}

fn finish_moves(file: &Path, original: &str, lines: &[(String, String)], home_done: bool, cache_tried: bool) -> io::Result<()> {
    let mut pending = tempfile::NamedTempFile::new_in(file.parent().unwrap_or(Path::new(".")))?;
    pending.write_all(b"# The folders picked in F1 (TOOLS). Empty: the default.\r\n")?;
    for (key, value) in lines {
        if !(home_done && key == MOVE_HOME_FROM || cache_tried && key == MOVE_CACHE_FROM) {
            write!(pending, "{key}={value}\r\n")?;
        }
    }
    pending.as_file().sync_all()?;
    // A long copy may have outlived the pick that started it.
    if fs::read_to_string(file)? == original {
        pending.persist(file).map_err(|e| e.error)?;
    }
    Ok(())
}

fn same(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().trim_end_matches(['\\', '/']).to_ascii_lowercase();
    norm(a) == norm(b)
}

/// A pending record may come from an older menu that guessed the cache was under the home.
fn move_picked_cache(from: &Path, old_home: Option<&Path>, home: &Path) -> anyhow::Result<Option<String>> {
    let config = crate::Config::load()?;
    let to = config.cache_dir.as_path();
    if same(from, to) {
        return Ok(None);
    }
    // When saves follow the home, keep the previous home's copy safe as well.
    let old_data = old_home.filter(|_| same(&config.data_dir, &home.join("data"))).map(|old| old.join("data"));
    for data in std::iter::once(config.data_dir.as_path()).chain(old_data.as_deref()) {
        for cache in [from, to] {
            if crate::policy::is_within(cache, data)? || crate::policy::is_within(data, cache)? {
                return Ok(Some(format!("Shader cache: {} overlaps the save folder {}. Skipped the move.", cache.display(), data.display())));
            }
        }
    }
    Ok(Some(move_cache(from, to)))
}

/// One folder inside the other: nothing can be moved between them.
fn nested(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| format!("{}\\", p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase());
    let (a, b) = (norm(a), norm(b));
    a.starts_with(&b) || b.starts_with(&a)
}

/// What a home move leaves behind: the caches (moved on their own, or made again), the logs.
fn stays(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == "cache" || name.starts_with("cache-") || name == "logs" || name == FILE
}

/// Copies the old home's files (settings, saves, bindings, NVIDIA's and AMD's downloads) into
/// the new one, never over a file already there.
fn copy_home(from: &Path, to: &Path) -> io::Result<()> {
    if crate::policy::is_within(to, from).map_err(io::Error::other)? {
        if crate::policy::is_within(from, to).map_err(io::Error::other)? {
            return Ok(()); // Two spellings of the same home.
        }
        return Err(io::Error::other(format!("the picked home {} is inside the old home", to.display())));
    }
    let entries = fs::read_dir(from)?;
    fs::create_dir_all(to)?;
    // Finish reading the old home before publishing any files. If a save is locked or the
    // disk fills, the player can keep saving in the old home and the retry reads it afresh.
    let mut staged = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if stays(&name.to_string_lossy()) {
            continue;
        }
        copy_tree(&entry.path(), &to.join(name), &mut |src, dst| {
            let pending = tempfile::NamedTempFile::new_in(dst.parent().expect("a child of the new home"))?;
            fs::copy(src, pending.path()).map_err(|e| io::Error::new(e.kind(), format!("copying {}: {e}", src.display())))?;
            pending.as_file().sync_all()?;
            staged.push((pending.into_temp_path(), dst.to_owned()));
            Ok(())
        })?;
    }
    for (pending, dst) in staged {
        match pending.persist_noclobber(&dst) {
            Ok(()) => {}
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists && dst.is_file() => {}
            Err(e) => return Err(e.error),
        }
    }
    Ok(())
}

/// Copies `from` (a file or a folder) to `to`, keeping any file already at `to`.
fn copy_tree(from: &Path, to: &Path, copy_file: &mut impl FnMut(&Path, &Path) -> io::Result<()>) -> io::Result<()> {
    let kind = fs::symlink_metadata(from)?.file_type();
    if kind.is_dir() {
        fs::create_dir_all(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            copy_tree(&entry.path(), &to.join(entry.file_name()), copy_file)?;
        }
    } else if kind.is_file() {
        match fs::symlink_metadata(to) {
            Ok(meta) if meta.is_file() || (meta.is_symlink() && to.is_file()) => {}
            Ok(_) => return Err(io::Error::other(format!("{} is not a regular file", to.display()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => copy_file(from, to)?,
            Err(e) => return Err(e),
        }
    }
    // Source links are left out: the folder holds none of ours.
    Ok(())
}

fn is_empty_dir(p: &Path) -> bool {
    std::fs::read_dir(p).map_or(true, |mut d| d.next().is_none())
}

/// Copy on the destination volume and publish the completed directory in one rename.
fn copy_cache(from: &Path, to: &Path, parent: &Path) -> io::Result<()> {
    if to.try_exists()? {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "the destination already exists"));
    }
    if crate::policy::is_within(parent, from).map_err(io::Error::other)? {
        return Err(io::Error::other("the new cache's parent is inside the old cache"));
    }
    let staging = tempfile::Builder::new().prefix(".darner-cache-move-").tempdir_in(parent)?;
    copy_tree(from, staging.path(), &mut |src, dst| fs::copy(src, dst).map(|_| ()))?;
    fs::rename(staging.path(), to)?;
    let _ = staging.keep();
    Ok(())
}

/// Moves the shader cache: renamed on the same drive, else copied, then the old one deleted
/// (it is ours and made again when missing). A new folder that already holds a cache is used
/// as it is and the old one kept.
fn move_cache(from: &Path, to: &Path) -> String {
    let Some(parent) = to.parent() else {
        return format!("Shader cache: choose a folder below {}. The old cache {} is kept.", to.display(), from.display());
    };
    if from.parent().is_none() {
        return format!("Shader cache: cannot move the drive root {}. Choose a cache subfolder.", from.display());
    }
    let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    if nested(from, to) {
        return format!("Shader cache: {} and {} are one inside the other; not moved.", from.display(), to.display());
    }
    if to.exists() && !is_empty_dir(to) {
        return format!("Shader cache: {} already holds files and is used as it is; the old cache {} is kept.", to.display(), from.display());
    }
    if let Err(e) = fs::create_dir_all(parent) {
        return format!("Shader cache: could not prepare {} ({e}). The old cache {} is kept.", parent.display(), from.display());
    }
    if let Err(e) = fs::remove_dir(to)
        && e.kind() != io::ErrorKind::NotFound
    {
        return format!("Shader cache: could not prepare {} ({e}). The old cache {} is kept.", to.display(), from.display());
    }
    // F1's SAVE AND RESTART NOW starts us while the last run may still be saving its pipeline
    // library: a folder with an open file cannot be renamed, so wait for it a little.
    let same_drive = |a: &Path, b: &Path| a.components().next() == b.components().next();
    for _ in 0..if same_drive(from, to) { 20 } else { 1 } {
        if std::fs::rename(from, to).is_ok() {
            return format!("Shader cache: moved from {} to {}.", from.display(), to.display());
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    println!("Shader cache: copying {} to {} (other drive, this can take a few minutes) ...", from.display(), to.display());
    match copy_cache(from, to, parent) {
        Ok(()) => match std::fs::remove_dir_all(from) {
            Ok(()) => format!("Shader cache: moved to {}.", to.display()),
            Err(e) => format!("Shader cache: copied to {}; the old one at {} could not all be deleted ({e}).", to.display(), from.display()),
        },
        Err(e) => format!("Shader cache: copying to {} failed ({e}); shaders the new folder lacks are made again. The old cache {} is kept.", to.display(), from.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_line_of_a_key_wins_and_comments_are_skipped() {
        let lines = parse("# x\r\nDARNER_HOME=C:\\a\r\nDARNER_HOME=D:\\darner\r\nDARNER_CACHE_DIR=\r\n");
        assert_eq!(value(&lines, HOME), Some("D:\\darner"));
        assert_eq!(value(&lines, CACHE), Some(""));
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn folders_compare_without_case_or_a_last_slash() {
        assert!(same(Path::new(r"D:\Darner\"), Path::new(r"d:\darner")));
        assert!(nested(Path::new(r"D:\darner"), Path::new(r"D:\darner\cache")));
        assert!(!nested(Path::new(r"D:\darner"), Path::new(r"D:\darner-cache")));
    }

    #[cfg(windows)]
    #[test]
    fn a_failed_cache_copy_keeps_the_source_and_hides_the_destination() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = tempfile::tempdir().unwrap();
        let from = root.path().join("old");
        let to = root.path().join("new");
        fs::create_dir(&from).unwrap();
        fs::write(from.join("a-readable.bin"), "first").unwrap();
        let locked = from.join("b-locked.bin");
        fs::write(&locked, "second").unwrap();

        let held = fs::OpenOptions::new().read(true).share_mode(0).open(&locked).unwrap();
        assert!(copy_cache(&from, &to, root.path()).is_err());
        assert!(!to.exists());
        assert_eq!(fs::read_to_string(from.join("a-readable.bin")).unwrap(), "first");

        drop(held);
        copy_cache(&from, &to, root.path()).unwrap();
        assert_eq!(fs::read_to_string(to.join("a-readable.bin")).unwrap(), "first");
        assert_eq!(fs::read_to_string(to.join("b-locked.bin")).unwrap(), "second");
        assert!(from.is_dir());
    }

    #[cfg(windows)]
    #[test]
    fn a_cache_move_rejects_a_drive_root() {
        let cache = tempfile::tempdir().unwrap();
        let drive = Path::new(r"Q:\");
        assert!(move_cache(cache.path(), drive).contains("choose a folder below"));
        assert!(move_cache(drive, cache.path()).contains("cannot move the drive root"));
        assert!(cache.path().is_dir());
    }

    #[cfg(windows)]
    #[test]
    fn an_empty_destination_that_is_in_use_is_rejected_before_copying() {
        use std::os::windows::fs::OpenOptionsExt;
        const DIRECTORY_OPEN: u32 = 0x0200_0000;
        const SHARE_READ_AND_WRITE: u32 = 1 | 2;

        let root = tempfile::tempdir().unwrap();
        let from = root.path().join("source");
        let to = root.path().join("destination");
        fs::create_dir(&from).unwrap();
        fs::create_dir(&to).unwrap();
        fs::write(from.join("shader.bin"), "shader").unwrap();

        let held = fs::OpenOptions::new()
            .read(true)
            .custom_flags(DIRECTORY_OPEN)
            .share_mode(SHARE_READ_AND_WRITE)
            .open(&to)
            .unwrap();
        let message = move_cache(&from, &to);
        assert!(message.contains("could not prepare"), "{message}");
        assert!(from.join("shader.bin").is_file());
        assert!(is_empty_dir(&to));
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
        drop(held);
    }

    #[test]
    fn a_cache_moves_and_a_home_copies_without_writing_over() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("new"));
        std::fs::create_dir_all(old.join("data/saves")).unwrap();
        std::fs::create_dir_all(old.join("cache/shaders")).unwrap();
        std::fs::create_dir_all(old.join("logs")).unwrap();
        std::fs::write(old.join("darner-settings.txt"), "old").unwrap();
        std::fs::write(old.join("data/saves/1.sav"), "save").unwrap();
        std::fs::write(old.join("cache/shaders/a.bin"), "shader").unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(new.join("darner-settings.txt"), "new").unwrap();
        copy_home(&old, &new).unwrap();
        assert_eq!(std::fs::read_to_string(new.join("darner-settings.txt")).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(new.join("data/saves/1.sav")).unwrap(), "save");
        assert!(!new.join("cache").exists() && !new.join("logs").exists());
        assert!(old.join("data/saves/1.sav").is_file(), "a home is copied, not moved");
        let said = move_cache(&old.join("cache"), &new.join("cache"));
        assert!(said.contains("moved"), "{said}");
        assert_eq!(std::fs::read_to_string(new.join("cache/shaders/a.bin")).unwrap(), "shader");
        assert!(!old.join("cache").exists());
        // A new folder that already holds a cache is used as it is.
        std::fs::create_dir_all(old.join("cache2")).unwrap();
        std::fs::write(old.join("cache2/b.bin"), "b").unwrap();
        let said = move_cache(&old.join("cache2"), &new.join("cache"));
        assert!(said.contains("already holds"), "{said}");
        assert!(old.join("cache2/b.bin").is_file());
    }
}
