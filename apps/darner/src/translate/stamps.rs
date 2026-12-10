//! `DARNER_PRECOMPILE_SKIP_DONE=1`: the title files `darner shaders` and `darner preload`
//! finished are written down, so a restarted run does not read them again.
//!
//! One text file per key in the shader cache's folder (`shaders/precompiled-<16 hex of the
//! key>.txt`), so clearing the shader cache clears them too, and runs under different keys
//! (switches, translator, GPU) never touch each other's list. The first line holds the whole
//! key and the cache's generation (`darner-precompiled 2 <key> <generation>`; the generation
//! changes whenever a prune removed entries, so a list made before it vouches for nothing).
//! A list with another first line is not read, and is replaced when this run writes. Then one
//! line per finished file: its size, its modification time in nanoseconds, its path. A file
//! that changed on disk, or one the run did not finish cleanly, is not in the list and is
//! read again. A line is appended as soon as its file is done, so a stopped run keeps what it
//! finished. The list is never truncated in place: a new one is created with `create_new` or
//! written beside and renamed over, so a process appending to the old one loses at most a
//! line (the file is then read again), never gains a wrong one. A torn line is dropped.

use std::collections::HashSet;
use std::fs::{Metadata, OpenOptions};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The list's name for `key`, in the shader cache's folder.
pub fn file_for(key: &str) -> String {
    format!("precompiled-{}.txt", &key[..key.len().min(16)])
}

/// The first line's tag: bump it when the line format changes.
const HEADER: &str = "darner-precompiled 2";

/// Whether `DARNER_PRECOMPILE_SKIP_DONE` skips unchanged archive files
/// (enabled by default; `DARNER_PRECOMPILE_SKIP_DONE=0` forces a full re-scan).
pub fn asked_for() -> bool {
    std::env::var_os("DARNER_PRECOMPILE_SKIP_DONE").is_none_or(|v| v != "0")
}

/// What identifies a file's contents without reading them: its size and modification time
/// (nanoseconds since the epoch). `None` when the host does not tell the time: such a file is
/// never skipped.
pub fn identity(meta: &Metadata) -> Option<(u64, u128)> {
    let nanos = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
    (nanos != 0).then_some((meta.len(), nanos))
}

pub struct Stamps {
    path: PathBuf,
    header: String,
    done: HashSet<(String, u64, u128)>,
}

impl Stamps {
    /// The list for `key` in `dir`, under cache generation `generation`; empty when there is
    /// none or it was made under another generation.
    pub fn open(dir: &Path, key: &str, generation: &str) -> Self {
        let path = dir.join(file_for(key));
        let header = format!("{HEADER} {key} {generation}");
        let mut done = HashSet::new();
        if let Ok(text) = std::fs::read_to_string(&path) {
            let mut lines = text.lines();
            if lines.next() == Some(header.as_str()) {
                done.extend(lines.filter_map(parse_line));
            }
        }
        Self { path, header, done }
    }

    /// Whether `file`, of this size and modification time, was finished before.
    pub fn is_done(&self, file: &Path, len: u64, nanos: u128) -> bool {
        self.done.contains(&(file_name(file), len, nanos))
    }

    /// Writes down that `file` is finished. A write that fails is not an error: the file is
    /// read again next time.
    pub fn record(&mut self, file: &Path, len: u64, nanos: u128) {
        let name = file_name(file);
        if self.done.contains(&(name.clone(), len, nanos)) {
            return;
        }
        if self.append(&format!("{len} {nanos} {name}\n")).is_ok() {
            self.done.insert((name, len, nanos));
        }
    }

    /// Opens the list once and checks its header through that same handle (read each time:
    /// another process may have replaced the list since). `None` when it is missing or not
    /// ours. A handle belongs to the file it opened, not to the name: if a newer generation
    /// renames its list over the name after this check, our line still goes to the old file
    /// (on NTFS, std's rename either fails on the open file or unlinks it while our handle
    /// stays on it; see `MoveFileEx` / `FILE_RENAME_INFO` in the Win32 docs), never into the new list.
    fn open_ours(&self) -> Option<std::fs::File> {
        let mut file = OpenOptions::new().read(true).append(true).open(&self.path).ok()?;
        let mut first = String::new();
        std::io::BufReader::new(&mut file).read_line(&mut first).ok()?;
        (first.trim_end() == self.header).then_some(file)
    }

    fn append(&self, line: &str) -> std::io::Result<()> {
        self.append_with(line, || {})
    }

