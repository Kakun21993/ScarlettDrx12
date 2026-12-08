//! The logs for a report in one zip (`darner zip-logs`, F1's ZIP LOGS FOR A BUG REPORT).
//!
//! A report needs the play log and the crash logs (README, "Reporting a problem?"), and
//! finding three files in three folders is where reports go wrong. Plain logs are also
//! large (tens of MB for a long run) and the issue tracker's storage ran out ("quota
//! exceeded", #98), while deflate at level 9 packs one to about a tenth. So this writes
//! `<home>\reports\darner-logs-<date>-<time>.zip` with whatever of these exists:
//!
//! - the play log: the one this run writes (`DARNER_LOG_FILE`), else the newest
//!   `darner-*.log` in `<home>\logs` (`darner-play-...` from darner.exe,
//!   `darner-nvidia-...` from the script launcher);
//! - per title folder `<data>\<title id>`: `crashes.log`, and the newest
//!   `*.crash.log` in its `temp`.
//!
//! Nothing else: no saves, settings, shaders or game files. A file over [`MOST`] is cut to
//! its last [`TAIL`] bytes (the end holds the crash) and `README.txt` in the zip says so. In
//! the zipped copies the user folder in paths (`%USERPROFILE%`) is written as `%USERPROFILE%`
//! (README.txt says so). That is all: 8.3 short paths (`NAME~1`) and the user name outside a
//! path stay as they are, so look through a log before posting it. The zip's name keeps clear of the words
//! the issue tracker's spam check takes for a tool (`.github/workflows/spam.yml`).

use crate::zip;
use std::io;
use std::path::{Path, PathBuf};

/// The largest log put in the zip whole; a bigger one gets only its last [`TAIL`] bytes.
pub const MOST: u64 = 200 << 20;
/// The cap in the game, where the zip is built in the game's own memory (the log is read
/// whole, then copied again by [`hide_profile`]): a log over this gets its last [`TAIL`] bytes.
pub const MOST_IN_GAME: u64 = 64 << 20;
/// How much of the end of a log over [`MOST`] goes in the zip (the crash is at the end).
pub const TAIL: u64 = 64 << 20;
/// Deflate's strongest level: logs are text, packed once and read once.
const LEVEL: i32 = 9;

/// `%LOCALAPPDATA%\darner`, or the folder `DARNER_HOME` names.
pub fn home() -> Option<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    set("DARNER_HOME").or_else(|| set("LOCALAPPDATA").map(|base| base.join("darner")))
}

/// The log this run writes (`DARNER_LOG_FILE`, set by darner.exe's start), if any.
pub fn current_log() -> Option<PathBuf> {
    std::env::var_os("DARNER_LOG_FILE").filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The title folders in `data`: `<data>\<title id>`, the id as eight hex digits.
pub fn titles_in(data: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(data) else { return Vec::new() };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.len() == 8 && name.bytes().all(|b| b.is_ascii_hexdigit()) && e.path().is_dir()
        })
        .map(|e| e.path())
        .collect();
    found.sort();
    found
}

/// The newest file in `dir` whose name `wanted` takes.
fn newest(dir: &Path, wanted: impl Fn(&str) -> bool) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()) && wanted(&e.file_name().to_string_lossy()))
        .filter_map(|e| Some((e.metadata().and_then(|m| m.modified()).ok()?, e.path())))
        .max()
        .map(|(_, path)| path)
}

/// What goes into the zip: `(name in the zip, file)`. `current`: this run's log.
pub fn pick(home: &Path, titles: &[PathBuf], current: Option<&Path>) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    // Only `.log` files, whatever `DARNER_LOG_FILE` names: never a dump, cache or save.
    let play = current
        .filter(|p| p.is_file() && name_of(p).ends_with(".log"))
        .map(Path::to_path_buf)
        .or_else(|| newest(&home.join("logs"), |n| n.starts_with("darner-") && n.ends_with(".log")));
    if let Some(play) = play {
        out.push((name_of(&play), play));
    }
    for title in titles {
        let id = name_of(title);
        let crashes = title.join("crashes.log");
        if crashes.is_file() {
            out.push((format!("{id}/crashes.log"), crashes));
        }
        if let Some(crash) = newest(&title.join("temp"), |n| n.ends_with(".crash.log")) {
            out.push((format!("{id}/temp/{}", name_of(&crash)), crash));
        }
    }
    out
}

