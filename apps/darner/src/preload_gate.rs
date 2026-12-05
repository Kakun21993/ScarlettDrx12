//! Live controls for a running preload: how much of the PC it may use, and pause.
//!
//! `DARNER_PRELOAD_CONTROLS=1` (off by default; read once). With it off every function
//! here does nothing and no thread is started, so the preload runs as it always did.
//!
//! With it on, the window of `darner play` (`preload_ui`) writes one line at a time to the
//! stdin of `darner preload`: `limit <percent>`, `pause` or `go`. This process reads them
//! on a small thread. Each of the three steps asks [`wait_turn`] before it takes its next
//! piece of work (the next shader, the next chunk of pipelines for a child process, the
//! next pipeline of the library), so:
//!
//! - a limit of `p` percent lets `max(1, ceil(p x threads / 100))` of a step's threads work;
//!   the others park until the limit goes up;
//! - a pause parks all of them;
//! - work that has begun always finishes. A step 2 child process (40 pipelines) runs on
//!   until it is done, and no child is started while parked, so nothing is waiting for a
//!   line from a child and the 180 s silent-child watchdog (`warm::run_child`) has nothing
//!   to time.
//!
//! `DARNER_PRELOAD_LOAD=<percent>` (1 to 100, also only with the controls on) is the
//! limit the preload starts with; the window shows it.
// The window (and so most of the line writing) is Windows only.
#![cfg_attr(not(windows), allow(dead_code))]

use std::io::BufRead;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

/// How long a parked thread sleeps between looks at the state.
const PARKED: Duration = Duration::from_millis(100);

/// One line of the control channel.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Control {
    /// `limit <percent>`: 1 to 100.
    Limit(usize),
    /// `pause`: no new work.
    Pause,
    /// `go`: carry on.
    Go,
}

impl Control {
    /// The line that says it, without the newline.
    pub(crate) fn line(self) -> String {
        match self {
            Control::Limit(p) => format!("limit {p}"),
            Control::Pause => "pause".into(),
            Control::Go => "go".into(),
        }
    }

    /// Reads a line. Anything not understood is `None` (and is ignored by the listener).
    pub(crate) fn parse(line: &str) -> Option<Control> {
        let mut words = line.split_whitespace();
        let command = words.next()?;
        let control = match command {
            "pause" => Control::Pause,
            "go" => Control::Go,
            "limit" => Control::Limit(percent(words.next()?)?),
            _ => return None,
        };
        // No trailing words.
        words.next().is_none().then_some(control)
    }
}

/// A percentage, `50` or `50%`: 1 to 100 (more is held to 100, 0 and anything else is not one).
pub(crate) fn percent(text: &str) -> Option<usize> {
    let n: usize = text.trim().trim_end_matches('%').trim().parse().ok()?;
    (n > 0).then_some(n.min(100))
}

/// The start preset, `DARNER_PRELOAD_LOAD`: 100 (no limit) when it is not set or not a percentage.
pub(crate) fn start_percent() -> usize {
    std::env::var("DARNER_PRELOAD_LOAD").ok().and_then(|v| percent(&v)).unwrap_or(100)
}

/// How many of `threads` may work at `percent`: at least one, all at 100.
pub(crate) fn slots(percent: usize, threads: usize) -> usize {
    (percent.clamp(1, 100) * threads).div_ceil(100).max(1)
}

/// The state the controls change.
pub(crate) struct Gate {
    percent: AtomicUsize,
    paused: AtomicBool,
}

impl Gate {
    pub(crate) const fn new() -> Self {
        Gate { percent: AtomicUsize::new(100), paused: AtomicBool::new(false) }
    }

    pub(crate) fn apply(&self, control: Control) {
        match control {
            Control::Limit(p) => self.percent.store(p.clamp(1, 100), Ordering::Relaxed),
            Control::Pause => self.paused.store(true, Ordering::Relaxed),
            Control::Go => self.paused.store(false, Ordering::Relaxed),
        }
    }

    /// Whether thread number `slot` (from 0) of `threads` may not take new work now.
    pub(crate) fn parked(&self, slot: usize, threads: usize) -> bool {
        self.paused.load(Ordering::Relaxed) || slot >= slots(self.percent.load(Ordering::Relaxed), threads)
    }

    /// Returns when thread `slot` of `threads` may take its next piece of work.
    fn wait(&self, slot: usize, threads: usize) {
        while self.parked(slot, threads) {
            std::thread::sleep(PARKED);
        }
    }
}

static GATE: Gate = Gate::new();

/// `DARNER_PRELOAD_CONTROLS=1`, read once.
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_PRELOAD_CONTROLS").is_some_and(|v| v == "1"))
}

/// Called by a worker thread (number `slot` from 0, of `threads` in its step) before it
/// takes its next piece of work. Returns at once when the controls are off.
pub(crate) fn wait_turn(slot: usize, threads: usize) {
    if enabled() {
        GATE.wait(slot, threads);
    }
}

