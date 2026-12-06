//! The converter window's logic, without the window.
//!
//! Everything the window shows is read from one `State`, and every change to it goes
//! through `next(state, event)`: the window turns clicks, typing and the worker's reports
//! into `Event`s and repaints from the result. So the rules (when the button is enabled,
//! what the bars show, when space is short) are tested here without a window.
//!
//! Both bars count bytes, not files: the overall bar the summed `archive_bytes` of the
//! files found, the second one the bytes of the file being handled.

use std::path::PathBuf;

use crate::backend::Totals;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// No scan of the current folders yet (or one is running).
    Start,
    Scanned,
    /// Scanned, and the output volume has less free space than is needed.
    ShortOfSpace,
    Converting,
    Done,
    Failed,
    Cancelled,
}

/// What the scan found, as far as the window shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Found {
    pub files: usize,
    pub total_bytes: u64,
    pub skipped: usize,
}

/// The file being handled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Current {
    /// Counted from 0.
    pub index: usize,
    pub of: usize,
    pub path: PathBuf,
    pub bytes: u64,
    pub done: u64,
    /// Its bytes are already in `State::bytes_finished`.
    pub finished: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub phase: Phase,
    pub input: PathBuf,
    pub output: PathBuf,
    /// The folders were found by themselves (the tool lies in the game's folder).
    pub detected: bool,
    pub found: Option<Found>,
    /// Free bytes on the output volume.
    pub free: u64,
    pub needed: u64,
    /// `needed` is measured by a conversion, not the worst case.
    pub measured: bool,
    pub files_done: usize,
    /// `archive_bytes` of the files finished in this run.
    pub bytes_finished: u64,
    pub in_bytes: u64,
    pub out_bytes: u64,
    pub current: Option<Current>,
    /// Cancel was pressed; the worker has not stopped yet.
    pub cancelling: bool,
    pub status: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The game was found beside the tool.
    Detected { input: PathBuf, output: PathBuf },
    /// The folders were typed or picked; a scan of them follows.
    Folders { input: PathBuf, output: PathBuf },
    Scanned { found: Found, free: u64, needed: u64, measured: bool },
    ScanFailed(String),
    /// The main button while it reads "Convert".
    Convert,
    /// The main button while it reads "Cancel", or the window closed while converting.
    Cancel,
    FileStarted { index: usize, of: usize, path: PathBuf, bytes: u64 },
    FileProgress(u64),
    FileDone { in_bytes: u64, out_bytes: u64 },
    Message(String),
    Finished(Totals),
    Failed(String),
    Cancelled,
}

/// Bars run from 0 to this.
pub const BAR: u32 = 1000;

impl Default for State {
    fn default() -> Self {
        Self {
            phase: Phase::Start,
            input: PathBuf::new(),
            output: PathBuf::new(),
            detected: false,
            found: None,
            free: 0,
            needed: 0,
            measured: false,
            files_done: 0,
            bytes_finished: 0,
            in_bytes: 0,
            out_bytes: 0,
            current: None,
            cancelling: false,
            status: "Choose the game's folder and an output folder.".into(),
        }
    }
}

impl State {
    fn clear_run(&mut self) {
        self.files_done = 0;
        self.bytes_finished = 0;
        self.in_bytes = 0;
        self.out_bytes = 0;
        self.current = None;
        self.cancelling = false;
    }

    /// Whether a conversion may start now.
    pub fn can_convert(&self) -> bool {
        let ready = matches!(self.phase, Phase::Scanned | Phase::Done | Phase::Failed | Phase::Cancelled);
        ready && self.found.as_ref().is_some_and(|f| f.files > 0) && self.needed <= self.free
    }
}