fn name_of(path: &Path) -> String {
    path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

/// The zip's file name at the local time `(year, month, day, hour, minute, second)`.
fn zip_name((y, mo, d, h, mi, s): (u16, u16, u16, u16, u16, u16)) -> String {
    format!("darner-logs-{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}.zip")
}

/// What [`hide_profile`] writes for the user's folder in a path, and for the name in `Users\<name>`.
const PROFILE: &[u8] = b"%USERPROFILE%";
const NAME: &[u8] = b"%USERNAME%";

/// `text` with the user's folder `profile` (`C:\Users\<name>`, as `\`, `/` or `\\`, any case)
/// written as `%USERPROFILE%`, and `Users\<name>` without the drive as `Users\%USERNAME%`:
/// the user folder stays out of the paths in a report posted in public (not 8.3 short paths,
/// not the name elsewhere in the text). Only a whole name is taken
/// (`<name>2` is another user's). `None`: nothing to hide.
fn hide_profile(text: &[u8], profile: &str) -> Option<Vec<u8>> {
    let profile = profile.trim_end_matches(['\\', '/']);
    let name = profile.rsplit(['\\', '/']).next().filter(|n| !n.is_empty() && *n != profile)?;
    let mut finds: Vec<(Vec<u8>, &[u8], usize)> = Vec::new();
    for sep in ["\\", "/", "\\\\"] {
        let full = profile.replace(['\\', '/'], sep);
        // (Kept: the `Users\` before the name; the name alone is replaced.)
        let users = format!("Users{sep}{name}");
        finds.push((full.into_bytes(), PROFILE, 0));
        finds.push((users.into_bytes(), NAME, 5 + sep.len()));
    }
    let firsts: Vec<u8> = finds.iter().map(|(f, ..)| f[0].to_ascii_lowercase()).collect();
    let part_of_name = |b: u8| b.is_ascii_alphanumeric() || b"_.-".contains(&b);
    let (mut out, mut from, mut at, mut any) = (Vec::new(), 0, 0, false);
    while at < text.len() {
        let first = text[at].to_ascii_lowercase();
        let hit = firsts.contains(&first).then(|| {
            finds.iter().find(|(find, ..)| {
                text.get(at..at + find.len()).is_some_and(|s| s.eq_ignore_ascii_case(find))
                    && !text.get(at + find.len()).is_some_and(|&b| part_of_name(b))
            })
        });
        match hit.flatten() {
            Some((find, with, keep)) => {
                out.extend_from_slice(&text[from..at + keep]);
                out.extend_from_slice(with);
                at += find.len();
                from = at;
                any = true;
            }
            None => at += 1,
        }
    }
    any.then(|| {
        out.extend_from_slice(&text[from..]);
        out
    })
}

/// Writes `files` (from [`pick`]) into a new zip in `reports`, named `name`, the user's
/// folder `profile` hidden in the copies ([`hide_profile`]; the files on disk stay as they
/// are). A file over `most` bytes goes in as its last `tail` bytes, from the next line on,
/// and `README.txt` says so. The zip and the names of the logs in it.
fn write(files: &[(String, PathBuf)], reports: &Path, name: &str, when: (u16, u16), profile: Option<&str>, most: u64, tail: u64) -> io::Result<(PathBuf, Vec<String>)> {
    if files.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no logs found"));
    }
    let (mut entries, mut notes, mut hidden) = (Vec::new(), String::new(), false);
    for (inside, path) in files {
        let size = std::fs::metadata(path)?.len();
        let mut data = if size > most {
            use std::io::{Read, Seek, SeekFrom};
            let mut file = std::fs::File::open(path)?;
            file.seek(SeekFrom::Start(size.saturating_sub(tail)))?;
            let mut cut = Vec::new();
            file.take(tail).read_to_end(&mut cut)?;
            // Start on a whole line.
            let from = cut.iter().position(|&b| b == b'\n').map_or(0, |i| i + 1);
            cut.drain(..from);
            notes.push_str(&format!("{inside}: {} MB, over the {} MB a report zip takes whole; only its last {} MB is here, from a whole line when it has one\r\n", size >> 20, most >> 20, tail >> 20));
            cut
        } else {
            std::fs::read(path)?
        };
        if let Some(less) = profile.and_then(|p| hide_profile(&data, p)) {
            data = less;
            hidden = true;
        }
        entries.push((inside.clone(), data));
    }
    if hidden {
        notes.push_str("The user folder in paths is written as %USERPROFILE% (and Users\\<name> as Users\\%USERNAME%) in these copies; the logs on the PC are unchanged. Short 8.3 paths (NAME~1) and the user name outside a path are not replaced: look through the logs before you post them.\r\n");
    }
    if !notes.is_empty() {
        entries.push(("README.txt".to_owned(), notes.into_bytes()));
    }
    let written: Vec<String> = entries.iter().map(|(n, _)| n.clone()).filter(|n| n != "README.txt").collect();
    let bytes = zip::write_packed(&entries, when, LEVEL)?;
    std::fs::create_dir_all(reports)?;
    // Written whole under another name first: a zip is never seen half written.
    let part = reports.join(format!("{name}.part"));
    std::fs::write(&part, bytes)?;
    let to = settle(&part, reports, name).inspect_err(|_| drop(std::fs::remove_file(&part)))?;
    Ok((to, written))
}