/// Reads the control lines from `input` until it ends; each one understood is applied to `gate`.
fn listen_to(gate: &Gate, input: impl BufRead) {
    for line in input.lines().map_while(Result::ok) {
        if let Some(control) = Control::parse(&line) {
            gate.apply(control);
        }
    }
    // The end of the input (the window went away without a word): carry on as it was.
}

/// `darner preload` calls it first: sets the start preset and starts reading stdin, when
/// the controls are on.
pub(crate) fn start() {
    if !enabled() {
        return;
    }
    GATE.apply(Control::Limit(start_percent()));
    let spawned = std::thread::Builder::new().name("darner-preload-controls".into()).spawn(|| {
        listen_to(&GATE, std::io::stdin().lock());
    });
    if let Err(e) = spawned {
        println!("(The preload's controls could not start: {e}. It runs without them.)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_read_and_written_back() {
        assert_eq!(Control::parse("limit 50"), Some(Control::Limit(50)));
        assert_eq!(Control::parse("  limit 10% \r\n"), Some(Control::Limit(10)));
        assert_eq!(Control::parse("limit 500"), Some(Control::Limit(100)));
        assert_eq!(Control::parse("pause"), Some(Control::Pause));
        assert_eq!(Control::parse("go"), Some(Control::Go));
        for bad in ["", "limit", "limit 0", "limit x", "limit 5 6", "pause now", "stop", "LIMIT 5"] {
            assert_eq!(Control::parse(bad), None, "{bad:?}");
        }
        for c in [Control::Limit(80), Control::Pause, Control::Go] {
            assert_eq!(Control::parse(&c.line()), Some(c));
        }
    }

    #[test]
    fn a_percentage_becomes_threads_and_one_always_works() {
        assert_eq!(slots(100, 14), 14);
        assert_eq!(slots(80, 14), 12);
        assert_eq!(slots(50, 14), 7);
        assert_eq!(slots(10, 14), 2);
        assert_eq!(slots(10, 4), 1);
        assert_eq!(slots(1, 32), 1);
        assert_eq!(slots(10, 0), 1);
        assert_eq!(slots(0, 8), 1);
        assert_eq!(slots(200, 8), 8);
    }

    #[test]
    fn the_limit_parks_the_higher_threads_and_pause_parks_all() {
        let gate = Gate::new();
        assert!((0..8).all(|s| !gate.parked(s, 8)));
        gate.apply(Control::Limit(50));
        let working: Vec<usize> = (0..8).filter(|&s| !gate.parked(s, 8)).collect();
        assert_eq!(working, [0, 1, 2, 3]);
        // The same percentage on a step with fewer threads.
        assert_eq!((0..3).filter(|&s| !gate.parked(s, 3)).count(), 2);
        gate.apply(Control::Pause);
        assert!((0..8).all(|s| gate.parked(s, 8)));
        gate.apply(Control::Go);
        assert_eq!((0..8).filter(|&s| !gate.parked(s, 8)).count(), 4);
        gate.apply(Control::Limit(100));
        assert!((0..8).all(|s| !gate.parked(s, 8)));
    }

    #[test]
    fn a_parked_thread_goes_on_when_the_limit_is_raised() {
        use std::sync::Arc;
        let gate = Arc::new(Gate::new());
        gate.apply(Control::Pause);
        let (done, waiter) = (Arc::new(AtomicBool::new(false)), Arc::clone(&gate));
        let flag = Arc::clone(&done);
        let t = std::thread::spawn(move || {
            waiter.wait(0, 4);
            flag.store(true, Ordering::SeqCst);
        });
        std::thread::sleep(Duration::from_millis(250));
        assert!(!done.load(Ordering::SeqCst), "it worked through a pause");
        gate.apply(Control::Go);
        t.join().unwrap();
        assert!(done.load(Ordering::SeqCst));
    }

    #[test]
    fn the_listener_applies_what_it_understands_and_ignores_the_rest() {
        let gate = Gate::new();
        listen_to(&gate, &b"limit 10\nnonsense\npause\n\nlimit 80\ngo\n"[..]);
        assert!(!gate.parked(0, 4));
        assert!(!gate.parked(3, 4), "80 % of 4 is 4 slots");
        assert_eq!(gate.percent.load(Ordering::Relaxed), 80);
        // Ending in a pause stays paused: the end of the input changes nothing.
        listen_to(&gate, &b"pause\n"[..]);
        assert!(gate.parked(0, 4));
        listen_to(&gate, &b""[..]);
        assert!(gate.parked(0, 4));
    }

    #[test]
    fn the_controls_are_off_unless_asked_for() {
        // The test environment does not set the switch; nothing waits.
        if std::env::var_os("DARNER_PRELOAD_CONTROLS").is_none() {
            assert!(!enabled());
            wait_turn(5, 1);
        }
    }
}
