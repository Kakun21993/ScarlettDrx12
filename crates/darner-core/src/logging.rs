//! One tracing setup for every binary.
//!
//! Filter with `DARNER_LOG` (falls back to `RUST_LOG`), e.g.
//! `DARNER_LOG=darner_loader=trace,info`. Debug and trace output exist
//! only in builds with the `diagnostics` feature; a plain release build
//! logs info and above whatever the filter asks for.
//!
//! `DARNER_LOG_FILE=<path>`: every line is added to that file too, without
//! colours (`darner play` names one for each start).
//!
//! Lines are written by a thread of their own: the thread that logs only
//! hands its formatted line over. Written where they were logged, every line
//! was a write to the console's pipe on that thread, which a launcher that
//! reads the pipe line by line (`build-darner.ps1`) held up when it fell
//! behind: the submitting thread and the title's threads stood in a log
//! call, and the frames' statistics, some eighty lines every five seconds,
//! were a hitch of 30-40 ms in every five-second window (RTX 5060 Laptop,
//! Ryzen 7 H 260). A line that finds the queue full is dropped and counted,
//! never waited for. `DARNER_LOG_SYNC=1`: written where they are logged,
//! as before.
//!
//! `DARNER_PORTED_LOG_DEFAULT=1` (the port source's default, off by default): with no
//! `DARNER_LOG`/`RUST_LOG`, the filter is `info` and, in a diagnostics
//! build, `info,darner=debug` (the layer's own debug lines), instead of the
//! level the binary passes to [`init`].
//!
//! # Levels
//!
//! - `error`: something failed and has consequences the layer cannot
//!   cover (the device is removed, a call with no fallback fails).
//! - `warn`: something went wrong or is not supported and the layer fell
//!   back in a way that may show (a feature refused, a file missing, a view
//!   left null). Once per kind, with a count if it repeats; never for an
//!   expected event.
//! - `info`, what a release build shows: what is running (build, console,
//!   title, device, the settings and switches in effect, the upscaler),
//!   milestones (the world is running, the title exited), and the periodic
//!   frame line with the presents' timing.
//! - `debug`, what a diagnostics build shows: the periodic reports of
//!   counters, once-per-kind notes, the debugging switches' states, and
//!   events that come at most a few hundred times a run.
//! - `trace`: one line per object, call or frame beyond that; shown only
//!   when `DARNER_LOG` asks for it.
//!
//! # Form
//!
//! - A message starts with its subject and a colon (`copy queue: ...`,
//!   `pipelines: ...`): the thing it is about, in plain words, not the
//!   module, which the target already names.
//! - Then what happened, in plain words. A report says what it counts and
//!   over what (`per frame`, `since the last line`).
//! - Every number has a label and a unit (`sent 12.3 MB/frame`,
//!   `waited 0.4 ms`); identifiers are fields (`hash=...`).
//! - No history and no commentary in log lines: that is for comments.
//! - A count that shows a wrong premise when it is not 0 says `expected 0`.
//! - A long report continues on lines indented two spaces; no line much
//!   past 200 characters.

use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The most verbose level this build can log.
const CAP: LevelFilter = if cfg!(feature = "diagnostics") {
    LevelFilter::TRACE
} else {
    LevelFilter::INFO
};

/// Lines waiting for the writing thread at most.
const QUEUE: usize = 16_384;

/// The port source's filter without `DARNER_LOG` (`DARNER_PORTED_LOG_DEFAULT=1`): info,
/// and in a diagnostics build the debug lines of the layer's own crates
/// (every target starting `darner`).
const PORTED_DEFAULT: &str = if cfg!(feature = "diagnostics") {
    "info,darner=debug"
} else {
    "info"
};

/// Lines handed to the writing thread, lines it has written, and lines dropped
/// because the queue was full since the last time that was said ([`flush`]).
struct Counters {
    queued: AtomicU64,
    written: AtomicU64,
    dropped: AtomicU64,
}