/// `name` in `dir`, or with `-1`, `-2` ... before its extension: the first
/// that does not exist (two zips made in one second, larpcity 3d1a55a).
fn next_zip_path(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, extension) = name.rsplit_once('.').map_or((name, ""), |(s, e)| (s, e));
    (1u64..)
        .map(|n| dir.join(if extension.is_empty() { format!("{stem}-{n}") } else { format!("{stem}-{n}.{extension}") }))
        .find(|p| !p.exists())
        .expect("a free name")
}

/// Gives the finished `part` its name in `reports` ([`next_zip_path`]) without
/// replacing a zip already there: a hard link fails when the name exists (a zip
/// made at the same moment), and the next free name is tried. Where the folder
/// takes no links, the part is renamed to the name found free.
fn settle(part: &Path, reports: &Path, name: &str) -> io::Result<PathBuf> {
    loop {
        let to = next_zip_path(reports, name);
        match std::fs::hard_link(part, &to) {
            Ok(()) => {
                drop(std::fs::remove_file(part));
                return Ok(to);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                std::fs::rename(part, &to)?;
                return Ok(to);
            }
        }
    }
}

/// Zips the logs for a report into `<home>\reports` (see the module's notes). The zip and
/// what is in it, by name.
pub fn make(home: &Path, titles: &[PathBuf], current: Option<&Path>) -> io::Result<(PathBuf, Vec<String>)> {
    make_capped(home, titles, current, MOST, TAIL)
}

/// [`make`] with the cap `most` and the tail `tail` of a log over it.
pub fn make_capped(home: &Path, titles: &[PathBuf], current: Option<&Path>, most: u64, tail: u64) -> io::Result<(PathBuf, Vec<String>)> {
    let files = pick(home, titles, current);
    let t = crate::save_share::now();
    let name = zip_name((t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond));
    let profile = std::env::var("USERPROFILE").ok();
    write(&files, &home.join("reports"), &name, crate::save_share::dos_now(), profile.as_deref(), most, tail)
}