pub fn next(mut s: State, event: Event) -> State {
    match event {
        Event::Detected { input, output } => {
            s.input = input;
            s.output = output;
            s.detected = true;
            s.phase = Phase::Start;
            s.found = None;
            s.clear_run();
            s.status = "Game found beside this tool. Scanning...".into();
        }
        Event::Folders { input, output } => {
            if s.phase == Phase::Converting {
                return s;
            }
            s.input = input;
            s.output = output;
            s.phase = Phase::Start;
            s.found = None;
            s.clear_run();
            s.status = "Scanning...".into();
        }
        Event::Scanned { found, free, needed, measured } => {
            if s.phase == Phase::Converting {
                return s;
            }
            s.free = free;
            s.needed = needed;
            s.measured = measured;
            s.status = match (found.files, found.skipped) {
                (0, _) => "No files to convert in the input folder.".into(),
                (_, 0) => "Ready.".into(),
                (_, n) => format!("Ready. {n} files left out (not convertible)."),
            };
            s.found = Some(found);
            s.phase = if needed > free { Phase::ShortOfSpace } else { Phase::Scanned };
        }
        Event::ScanFailed(why) => {
            if s.phase == Phase::Converting {
                return s;
            }
            s.found = None;
            s.phase = Phase::Failed;
            s.status = format!("Scan failed: {why}");
        }
        Event::Convert => {
            if s.can_convert() {
                s.clear_run();
                s.phase = Phase::Converting;
                s.status = "Converting...".into();
            }
        }
        Event::Cancel => {
            if s.phase == Phase::Converting && !s.cancelling {
                s.cancelling = true;
                s.status = "Cancelling...".into();
            }
        }
        Event::FileStarted { index, of, path, bytes } => {
            if s.phase == Phase::Converting {
                s.current = Some(Current { index, of, path, bytes, done: 0, finished: false });
            }
        }
        Event::FileProgress(done) => {
            if let Some(c) = s.current.as_mut().filter(|c| !c.finished) {
                c.done = done.min(c.bytes);
            }
        }
        Event::FileDone { in_bytes, out_bytes } => {
            if s.phase == Phase::Converting {
                s.files_done += 1;
                s.in_bytes += in_bytes;
                s.out_bytes += out_bytes;
                if let Some(c) = s.current.as_mut().filter(|c| !c.finished) {
                    c.done = c.bytes;
                    c.finished = true;
                    s.bytes_finished += c.bytes;
                }
            }
        }
        Event::Message(text) => {
            if !s.cancelling {
                s.status = text;
            }
        }
        Event::Finished(totals) => {
            s.phase = Phase::Done;
            s.cancelling = false;
            s.in_bytes = totals.in_bytes;
            s.out_bytes = totals.out_bytes;
            s.files_done = totals.files;
            if let Some(f) = &s.found {
                s.bytes_finished = f.total_bytes;
            }
            s.needed = totals.out_bytes;
            s.measured = true;
            s.status = format!("Done: {} files converted.", totals.files);
        }
        Event::Failed(why) => {
            s.phase = Phase::Failed;
            s.cancelling = false;
            s.status = format!("Conversion failed: {why}");
        }
        Event::Cancelled => {
            s.phase = Phase::Cancelled;
            s.cancelling = false;
            s.status = format!("Cancelled after {} files.", s.files_done);
        }
    }
    s
}

/// The main button's label and whether it can be pressed.
pub fn button(s: &State) -> (&'static str, bool) {
    if s.phase == Phase::Converting { ("Cancel", !s.cancelling) } else { ("Convert", s.can_convert()) }
}

/// The folder fields and their Browse buttons can be changed.
pub fn folders_editable(s: &State) -> bool {
    s.phase != Phase::Converting
}

fn permille(done: u64, all: u64) -> u32 {
    if all == 0 { 0 } else { (done.min(all) as u128 * BAR as u128 / all as u128) as u32 }
}

/// The overall bar, 0 to `BAR`, by bytes of the files found.
pub fn overall_bar(s: &State) -> u32 {
    let total = s.found.as_ref().map_or(0, |f| f.total_bytes);
    let current = s.current.as_ref().filter(|c| !c.finished).map_or(0, |c| c.done);
    permille(s.bytes_finished + current, total)
}