    /// `between` runs after the header check and before the write (a seam for the tests).
    fn append_with(&self, line: &str, between: impl FnOnce()) -> std::io::Result<()> {
        if let Some(mut file) = self.open_ours() {
            between();
            // One write per line: a concurrent writer's lines do not interleave inside ours.
            return file.write_all(line.as_bytes());
        }
        // Missing, or of another generation: the header and the first line in one write.
        let first = format!("{}\n{line}", self.header);
        match OpenOptions::new().write(true).create_new(true).open(&self.path) {
            Ok(mut list) => list.write_all(first.as_bytes()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // Never truncated in place: written beside and renamed over.
                static COUNTER: AtomicU64 = AtomicU64::new(0);
                let n = COUNTER.fetch_add(1, Ordering::Relaxed);
                let tmp = self.path.with_extension(format!("tmp-{}-{n}", std::process::id()));
                let written = std::fs::write(&tmp, first).and_then(|()| std::fs::rename(&tmp, &self.path));
                if written.is_err() {
                    let _ = std::fs::remove_file(&tmp);
                }
                written
            }
            Err(e) => Err(e),
        }
    }
}

/// How a path is kept: the whole path, as text. (Case folded: Windows paths are.)
fn file_name(file: &Path) -> String {
    file.to_string_lossy().to_lowercase()
}