/// Opens File Explorer on the folder of `zip`, with it picked.
pub fn show(zip: &Path) {
    use std::os::windows::process::CommandExt;
    // Explorer reads `/select,` and the path as one argument, quoted as a whole path.
    if let Err(e) = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", zip.display())).spawn() {
        tracing::warn!(error = %e, zip = %zip.display(), "logs zip: File Explorer did not open");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("darner-log-zip-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn put(path: &Path, text: &[u8], age_s: u64) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(age_s);
        std::fs::File::options().write(true).open(path).unwrap().set_modified(when).unwrap();
    }

    #[test]
    fn a_log_comes_back_whole_from_the_zip_and_packs_small() {
        let dir = folder("round");
        let log: Vec<u8> = (0..20_000).flat_map(|i| format!("2026-12-02T10:00:{:02} INFO darner_gpu::host: frame {i} took 33 ms\n", i % 60).into_bytes()).collect();
        put(&dir.join("logs/darner-play-1.log"), &log, 0);
        let (zip, names) = make(&dir, &[], None).unwrap();
        assert_eq!(names, ["darner-play-1.log"]);
        let bytes = std::fs::read(&zip).unwrap();
        assert!(bytes.len() * 10 < log.len(), "{} of {}", bytes.len(), log.len());
        let back = zip::read(&bytes).unwrap();
        assert_eq!(back, vec![("darner-play-1.log".to_owned(), log)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_newest_play_and_crash_logs_are_picked_and_nothing_else() {
        let dir = folder("newest");
        let title = dir.join("data").join("0123ABCD");
        put(&dir.join("logs/darner-nvidia-old.log"), b"old", 100);
        put(&dir.join("logs/darner-play-new.log"), b"new", 10);
        put(&dir.join("logs/other-newest.log"), b"not a play log", 0);
        put(&title.join("crashes.log"), b"crashes", 50);
        put(&title.join("temp/darner-a.crash.log"), b"older crash", 60);
        put(&title.join("temp/darner-b.crash.log"), b"newer crash", 20);
        put(&title.join("temp/scratch.bin"), b"title's file", 0);
        put(&title.join("saves/slot"), b"a save", 0);
        std::fs::create_dir_all(dir.join("data/not-a-title")).unwrap();
        let titles = titles_in(&dir.join("data"));
        assert_eq!(titles, std::slice::from_ref(&title));
        let names: Vec<String> = pick(&dir, &titles, None).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["darner-play-new.log", "0123ABCD/crashes.log", "0123ABCD/temp/darner-b.crash.log"]);
        // This run's own log wins over a newer one in the folder.
        let current = dir.join("logs/darner-nvidia-old.log");
        assert_eq!(pick(&dir, &titles, Some(&current))[0].0, "darner-nvidia-old.log");
        // A named file that is not a log is never taken, and the zip holds logs alone.
        let not_a_log = title.join("saves/slot");
        assert_eq!(pick(&dir, &titles, Some(&not_a_log))[0].0, "darner-play-new.log");
        let (zip, _) = make(&dir, &titles, Some(&not_a_log)).unwrap();
        let back = zip::read(&std::fs::read(zip).unwrap()).unwrap();
        assert_eq!(back.len(), 3);
        assert!(back.iter().all(|(n, _)| n.ends_with(".log") || n == "README.txt"), "{back:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_log_over_the_cap_comes_as_its_tail_and_no_logs_is_an_error() {
        let dir = folder("cap");
        assert_eq!(make(&dir, &[], None).unwrap_err().kind(), io::ErrorKind::NotFound);
        let log: Vec<u8> = (0..400).flat_map(|i| format!("line {i:04}\n").into_bytes()).collect();
        let big = dir.join("logs/darner-play-big.log");
        put(&big, &log, 0);
        let files = pick(&dir, &[], None);
        let (zip, names) = write(&files, &dir.join("reports"), "t.zip", (0, 0), None, 1000, 100).unwrap();
        assert_eq!(names, ["darner-play-big.log"]);
        let back = zip::read(&std::fs::read(zip).unwrap()).unwrap();
        assert_eq!(back.len(), 2);
        let (name, data) = &back[0];
        assert_eq!(name, "darner-play-big.log");
        // The end of the log, from a whole line, at most the tail.
        assert!(log.ends_with(data) && data.len() <= 100 && data.starts_with(b"line "), "{}", String::from_utf8_lossy(data));
        assert!(data.ends_with(b"line 0399\n"));
        assert_eq!(back[1].0, "README.txt");
        assert!(String::from_utf8_lossy(&back[1].1).starts_with("darner-play-big.log: "));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_in_game_cap_is_lower_than_the_commands() {
        const { assert!(MOST_IN_GAME < MOST && MOST_IN_GAME >= TAIL) };
        let dir = folder("ingame");
        let log: Vec<u8> = (0..400).flat_map(|i| format!("line {i:04}\n").into_bytes()).collect();
        put(&dir.join("logs/darner-play-1.log"), &log, 0);
        let (zip, _) = make_capped(&dir, &[], None, 1000, 100).unwrap();
        let back = zip::read(&std::fs::read(zip).unwrap()).unwrap();
        assert!(back[0].1.len() <= 100 && back[1].0 == "README.txt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_user_folder_and_name_are_hidden_in_the_copies_only() {
        let profile = r"C:\Users\Sam";
        let hidden = |text: &str| hide_profile(text.as_bytes(), profile).map(|v| String::from_utf8(v).unwrap());
        assert_eq!(hidden(r"log C:\Users\Sam\AppData\Local\darner\logs x").as_deref(), Some(r"log %USERPROFILE%\AppData\Local\darner\logs x"));
        assert_eq!(hidden("at c:/users/SAM/game and C:\\\\Users\\\\Sam\\\\x").as_deref(), Some("at %USERPROFILE%/game and %USERPROFILE%\\\\x"));
        assert_eq!(hidden(r"\\?\D:\Users\Sam\x /mnt/c/Users/Sam").as_deref(), Some(r"\\?\D:\Users\%USERNAME%\x /mnt/c/Users/%USERNAME%"));
        // Another user whose name starts the same, and text with no folder in it, are left.
        assert_eq!(hidden(r"C:\Users\Sammy\x Sam said"), None);
        assert_eq!(hide_profile(b"anything", "C:"), None);

        // Every log in the zip, play and crash logs alike; the files on disk stay as they were.
        let dir = folder("profile");
        let title = dir.join("data").join("0123ABCD");
        let text = format!("start {profile}\\darner\\darner.exe\n");
        let logs = [dir.join("logs/darner-play-1.log"), title.join("crashes.log"), title.join("temp/darner-1.crash.log")];
        for log in &logs {
            put(log, text.as_bytes(), 0);
        }
        let files = pick(&dir, std::slice::from_ref(&title), None);
        assert_eq!(files.len(), 3);
        let (zip, _) = write(&files, &dir.join("reports"), "t.zip", (0, 0), Some(profile), MOST, TAIL).unwrap();
        let back = zip::read(&std::fs::read(zip).unwrap()).unwrap();
        assert_eq!(back.len(), 4);
        for (name, data) in &back[..3] {
            assert_eq!(data, b"start %USERPROFILE%\\darner\\darner.exe\n", "{name}");
        }
        assert_eq!(back[3].0, "README.txt");
        assert!(String::from_utf8_lossy(&back[3].1).contains("%USERPROFILE%"));
        for log in &logs {
            assert_eq!(std::fs::read_to_string(log).unwrap(), text);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// After larpcity 3d1a55a (`zip_path_uses_a_suffix_instead_of_replacing_an_existing_archive`,
    /// `unique_writer_skips_names_claimed_before_it_starts`).
    #[test]
    fn a_zip_of_the_same_second_gets_a_suffix_and_the_earlier_one_stays() {
        let dir = folder("same-second");
        let name = "darner-logs-20261207-010203.zip";
        let first = next_zip_path(&dir, name);
        assert_eq!(first.file_name().unwrap(), name);
        std::fs::write(&first, b"keep this archive").unwrap();
        let second = next_zip_path(&dir, name);
        assert_eq!(second.file_name().unwrap(), "darner-logs-20261207-010203-1.zip");
        std::fs::write(&second, b"keep this archive too").unwrap();
        assert_eq!(next_zip_path(&dir, name).file_name().unwrap(), "darner-logs-20261207-010203-2.zip");

        // Through `write`: the two kept as they were, the new one beside them.
        let log = dir.join("logs/darner-play-1.log");
        put(&log, b"a log\n", 0);
        let files = pick(&dir, &[], None);
        let (zip, _) = write(&files, &dir, name, (0, 0), None, MOST, TAIL).unwrap();
        assert_eq!(zip.file_name().unwrap(), "darner-logs-20261207-010203-2.zip");
        assert_eq!(std::fs::read(&first).unwrap(), b"keep this archive");
        assert_eq!(std::fs::read(&second).unwrap(), b"keep this archive too");
        assert!(!dir.join(format!("{name}.part")).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The issue tracker's spam check flags an attached archive whose name has one of
    /// these words (`TOOLISH` in `.github/workflows/spam.yml`).
    #[test]
    fn the_zips_name_has_no_word_the_spam_check_takes_for_a_tool() {
        let toolish = ["fix", "patch", "diag", "check", "tool", "helper", "unlock", "crack", "loader", "setup", "install", "launcher", "repair", "cleaner"];
        let name = zip_name((2026, 12, 2, 23, 59, 58));
        assert_eq!(name, "darner-logs-20261202-235958.zip");
        for word in toolish {
            assert!(!name.to_ascii_lowercase().contains(word), "{name} has {word}");
        }
    }
}