impl Counters {
    const fn new() -> Self {
        Self {
            queued: AtomicU64::new(0),
            written: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    fn flush(&self, most: std::time::Duration) {
        let target = self.queued.load(Ordering::Relaxed);
        let start = std::time::Instant::now();
        while self.written.load(Ordering::Acquire) < target && start.elapsed() < most {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
}

static COUNTERS: Counters = Counters::new();

/// Where a line goes.
#[derive(Clone, Copy)]
enum To {
    Console,
    File,
}

/// A formatted line on its way to the writing thread: sent when the layer is
/// done writing it (dropped).
struct Line {
    to: To,
    bytes: Vec<u8>,
    queue: SyncSender<(To, Vec<u8>)>,
    counters: &'static Counters,
}

impl Write for Line {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for Line {
    fn drop(&mut self) {
        if self.bytes.is_empty() {
            return;
        }
        let bytes = std::mem::take(&mut self.bytes);
        // (Counted before the send: the writing thread may write it at once.)
        self.counters.queued.fetch_add(1, Ordering::Relaxed);
        if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) = self.queue.try_send((self.to, bytes)) {
            self.counters.queued.fetch_sub(1, Ordering::Relaxed);
            self.counters.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Makes a [`Line`] for each event, for one destination.
struct Queued {
    to: To,
    queue: SyncSender<(To, Vec<u8>)>,
    counters: &'static Counters,
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Queued {
    type Writer = Line;
    fn make_writer(&'a self) -> Line {
        Line {
            to: self.to,
            bytes: Vec::with_capacity(256),
            queue: self.queue.clone(),
            counters: self.counters,
        }
    }
}

/// The writing thread: lines in the order they were handed over, to the
/// console and the file; a note of lines dropped, when there were some.
fn write_lines(lines: Receiver<(To, Vec<u8>)>, file: Option<std::fs::File>) {
    write_lines_to(lines, std::io::stderr(), file, &COUNTERS);
}

fn write_lines_to(
    lines: Receiver<(To, Vec<u8>)>,
    mut console: impl Write,
    mut file: Option<impl Write>,
    counters: &Counters,
) {
    while let Ok((to, bytes)) = lines.recv() {
        match to {
            To::Console => {
                let _ = console.write_all(&bytes);
            }
            To::File => {
                if let Some(file) = file.as_mut() {
                    let _ = file.write_all(&bytes);
                }
            }
        }
        counters.written.fetch_add(1, Ordering::Release);
        let dropped = counters.dropped.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            let note = format!("[log] {dropped} lines dropped: the writing thread fell behind\n");
            let _ = console.write_all(note.as_bytes());
            if let Some(file) = file.as_mut() {
                let _ = file.write_all(note.as_bytes());
            }
        }
    }
}

/// Waits, at most `most`, until every line handed to the writing thread
/// before the call is written: for a process about to end itself
/// (`TerminateProcess` on a lost GPU device), whose last lines, the reason
/// among them, were otherwise lost with the thread. Without the writing
/// thread (`DARNER_LOG_SYNC=1`) lines are written as they come: nothing to
/// wait for.
pub fn flush(most: std::time::Duration) {
    COUNTERS.flush(most);
}

fn resolve_filter(darner_log: Option<&str>, rust_log: Option<&str>, default_level: &str) -> EnvFilter {
    darner_log
        .or(rust_log)
        .and_then(|v| EnvFilter::try_new(v).ok())
        .unwrap_or_else(|| EnvFilter::new(default_level))
}

fn sync_enabled(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| v == "1")
}

pub fn init(default_level: &str) {
    let darner_log = std::env::var("DARNER_LOG").ok();
    let rust_log = darner_log.is_none().then(|| std::env::var("RUST_LOG").ok()).flatten();
    let default_level = if sync_enabled(std::env::var_os("DARNER_PORTED_LOG_DEFAULT").as_deref()) {
        PORTED_DEFAULT
    } else {
        default_level
    };
    let filter = resolve_filter(darner_log.as_deref(), rust_log.as_deref(), default_level);
    // (Opened again right after it was made: a virus scanner may hold a new
    // file for a moment, so a refusal is tried again a few times.)
    let open = |path: &std::ffi::OsString| {
        let mut tries = 0;
        loop {
            match std::fs::OpenOptions::new().create(true).append(true).open(path) {
                Ok(file) => return Some(file),
                Err(_) if tries < 20 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(e) => {
                    let _ = writeln!(std::io::stderr().lock(), "DARNER_LOG_FILE: no log file ({e}); this run logs to this window only");
                    return None;
                }
            }
        }
    };
    let file = std::env::var_os("DARNER_LOG_FILE").filter(|path| !path.is_empty()).and_then(|path| open(&path));
    let sync = sync_enabled(std::env::var_os("DARNER_LOG_SYNC").as_deref());
    if !sync {
        let (queue, lines) = std::sync::mpsc::sync_channel::<(To, Vec<u8>)>(QUEUE);
        let has_file = file.is_some();
        let writer_file = file;
        let started = std::thread::Builder::new()
            .name("darner-log".to_owned())
            .spawn(move || write_lines(lines, writer_file))
            .is_ok();
        if started {
            let file_layer = has_file.then(|| {
                tracing_subscriber::fmt::layer()
                    .with_target(true)
                    .with_ansi(false)
                    .with_writer(Queued { to: To::File, queue: queue.clone(), counters: &COUNTERS })
            });
            let _ = tracing_subscriber::registry()
                .with(CAP)
                .with(filter)
                .with(tracing_subscriber::fmt::layer().with_target(true).with_writer(Queued { to: To::Console, queue, counters: &COUNTERS }))
                .with(file_layer)
                .try_init();
            return;
        }
        // No thread for the lines: written where they are logged after all
        // (the file was handed to the thread that did not start).
        let file = std::env::var_os("DARNER_LOG_FILE").filter(|path| !path.is_empty()).and_then(|path| open(&path));
        init_sync(filter, file);
        return;
    }
    init_sync(filter, file);
}

/// Lines written where they are logged (`DARNER_LOG_SYNC=1`), as before.
fn init_sync(filter: EnvFilter, file: Option<std::fs::File>) {
    let file = file.map(|file| {
        tracing_subscriber::fmt::layer()
            .with_target(true)
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
    });
    let _ = tracing_subscriber::registry()
        .with(CAP)
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_target(true).with_writer(std::io::stderr))
        .with(file)
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::time::{Duration, Instant};
    use tracing_subscriber::fmt::MakeWriter;

    #[test]
    fn queued_lines_reach_console_and_file_in_order_and_empty_drops_send_nothing() {
        static C: Counters = Counters::new();
        let (tx, rx) = std::sync::mpsc::sync_channel(8);
        let console_writer = Queued { to: To::Console, queue: tx.clone(), counters: &C };
        let file_writer = Queued { to: To::File, queue: tx, counters: &C };

        drop(console_writer.make_writer());
        assert_eq!(C.queued.load(Ordering::Relaxed), 0);

        writeln!(console_writer.make_writer(), "first").unwrap();
        writeln!(file_writer.make_writer(), "second").unwrap();
        writeln!(console_writer.make_writer(), "third").unwrap();
        drop(console_writer);
        drop(file_writer);

        let mut console = Vec::new();
        let mut file = Vec::new();
        write_lines_to(rx, &mut console, Some(&mut file), &C);

        assert_eq!(console, b"first\nthird\n");
        assert_eq!(file, b"second\n");
        assert_eq!(C.queued.load(Ordering::Relaxed), 3);
        assert_eq!(C.written.load(Ordering::Acquire), 3);
        assert_eq!(C.dropped.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn full_queue_drops_without_blocking_and_reports_the_count_on_both_outputs() {
        static C: Counters = Counters::new();
        let (tx, rx) = std::sync::mpsc::sync_channel(2);
        let writer = Queued { to: To::Console, queue: tx, counters: &C };

        for n in 1..=5 {
            writeln!(writer.make_writer(), "line {n}").unwrap();
        }
        assert_eq!(C.queued.load(Ordering::Relaxed), 2);
        assert_eq!(C.dropped.load(Ordering::Relaxed), 3);

        drop(writer);
        let mut console = Vec::new();
        let mut file = Vec::new();
        write_lines_to(rx, &mut console, Some(&mut file), &C);

        let console_text = String::from_utf8(console).unwrap();
        let file_text = String::from_utf8(file).unwrap();
        assert_eq!(
            console_text,
            "line 1\n[log] 3 lines dropped: the writing thread fell behind\nline 2\n"
        );
        assert_eq!(
            file_text,
            "[log] 3 lines dropped: the writing thread fell behind\n"
        );
        assert_eq!(C.dropped.load(Ordering::Relaxed), 0);
        assert_eq!(C.written.load(Ordering::Acquire), 2);
    }

    #[test]
    fn disconnected_receiver_rolls_back_queued_count_so_flush_does_not_wait() {
        static C: Counters = Counters::new();
        let (tx, rx) = std::sync::mpsc::sync_channel(4);
        drop(rx);
        let writer = Queued { to: To::Console, queue: tx, counters: &C };
        writeln!(writer.make_writer(), "lost").unwrap();

        assert_eq!(C.queued.load(Ordering::Relaxed), 0);
        assert_eq!(C.dropped.load(Ordering::Relaxed), 1);
        // flush waits only while written < queued; with the rollback both are 0, so it returns at once.
        assert_eq!(C.written.load(Ordering::Acquire), C.queued.load(Ordering::Relaxed));
    }

    #[test]
    fn flush_waits_for_pending_lines_and_stops_at_the_timeout() {
        static C: Counters = Counters::new();
        let (tx, rx) = std::sync::mpsc::sync_channel(4);
        let writer = Queued { to: To::Console, queue: tx, counters: &C };
        writeln!(writer.make_writer(), "pending").unwrap();

        let start = Instant::now();
        C.flush(Duration::from_millis(12));
        assert!(start.elapsed() >= Duration::from_millis(10));
        assert_eq!(C.written.load(Ordering::Acquire), 0);

        drop(writer);
        let drainer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            let mut out = Vec::new();
            write_lines_to(rx, &mut out, None::<&mut Vec<u8>>, &C);
            out
        });
        C.flush(Duration::from_secs(2));
        assert_eq!(C.written.load(Ordering::Acquire), 1);
        assert_eq!(drainer.join().unwrap(), b"pending\n");
    }

    #[test]
    fn darner_log_takes_precedence_over_rust_log_and_bad_syntax_uses_default() {
        let chosen = resolve_filter(Some("warn"), Some("error"), "info");
        assert_eq!(chosen.to_string(), "warn");

        let fallback = resolve_filter(None, Some("error"), "info");
        assert_eq!(fallback.to_string(), "error");

        let invalid = resolve_filter(Some("=["), Some("error"), "info");
        assert_eq!(invalid.to_string(), "info");
    }

    #[test]
    fn sync_mode_is_on_only_for_one() {
        assert!(sync_enabled(Some(OsStr::new("1"))));
        for off in [None, Some(OsStr::new("")), Some(OsStr::new("0")), Some(OsStr::new("true"))] {
            assert!(!sync_enabled(off), "{off:?}");
        }
    }
}
