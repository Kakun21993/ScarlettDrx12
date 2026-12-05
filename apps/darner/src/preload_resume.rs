//! `DARNER_PRELOAD_RESUME=1` (off by default): a preload that stopped early (Play now, Quit,
//! a child that failed) leaves a progress record beside the `warmed/<hash>` mark, as
//! `warmed/<hash>.partial`, and the next start reads it: the window opens saying how much was
//! left, or, when the record says everything was done, the mark is written and no window opens.
//!
//! What the record holds is what the preload's own lines said when it stopped (the window reads
//! them: step, count done, count of the step). It is a hint for the window and for the one case
//! that is certain, a preload whose last line (the library saved) was seen; it is not a recount
//! of the pipelines still unmade (that needs every pipeline named, `known::names`). The work
//! itself already goes on from what the stopped preload made (`warm-done.txt`).

use std::path::{Path, PathBuf};

/// Whether the switch is on: only the value `1` (read where it is used, as `DARNER_WARM_SHARED` is).
pub(crate) fn on() -> bool {
    std::env::var_os("DARNER_PRELOAD_RESUME").is_some_and(|v| v == "1")
}

/// Where a preload stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Partial {
    /// 0: before the first count; 1 translating files, 2 building pipelines, 3 storing them.
    pub(crate) step: u8,
    pub(crate) done: u64,
    pub(crate) total: u64,
    /// The preload's last line (everything saved) was seen.
    pub(crate) finished: bool,
}

/// What a start does with the record.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Resume {
    /// Nothing is left: write the mark, open no window.
    Finished,
    /// Work is left: open the window; `left` is how many, of what, when that is known.
    Open(Option<Left>),
}

/// How many of what were left when the preload stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Left {
    pub(crate) count: u64,
    /// Files (step 1) rather than pipelines.
    pub(crate) files: bool,
}

/// The record's file for the mark `mark`: `warmed/<hash>.partial`.
pub(crate) fn path_for(mark: &Path) -> PathBuf {
    let mut name = mark.as_os_str().to_owned();
    name.push(".partial");
    PathBuf::from(name)
}

impl Partial {
    fn text(&self) -> String {
        format!("step={}\ndone={}\ntotal={}\nfinished={}\n", self.step, self.done, self.total, u8::from(self.finished))
    }

    /// `None` for anything that is not a whole record: it then counts for nothing.
    fn parse(text: &str) -> Option<Partial> {
        let (mut step, mut done, mut total, mut finished) = (None, None, None, None);
        for line in text.lines() {
            let (key, value) = line.split_once('=')?;
            match key {
                "step" => step = value.parse::<u8>().ok().filter(|s| *s <= 3),
                "done" => done = value.parse().ok(),
                "total" => total = value.parse().ok(),
                "finished" => finished = match value {
                    "0" => Some(false),
                    "1" => Some(true),
                    _ => None,
                },
                _ => {}
            }
        }
        Some(Partial { step: step?, done: done?, total: total?, finished: finished? })
    }

    /// What a start does: finished, or open the window (with the count when one is known).
    /// Step 1 counts files, step 2 and 3 pipelines; a step that has all of its count done still
    /// has the steps after it, so no count is claimed then.
    pub(crate) fn decide(&self) -> Resume {
        if self.finished {
            return Resume::Finished;
        }
        let count = self.total.saturating_sub(self.done);
        Resume::Open(match self.step {
            0 => None,
            step if count > 0 => Some(Left { count, files: step == 1 }),
            _ => None,
        })
    }
}

/// Writes `partial` beside `mark`: a temporary file renamed over the record, so a start never
/// reads half of one.
pub(crate) fn write(mark: &Path, partial: &Partial) -> std::io::Result<()> {
    let path = path_for(mark);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    std::fs::write(&temp, partial.text())?;
    std::fs::rename(&temp, &path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })
}

/// The record beside `mark`, when there is a whole one.
pub(crate) fn read(mark: &Path) -> Option<Partial> {
    Partial::parse(&std::fs::read_to_string(path_for(mark)).ok()?)
}

/// Removes the record (a completed preload, or one finished from it).
pub(crate) fn clear(mark: &Path) {
    let _ = std::fs::remove_file(path_for(mark));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(step: u8, done: u64, total: u64, finished: bool) -> Partial {
        Partial { step, done, total, finished }
    }

    #[test]
    fn a_record_is_written_and_read_back_beside_the_mark() {
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("warmed").join("0123456789abcdef");
        assert_eq!(read(&mark), None);
        write(&mark, &at(2, 21_000, 84_000, false)).unwrap();
        assert_eq!(path_for(&mark).file_name().unwrap(), "0123456789abcdef.partial");
        assert_eq!(read(&mark), Some(at(2, 21_000, 84_000, false)));
        assert!(!dir.path().join("warmed").join("0123456789abcdef.partial.tmp").exists());
        // Written again, it replaces the older record.
        write(&mark, &at(3, 5, 5, true)).unwrap();
        assert_eq!(read(&mark), Some(at(3, 5, 5, true)));
        clear(&mark);
        assert_eq!(read(&mark), None);
        assert!(!mark.exists(), "the record is not the mark");
    }

    #[test]
    fn half_a_record_or_garbage_counts_for_nothing() {
        assert_eq!(Partial::parse(""), None);
        assert_eq!(Partial::parse("step=2\ndone=1\n"), None);
        assert_eq!(Partial::parse("step=9\ndone=1\ntotal=2\nfinished=0\n"), None);
        assert_eq!(Partial::parse("step=2\ndone=x\ntotal=2\nfinished=0\n"), None);
        assert_eq!(Partial::parse("step=2\ndone=1\ntotal=2\nfinished=maybe\n"), None);
        assert_eq!(Partial::parse("not a record"), None);
        // Keys a later build adds are ignored.
        assert_eq!(Partial::parse("step=1\ndone=1\ntotal=2\nfinished=0\nmore=1\n"), Some(at(1, 1, 2, false)));
    }

    #[test]
    fn the_start_finishes_only_a_record_that_saw_the_end() {
        assert_eq!(at(3, 5595, 5595, true).decide(), Resume::Finished);
        // All counted done is not the end: the next step is still to come.
        assert_eq!(at(2, 84_000, 84_000, false).decide(), Resume::Open(None));
        assert_eq!(at(3, 5595, 5595, false).decide(), Resume::Open(None));
    }

    #[test]
    fn the_window_is_told_how_many_were_left_when_that_is_known() {
        assert_eq!(at(0, 0, 0, false).decide(), Resume::Open(None));
        assert_eq!(at(1, 812, 2410, false).decide(), Resume::Open(Some(Left { count: 1598, files: true })));
        assert_eq!(at(2, 21_000, 84_000, false).decide(), Resume::Open(Some(Left { count: 63_000, files: false })));
        assert_eq!(at(3, 1000, 5595, false).decide(), Resume::Open(Some(Left { count: 4595, files: false })));
        // A count past its total (a recount that grew) is no negative number.
        assert_eq!(at(2, 9, 5, false).decide(), Resume::Open(None));
    }
}