/// The bar of the file being handled, 0 to `BAR`, by its bytes.
pub fn file_bar(s: &State) -> u32 {
    match &s.current {
        Some(c) if c.finished || c.bytes == 0 => BAR,
        Some(c) => permille(c.done, c.bytes),
        None => 0,
    }
}

/// A size in binary units: `512 B`, `1.5 KiB`, `12.3 GiB`, `250 GiB`.
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    // One decimal below 100 (rounded there), none above.
    if (value * 10.0).round() < 1000.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

/// `Files found: ...`
pub fn found_line(s: &State) -> String {
    match &s.found {
        None if s.phase == Phase::Start && !s.input.as_os_str().is_empty() => "Files found: scanning...".into(),
        None => "Files found: -".into(),
        Some(f) => {
            let mut line = format!("Files found: {} ({})", f.files, size(f.total_bytes));
            if f.skipped > 0 {
                line += &format!(", {} left out", f.skipped);
            }
            line
        }
    }
}

/// `Converted: ...`, with the ratio of written to read.
pub fn converted_line(s: &State) -> String {
    let all = s.found.as_ref().map_or(0, |f| f.files);
    let mut line = format!(
        "Converted: {} of {} files, {} left; read {}, written {}",
        s.files_done,
        all,
        all.saturating_sub(s.files_done),
        size(s.in_bytes),
        size(s.out_bytes)
    );
    if s.in_bytes > 0 {
        line += &format!(", ratio {:.0} %", s.out_bytes as f64 * 100.0 / s.in_bytes as f64);
    }
    line
}

/// `Space: ...`: needed against free, and whether needed is measured or the worst case.
pub fn space_line(s: &State) -> String {
    if s.found.is_none() {
        return "Space: -".into();
    }
    let kind = if s.measured { "measured" } else { "estimate, worst case" };
    format!("Space: needs {} ({kind}); {} free on the output volume", size(s.needed), size(s.free))
}

/// The warning shown while space is short; empty otherwise.
pub fn warning_line(s: &State) -> String {
    if s.phase == Phase::ShortOfSpace {
        format!(
            "Not enough free space on the output volume: {} more is needed. Free some space or choose another output folder.",
            size(s.needed - s.free)
        )
    } else {
        String::new()
    }
}