fn parse_line(line: &str) -> Option<(String, u64, u128)> {
    let mut parts = line.splitn(3, ' ');
    let len = parts.next()?.parse().ok()?;
    let nanos = parts.next()?.parse().ok()?;
    let name = parts.next()?;
    (!name.is_empty()).then(|| (name.to_owned(), len, nanos))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines_of(dir: &Path, key: &str) -> Vec<String> {
        std::fs::read_to_string(dir.join(file_for(key))).unwrap().lines().map(str::to_owned).collect()
    }

    #[test]
    fn a_finished_file_is_skipped_by_the_next_run() {
        let dir = tempfile::tempdir().unwrap();
        let file = Path::new("C:\\Title\\a.pack");
        let mut first = Stamps::open(dir.path(), "key-1", "0");
        assert!(!first.is_done(file, 10, 5));
        first.record(file, 10, 5);
        assert!(first.is_done(file, 10, 5));
        let second = Stamps::open(dir.path(), "key-1", "0");
        assert!(second.is_done(file, 10, 5));
        // Windows paths are not case-sensitive.
        assert!(second.is_done(Path::new("c:\\title\\A.PACK"), 10, 5));
    }

    #[test]
    fn a_changed_file_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let file = Path::new("a.pack");
        let mut stamps = Stamps::open(dir.path(), "k", "0");
        stamps.record(file, 10, 5);
        let stamps = Stamps::open(dir.path(), "k", "0");
        assert!(!stamps.is_done(file, 11, 5), "another size");
        assert!(!stamps.is_done(file, 10, 6), "another time");
        assert!(!stamps.is_done(Path::new("b.pack"), 10, 5), "another file");
    }

    #[test]
    fn two_keys_in_one_folder_keep_their_own_lists() {
        let dir = tempfile::tempdir().unwrap();
        let mut one = Stamps::open(dir.path(), "translator-1", "0");
        let mut two = Stamps::open(dir.path(), "translator-2", "0");
        one.record(Path::new("a.pack"), 10, 5);
        two.record(Path::new("b.pack"), 1, 1);
        one.record(Path::new("c.pack"), 2, 2);
        let one = Stamps::open(dir.path(), "translator-1", "0");
        let two = Stamps::open(dir.path(), "translator-2", "0");
        assert!(one.is_done(Path::new("a.pack"), 10, 5) && one.is_done(Path::new("c.pack"), 2, 2));
        assert!(!one.is_done(Path::new("b.pack"), 1, 1));
        assert!(two.is_done(Path::new("b.pack"), 1, 1));
        assert!(!two.is_done(Path::new("a.pack"), 10, 5));
        assert_ne!(file_for("translator-1"), file_for("translator-2"));
        // Keys that share their first 16 characters share a file; the header tells them apart.
        let long_a = "0123456789abcdefA";
        let long_b = "0123456789abcdefB";
        assert_eq!(file_for(long_a), file_for(long_b));
        let mut a = Stamps::open(dir.path(), long_a, "0");
        a.record(Path::new("x.pack"), 1, 1);
        assert!(!Stamps::open(dir.path(), long_b, "0").is_done(Path::new("x.pack"), 1, 1));
    }

    #[test]
    fn a_new_generation_voids_the_list() {
        let dir = tempfile::tempdir().unwrap();
        let file = Path::new("a.pack");
        let mut old = Stamps::open(dir.path(), "k", "100");
        old.record(file, 10, 5);
        assert!(Stamps::open(dir.path(), "k", "100").is_done(file, 10, 5));
        let mut new = Stamps::open(dir.path(), "k", "200");
        assert!(!new.is_done(file, 10, 5), "a prune came after the list");
        // The first write of the new generation replaces the old list.
        new.record(Path::new("b.pack"), 1, 1);
        let again = Stamps::open(dir.path(), "k", "200");
        assert!(again.is_done(Path::new("b.pack"), 1, 1) && !again.is_done(file, 10, 5));
        assert!(!Stamps::open(dir.path(), "k", "100").is_done(file, 10, 5));
        assert_eq!(lines_of(dir.path(), "k").len(), 2, "header and one line");
        // A writer still on the old generation never adds a line to the new list: at worst
        // it replaces the list with its own, which the new generation then reads as empty.
        old.record(Path::new("c.pack"), 3, 3);
        assert!(!Stamps::open(dir.path(), "k", "200").is_done(Path::new("c.pack"), 3, 3));
    }

    #[test]
    fn a_generation_change_between_the_check_and_the_append_adds_no_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut old = Stamps::open(dir.path(), "k", "1");
        old.record(Path::new("a.pack"), 1, 1);
        let list = dir.path().join(file_for("k"));
        let fresh = format!("{HEADER} k 2\n");
        // A newer generation renames its list over ours right after our header check.
        old.append_with("9 9 late.pack\n", || {
            let tmp = dir.path().join("fresh.tmp");
            std::fs::write(&tmp, &fresh).unwrap();
            let _ = std::fs::rename(&tmp, &list);
        })
        .unwrap();
        let text = std::fs::read_to_string(&list).unwrap();
        if text.starts_with(&fresh) {
            assert_eq!(text, fresh, "the old writer's line landed in the new list");
        }
        assert!(!Stamps::open(dir.path(), "k", "2").is_done(Path::new("late.pack"), 9, 9));
    }

    #[test]
    fn concurrent_preloads_of_two_keys() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|s| {
            for key in ["key-a", "key-b"] {
                for worker in 0..2 {
                    let dir = dir.path();
                    s.spawn(move || {
                        let mut stamps = Stamps::open(dir, key, "0");
                        for n in 0..500 {
                            stamps.record(Path::new(&format!("{key}-{worker}-{n}.pack")), n, 7);
                        }
                    });
                }
            }
        });
        for (key, other) in [("key-a", "key-b"), ("key-b", "key-a")] {
            let text = lines_of(dir.path(), key);
            assert!(text[0].starts_with(HEADER) && text[0].contains(key));
            let stamps = Stamps::open(dir.path(), key, "0");
            let mine = stamps.done.len();
            // Two writers of one key may lose a line when the list is made, never a wrong one.
            assert!(mine >= 950, "{key}: {mine} of 1000 kept");
            assert!(stamps.done.iter().all(|(name, _, _)| name.starts_with(key) && !name.starts_with(other)));
        }
    }

    #[test]
    fn same_key_writers_never_produce_a_wrong_skip() {
        let dir = tempfile::tempdir().unwrap();
        // The list exists under an older generation, so every writer below races to replace it.
        let mut old = Stamps::open(dir.path(), "k", "1");
        for n in 0..300 {
            old.record(Path::new(&format!("old-{n}.pack")), 9, 9);
        }
        std::thread::scope(|s| {
            for worker in 0..4 {
                let dir = dir.path();
                s.spawn(move || {
                    let mut stamps = Stamps::open(dir, "k", "2");
                    for n in 0..300 {
                        stamps.record(Path::new(&format!("new-{worker}-{n}.pack")), n, 3);
                    }
                });
            }
        });
        let now = Stamps::open(dir.path(), "k", "2");
        assert!(!now.done.is_empty());
        for (name, len, nanos) in &now.done {
            // Only what a generation-2 writer recorded, with the numbers it recorded it with.
            assert!(name.starts_with("new-"), "{name} comes from the voided list");
            assert_eq!(*nanos, 3);
            assert_eq!(name.rsplit('-').next().unwrap().trim_end_matches(".pack").parse::<u64>().unwrap(), *len);
        }
        assert!(Stamps::open(dir.path(), "k", "1").done.is_empty());
    }

    #[test]
    fn a_torn_or_foreign_list_is_ignored_line_by_line() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!("{HEADER} k 0\nnot a line\n7 8 kept.pack\n9 x broken\n5 5 \n12");
        std::fs::write(dir.path().join(file_for("k")), text).unwrap();
        let stamps = Stamps::open(dir.path(), "k", "0");
        assert!(stamps.is_done(Path::new("kept.pack"), 7, 8));
        assert_eq!(stamps.done.len(), 1);
        std::fs::write(dir.path().join(file_for("k")), "garbage").unwrap();
        assert!(Stamps::open(dir.path(), "k", "0").done.is_empty());
        // And a record over the garbage replaces it.
        let mut stamps = Stamps::open(dir.path(), "k", "0");
        stamps.record(Path::new("a.pack"), 1, 1);
        assert!(Stamps::open(dir.path(), "k", "0").is_done(Path::new("a.pack"), 1, 1));
    }

    #[test]
    fn identity_is_the_size_and_a_real_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        std::fs::write(&path, b"abc").unwrap();
        let (len, nanos) = identity(&std::fs::metadata(&path).unwrap()).unwrap();
        assert_eq!(len, 3);
        assert!(nanos > 0);
    }
}