/// `File 3 of 77: <path>` while there is a current file.
pub fn current_line(s: &State) -> String {
    match &s.current {
        Some(c) => format!("File {} of {}: {}", c.index + 1, c.of, c.path.display()),
        None => "File: -".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    fn scanned(free: u64, needed: u64) -> State {
        let s = next(
            State::default(),
            Event::Detected { input: PathBuf::from(r"D:\Game.v1"), output: PathBuf::from(r"D:\Game.v1-GDeflate") },
        );
        assert_eq!(s.phase, Phase::Start);
        assert!(s.detected);
        assert!(!button(&s).1, "no conversion before a scan");
        let found = Found { files: 2, total_bytes: 3 * GIB, skipped: 0 };
        next(s, Event::Scanned { found, free, needed, measured: false })
    }

    #[test]
    fn detected_folders_scan_and_enable_the_button() {
        let s = scanned(100 * GIB, 3 * GIB);
        assert_eq!(s.phase, Phase::Scanned);
        assert_eq!(button(&s), ("Convert", true));
        assert!(warning_line(&s).is_empty());
        assert!(space_line(&s).contains("estimate"));
    }

    #[test]
    fn short_of_space_disables_the_button_and_warns() {
        let s = scanned(GIB, 3 * GIB);
        assert_eq!(s.phase, Phase::ShortOfSpace);
        assert_eq!(button(&s), ("Convert", false));
        assert!(warning_line(&s).contains("2.0 GiB more"));
        let s = next(s, Event::Convert);
        assert_eq!(s.phase, Phase::ShortOfSpace, "Convert is ignored while short");
    }

    #[test]
    fn bars_count_bytes_overall_and_within_the_file() {
        let s = next(scanned(100 * GIB, 3 * GIB), Event::Convert);
        assert_eq!(s.phase, Phase::Converting);
        assert_eq!(button(&s), ("Cancel", true));
        assert!(!folders_editable(&s));
        // A 1 GiB file then a 2 GiB one: the first is a third of the bytes.
        let s = next(s, Event::FileStarted { index: 0, of: 2, path: "a.bin".into(), bytes: GIB });
        let s = next(s, Event::FileProgress(GIB / 2));
        assert_eq!(file_bar(&s), 500);
        assert_eq!(overall_bar(&s), 166);
        let s = next(s, Event::FileDone { in_bytes: GIB, out_bytes: GIB / 2 });
        assert_eq!(file_bar(&s), BAR);
        assert_eq!(overall_bar(&s), 333);
        assert_eq!(s.files_done, 1);
        let s = next(s, Event::FileStarted { index: 1, of: 2, path: "b.bin".into(), bytes: 2 * GIB });
        assert_eq!(file_bar(&s), 0);
        assert_eq!(overall_bar(&s), 333);
        let s = next(s, Event::FileProgress(GIB));
        assert_eq!(file_bar(&s), 500);
        assert_eq!(overall_bar(&s), 666);
        assert!(current_line(&s).starts_with("File 2 of 2"));
        assert!(converted_line(&s).contains("1 of 2 files, 1 left"));
        assert!(converted_line(&s).contains("ratio 50 %"));
    }

    #[test]
    fn cancel_waits_for_the_worker_then_allows_a_new_run() {
        let s = next(scanned(100 * GIB, 3 * GIB), Event::Convert);
        let s = next(s, Event::Cancel);
        assert_eq!(s.phase, Phase::Converting);
        assert_eq!(button(&s), ("Cancel", false));
        let s = next(s, Event::Message("late line".into()));
        assert_eq!(s.status, "Cancelling...");
        let s = next(s, Event::Cancelled);
        assert_eq!(s.phase, Phase::Cancelled);
        assert_eq!(button(&s), ("Convert", true));
        assert!(folders_editable(&s));
    }

    #[test]
    fn done_fills_the_bar_and_makes_the_space_measured() {
        let s = next(scanned(100 * GIB, 3 * GIB), Event::Convert);
        let s = next(s, Event::FileStarted { index: 0, of: 2, path: "a.bin".into(), bytes: GIB });
        let s = next(s, Event::Finished(Totals { in_bytes: 3 * GIB, out_bytes: 2 * GIB, files: 2 }));
        assert_eq!(s.phase, Phase::Done);
        assert_eq!(overall_bar(&s), BAR);
        assert_eq!((s.needed, s.measured), (2 * GIB, true));
        assert!(space_line(&s).contains("measured"));
        assert_eq!(button(&s), ("Convert", true));
    }

    #[test]
    fn changed_folders_clear_the_scan_but_not_while_converting() {
        let s = scanned(100 * GIB, 3 * GIB);
        let s = next(s, Event::Folders { input: "x".into(), output: "y".into() });
        assert_eq!((s.phase, s.found.is_none()), (Phase::Start, true));
        let s = next(scanned(100 * GIB, 3 * GIB), Event::Convert);
        let s = next(s, Event::Folders { input: "x".into(), output: "y".into() });
        assert_eq!(s.phase, Phase::Converting);
    }

    #[test]
    fn sizes_in_binary_units() {
        assert_eq!(size(0), "0 B");
        assert_eq!(size(1023), "1023 B");
        assert_eq!(size(1536), "1.5 KiB");
        assert_eq!(size(12 * GIB + 3 * GIB / 10), "12.3 GiB");
        assert_eq!(size(250 * GIB), "250 GiB");
        assert_eq!(size(1023 * 1024 * 1024), "1023 MiB");
        assert_eq!(size(2 * 1024 * GIB), "2.0 TiB");
    }
}
