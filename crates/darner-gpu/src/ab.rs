//! Diagnostics: switches that change while the title runs, so that one run
//! measures both sides in the same scene. `DARNER_AB=<seconds>,<switch>[,<switch>..]`:
//! every so many seconds, at a present, the next phase begins; switch number
//! n is on in the phases whose number has bit n, so that all combinations
//! come one after another, again and again. A switch named here does not go
//! by its own variable any more.
//!
//! A switch with values is named `NAME=a|b`: `a` in the phases with its bit
//! off, `b` in the others (`DARNER_CLOSE_LEAN=notes|2`; a value that is a list
//! takes `+` between its parts, as `,` ends the entry). Read through
//! `crate::valued!`; named plainly, such a switch is `0` off and `1` on.
//! `toggled!` and `asked_for!` go by the bit alone.
//!
//! Each phase is reported at its end, the frames of its first second left out
//! ([`phase_line`]): the frames' mean, median, 99th percentile and those over
//! 40 ms; the card's time in the title's lists (card meter); the submitting
//! thread's time in its submissions (`crate::host::submitting_ns`, what the
//! frame-rate line's "in its submissions" sums); the list threads' time on a
//! processor (`crate::list::thin::cpu_us`), a frame and per draw or dispatch;
//! draws a frame. The card meter reads a list's timestamps a second after it
//! was recorded, and keeps the title's Present count of its recording: the
//! card's time is the time of the lists recorded in the phase's counted
//! frames (a list counts to the frame after the Present count it was recorded
//! at; lists translated behind the title may land a frame late, at the edges
//! of a phase only), and a phase's line waits until the meter has read past
//! its last frame (at most [`CARD_WAIT`]). After every full cycle of phases,
//! and at the run's end, one line per switch compares the means of the
//! phases where it was on with those where it was off, with the difference
//! cycle by cycle beside it, so a reader sees whether it exceeds the noise
//! ([`switch_lines`]). The frame CSV's `ab_phase` column ([`phase_of`]) names
//! each row's phase.
//!
//! Cost with the feature built in and `DARNER_AB` unset: a switch read through
//! the macros is one `OnceLock` load and a branch, as without the feature (the
//! answer is cached as a plain value); a present asks one `OnceLock` more.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// A switch `DARNER_AB` names, and for one with values (`NAME=a|b`) the value
/// of the phases with its bit off and of those with it on.
#[derive(Debug, PartialEq)]
struct Entry {
    name: String,
    values: Option<(String, String)>,
}

impl Entry {
    /// `NAME=on`, `NAME=off`, or `NAME=<value>` as it is with its bit `on`.
    fn label(&self, on: bool) -> String {
        match &self.values {
            Some((off, on_value)) => format!("{}={}", self.name, if on { on_value } else { off }),
            None => format!("{}={}", self.name, if on { "on" } else { "off" }),
        }
    }
}

struct Asked {
    seconds: f64,
    switches: Vec<Entry>,
}

fn parse(text: &str) -> Option<Asked> {
    let mut parts = text.split(',').map(str::trim);
    let seconds = parts.next()?.parse::<f64>().ok().filter(|s| *s > 1.0)?;
    let mut switches = Vec::new();
    for part in parts.filter(|s| !s.is_empty()) {
        let entry = match part.split_once('=') {
            Some((name, values)) => {
                let (off, on) = values.split_once('|')?;
                Entry { name: name.trim().to_string(), values: Some((off.trim().to_string(), on.trim().to_string())) }
            }
            None => Entry { name: part.to_string(), values: None },
        };
        if entry.name.is_empty() {
            return None;
        }
        switches.push(entry);
    }
    (!switches.is_empty() && switches.len() <= 8).then_some(Asked { seconds, switches })
}

fn asked() -> Option<&'static Asked> {
    static ASKED: OnceLock<Option<Asked>> = OnceLock::new();
    ASKED
        .get_or_init(|| {
            let text = std::env::var("DARNER_AB").ok()?;
            let asked = parse(&text);
            match &asked {
                Some(a) => {
                    let named: Vec<String> = a
                        .switches
                        .iter()
                        .enumerate()
                        .map(|(n, e)| format!("bit {n} {} against {}", e.label(true), e.label(false)))
                        .collect();
                    tracing::info!("DARNER_AB: phases of {} s; {}", a.seconds, named.join(", "));
                }
                None => tracing::warn!(
                    value = text,
                    "DARNER_AB is <seconds over 1>,<switch>[,<switch>..] (up to 8; a switch with values as NAME=a|b): not used"
                ),
            }
            asked
        })
        .as_ref()
}

/// Whether `DARNER_AB` is in use.
pub(crate) fn active() -> bool {
    asked().is_some()
}

/// The switches that are on now, a bit each.
static BITS: AtomicU32 = AtomicU32::new(0);

/// Whether `switch` is on now, if it is one of those that change.
pub(crate) fn pick(switch: &str) -> Option<bool> {
    bit(switch).map(on)
}

/// The number of `switch` among those that change.
pub fn bit(switch: &str) -> Option<u32> {
    Some(asked()?.switches.iter().position(|s| s.name == switch)? as u32)
}

/// The number of `switch` among those that change, if it is named plainly
/// (without values).
pub fn plain(switch: &str) -> Option<u32> {
    let asked = asked()?;
    let n = asked.switches.iter().position(|s| s.name == switch)?;
    asked.switches[n].values.is_none().then_some(n as u32)
}

/// For a switch with values (`crate::valued!`): its value with its bit off,
/// with it on, and the bit; `0` and `1` if it is named plainly.
pub fn values(switch: &str) -> Option<(&'static str, &'static str, u32)> {
    let asked = asked()?;
    let n = asked.switches.iter().position(|s| s.name == switch)?;
    Some(match &asked.switches[n].values {
        Some((off, on)) => (off.as_str(), on.as_str(), n as u32),
        None => ("0", "1", n as u32),
    })
}

/// Whether the switch of that number is on now.
pub fn on(bit: u32) -> bool {
    BITS.load(Relaxed) >> bit & 1 != 0
}

/// How long a finished phase's line waits for the card meter to read its
/// frames' lists.
const CARD_WAIT: Duration = Duration::from_secs(4);

/// The run's totals a phase's figures are differences of.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Totals {
    draws: u64,
    dispatches: u64,
    /// Nanoseconds of the submitting thread in its submissions.
    submit_ns: u64,
    /// Microseconds the list threads ran on a processor translating.
    list_us: u64,
}

impl Totals {
    fn now() -> Totals {
        Totals {
            draws: crate::draw::drawn(),
            dispatches: crate::draw::dispatched(),
            submit_ns: crate::host::submitting_ns(),
            list_us: crate::list::thin::cpu_us(),
        }
    }
}

/// What a phase measured (the frames of its first second left out).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Figures {
    frames: usize,
    mean: f64,
    median: f64,
    p99: f64,
    over_40: usize,
    /// The card's milliseconds a frame in the title's lists, if the meter read any.
    card: Option<f64>,
    /// The submitting thread's milliseconds a frame in its submissions.
    submit: f64,
    /// The list threads' milliseconds a frame on a processor, and their
    /// microseconds per draw or dispatch.
    list: f64,
    list_us: f64,
    draws: f64,
}

/// The figures the per-switch lines compare, by the name they print.
type Get = fn(&Figures) -> Option<f64>;
const COMPARED: [(&str, Get); 9] = [
    ("frame_mean", |f| Some(f.mean)),
    ("frame_median", |f| Some(f.median)),
    ("frame_p99", |f| Some(f.p99)),
    ("over_40_per_1000", |f| Some(f.over_40 as f64 * 1000.0 / f.frames.max(1) as f64)),
    ("card_ms", |f| f.card),
    ("submit_ms", |f| Some(f.submit)),
    ("list_ms", |f| Some(f.list)),
    ("list_us_a_draw", |f| Some(f.list_us)),
    ("draws", |f| Some(f.draws)),
];

/// The frames' mean, median, 99th percentile (ms) and how many took over 40 ms.
fn frame_summary(frames: &mut [f32]) -> (f64, f64, f64, usize) {
    if frames.is_empty() {
        return (0.0, 0.0, 0.0, 0);
    }
    let mean = frames.iter().map(|&f| f64::from(f)).sum::<f64>() / frames.len() as f64;
    frames.sort_by(f32::total_cmp);
    let at = |share: usize| f64::from(frames[(frames.len() * share / 100).min(frames.len() - 1)]);
    (mean, at(50), at(99), frames.iter().filter(|&&f| f > 40.0).count())
}

/// A phase's figures from its frame times and the run's totals before its
/// first counted frame and at its last; the card's time is added later.
fn figures(frames: &mut [f32], from: Totals, to: Totals) -> Figures {
    let n = frames.len();
    let (mean, median, p99, over_40) = frame_summary(frames);
    let d = |a: u64, b: u64| (b.wrapping_sub(a) as i64).max(0) as f64;
    let per_frame = |x: f64| if n > 0 { x / n as f64 } else { 0.0 };
    let list_us = d(from.list_us, to.list_us);
    let calls = d(from.draws, to.draws) + d(from.dispatches, to.dispatches);
    Figures {
        frames: n,
        mean,
        median,
        p99,
        over_40,
        card: None,
        submit: per_frame(d(from.submit_ns, to.submit_ns) / 1e6),
        list: per_frame(list_us / 1e3),
        list_us: if calls > 0.0 { list_us / calls } else { 0.0 },
        draws: per_frame(d(from.draws, to.draws)),
    }
}

/// A phase's line: its number, its switches as they were, the title's
/// Presents it held, and its figures.
fn phase_line(number: u64, labels: &str, first: u64, end: u64, f: &Figures) -> String {
    let card = f.card.map_or_else(|| "-".to_string(), |ms| format!("{ms:.2}"));
    format!(
        "ab phase {number} ({labels}), presents {first}-{end}: {} frames, frame mean {:.2} ms, median {:.2}, p99 {:.2}, \
         over 40 ms {}; card {card} ms; submit {:.2} ms; list {:.2} ms on a processor, {:.2} us a draw or dispatch; {:.0} draws",
        f.frames, f.mean, f.median, f.p99, f.over_40, f.submit, f.list, f.list_us, f.draws
    )
}

/// A phase reported.
#[derive(Clone, Copy, Debug)]
struct Done {
    number: u64,
    bits: u32,
    figures: Figures,
}

/// The phases where switch `bit` was on, and those where it was off.
fn split(done: &[Done], bit: usize) -> (Vec<&Done>, Vec<&Done>) {
    done.iter().partition(|d| d.bits >> bit & 1 != 0)
}

fn mean(values: impl Iterator<Item = f64>) -> Option<f64> {
    let (sum, n) = values.fold((0.0, 0usize), |(s, n), v| (s + v, n + 1));
    (n > 0).then(|| sum / n as f64)
}

/// One line per switch: each figure's mean over the phases where it was on
/// and where it was off, the difference, and the differences of the full
/// cycles (all `2^switches` phases of a cycle reported) from the least to the
/// most, with their standard deviation.
fn switch_lines(switches: &[Entry], done: &[Done]) -> Vec<String> {
    let cycle = 1u64 << switches.len();
    let mut cycles: std::collections::BTreeMap<u64, Vec<Done>> = Default::default();
    for d in done {
        cycles.entry(d.number / cycle).or_default().push(*d);
    }
    cycles.retain(|_, phases| phases.len() as u64 == cycle);
    let mut lines = Vec::new();
    for (bit, entry) in switches.iter().enumerate() {
        let (ons, offs) = split(done, bit);
        let parts: Vec<String> = COMPARED
            .iter()
            .map(|&(name, get)| {
                let on = mean(ons.iter().filter_map(|d| get(&d.figures)));
                let off = mean(offs.iter().filter_map(|d| get(&d.figures)));
                let (Some(on), Some(off)) = (on, off) else {
                    return format!("{name} -");
                };
                let diffs: Vec<f64> = cycles
                    .values()
                    .filter_map(|phases| {
                        let (a, b) = split(phases, bit);
                        Some(mean(a.iter().filter_map(|d| get(&d.figures)))? - mean(b.iter().filter_map(|d| get(&d.figures)))?)
                    })
                    .collect();
                let spread = match diffs.len() {
                    0 => String::new(),
                    1 => " (one cycle)".to_string(),
                    n => {
                        let m = diffs.iter().sum::<f64>() / n as f64;
                        let sd = (diffs.iter().map(|d| (d - m) * (d - m)).sum::<f64>() / (n - 1) as f64).sqrt();
                        let (lo, hi) = diffs.iter().fold((f64::MAX, f64::MIN), |(lo, hi), &d| (lo.min(d), hi.max(d)));
                        format!(" (cycles {lo:+.2}..{hi:+.2}, sd {sd:.2})")
                    }
                };
                format!("{name} {on:.2} / {off:.2} = {:+.2}{spread}", on - off)
            })
            .collect();
        lines.push(format!(
            "ab switch {} ({} / {}), {} phases on, {} off, {} full cycles: {}",
            entry.name,
            entry.label(true),
            entry.label(false),
            ons.len(),
            offs.len(),
            cycles.len(),
            parts.join("; ")
        ));
    }
    lines
}

/// The card meter's lists by phase: the title's Presents a phase holds, the
/// first one counted, and the microseconds and lists read so far of the
/// lists recorded in its counted frames ([`card_read`]). The last few phases.
struct CardPhase {
    number: u64,
    first: u64,
    counted: u64,
    end: u64,
    us: u64,
    lists: u64,
}

static BOOK: Mutex<VecDeque<CardPhase>> = Mutex::new(VecDeque::new());

fn book<R>(f: impl FnOnce(&mut VecDeque<CardPhase>) -> R) -> R {
    f(&mut BOOK.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Pairs the card meter read (`crate::cardmeter::collect`), of the title's
/// lists: the title's Present count when each was recorded, and its
/// microseconds on the card.
pub(crate) fn card_read(pairs: &[(u64, u64)]) {
    if pairs.is_empty() {
        return;
    }
    book(|phases| {
        for &(recorded, us) in pairs {
            let frame = recorded + 1;
            if let Some(p) = phases.iter_mut().find(|p| p.first <= frame && frame <= p.end && frame >= p.counted) {
                p.us += us;
                p.lists += 1;
            }
        }
    });
}

/// The phase the title's Present `present` was in (the frame CSV's
/// `ab_phase`), while it is one of the last few.
pub(crate) fn phase_of(present: u64) -> Option<u64> {
    asked()?;
    book(|phases| phases.iter().find(|p| p.first <= present && present <= p.end).map(|p| p.number))
}

/// The phase under way.
struct Phase {
    number: u64,
    began: Instant,
    last: Instant,
    frames: Vec<f32>,
    /// The run's totals at the last present, and at the present before the
    /// first counted frame (`None` in the first second).
    last_totals: Totals,
    from: Option<Totals>,
    /// The title's Present the phase began at.
    first: u64,
}

/// A phase over, waiting for the card meter to read its lists.
struct Waiting {
    number: u64,
    bits: u32,
    figures: Figures,
    first: u64,
    end: u64,
    ended: Instant,
}

struct State {
    started: Instant,
    phase: Phase,
    waiting: VecDeque<Waiting>,
    done: Vec<Done>,
    /// `done.len()` when the per-switch lines were last written.
    summed: usize,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// Whether a phase's card time is to be waited for.
fn card_wanted() -> bool {
    crate::cardmeter::on() || bit("DARNER_CARD_METER").is_some()
}

impl State {
    /// Reports the phases whose lists the card meter has read (all of them
    /// with `force`), and after a full cycle the per-switch lines.
    fn settle(&mut self, asked: &Asked, force: bool) {
        let cycle = 1u64 << asked.switches.len();
        while let Some(w) = self.waiting.front() {
            let read = !card_wanted() || crate::cardmeter::totals().1 > w.end || w.ended.elapsed() > CARD_WAIT;
            if !force && !read {
                break;
            }
            let Some(w) = self.waiting.pop_front() else { break };
            let mut figures = w.figures;
            let card = book(|phases| phases.iter().find(|p| p.number == w.number).map(|p| (p.us, p.lists)));
            figures.card =
                card.filter(|&(_, lists)| lists > 0).map(|(us, _)| us as f64 / 1e3 / figures.frames.max(1) as f64);
            let labels: Vec<String> =
                asked.switches.iter().enumerate().map(|(n, e)| e.label(w.bits >> n & 1 != 0)).collect();
            tracing::info!("{}", phase_line(w.number, &labels.join(" "), w.first, w.end, &figures));
            if figures.frames > 0 {
                self.done.push(Done { number: w.number, bits: w.bits, figures });
            }
            if w.number % cycle == cycle - 1 {
                self.sum_up(asked, "a full cycle");
            }
        }
    }

    /// The per-switch lines over the phases reported so far.
    fn sum_up(&mut self, asked: &Asked, when: &str) {
        if self.done.len() == self.summed {
            return;
        }
        self.summed = self.done.len();
        tracing::info!(
            "ab per switch after {when}, {} phases (means of the phases on / off = difference; frames' times in ms)",
            self.done.len()
        );
        for line in switch_lines(&asked.switches, &self.done) {
            tracing::info!("{line}");
        }
    }
}

/// The title's present ends on this thread. `change`: called when another
/// phase begins, before any switch changes, with what `switch` is and what it
/// will be.
pub(crate) fn presented(change: impl Fn(&str, bool, bool)) {
    let Some(asked) = asked() else {
        return;
    };
    let now = Instant::now();
    let present = crate::queue::presented();
    let totals = Totals::now();
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let s = state.get_or_insert_with(|| {
        book(|phases| phases.push_back(CardPhase { number: 0, first: 0, counted: u64::MAX, end: u64::MAX, us: 0, lists: 0 }));
        State {
            started: now,
            phase: Phase { number: 0, began: now, last: now, frames: Vec::new(), last_totals: totals, from: None, first: 0 },
            waiting: VecDeque::new(),
            done: Vec::new(),
            summed: 0,
        }
    });
    let p = &mut s.phase;
    if (now - p.began).as_secs_f64() > 1.0 {
        if p.from.is_none() {
            p.from = Some(p.last_totals);
            let number = p.number;
            book(|phases| phases.iter_mut().filter(|c| c.number == number).for_each(|c| c.counted = present));
        }
        p.frames.push((now - p.last).as_secs_f32() * 1000.0);
    }
    (p.last, p.last_totals) = (now, totals);
    let number = ((now - s.started).as_secs_f64() / asked.seconds) as u64;
    if number == p.number {
        s.settle(asked, false);
        return;
    }
    let bits = |number: u64| (number % (1 << asked.switches.len())) as u32;
    let (was, will) = (bits(p.number), bits(number));
    let figures = figures(&mut p.frames, p.from.unwrap_or(totals), totals);
    let (ended, first) = (p.number, p.first);
    book(|phases| {
        phases.iter_mut().filter(|c| c.number == ended).for_each(|c| c.end = present);
        phases.push_back(CardPhase { number, first: present + 1, counted: u64::MAX, end: u64::MAX, us: 0, lists: 0 });
        while phases.len() > 16 {
            phases.pop_front();
        }
    });
    s.waiting.push_back(Waiting { number: ended, bits: was, figures, first, end: present, ended: now });
    for (n, switch) in asked.switches.iter().enumerate() {
        change(&switch.name, was >> n & 1 != 0, will >> n & 1 != 0);
    }
    BITS.store(will, Relaxed);
    *p = Phase { number, began: now, last: now, frames: Vec::new(), last_totals: totals, from: None, first: present + 1 };
    s.settle(asked, false);
    drop(state);
    // What other crates hung on a switch, told once it changed ([`on_change`]).
    let hooks = HOOKS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for (n, switch) in asked.switches.iter().enumerate() {
        if was >> n & 1 != will >> n & 1 {
            hooks.iter().for_each(|hook| hook(&switch.name, will >> n & 1 != 0));
        }
    }
}

/// At an orderly end of the run: the phases still waiting for the card meter
/// reported, and the per-switch lines over every phase reported (the phase
/// under way is left out).
pub(crate) fn finish() {
    let Some(asked) = asked() else {
        return;
    };
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = state.as_mut() {
        s.settle(asked, true);
        s.sum_up(asked, "the run's end");
    }
}

/// Called with a switch and its new value after it changes ([`on_change`]).
static HOOKS: Mutex<Vec<fn(&str, bool)>> = Mutex::new(Vec::new());

/// `hook` is told every change of a switch that changes while the title runs,
/// after it changed: for switches another crate reads (the title's processors,
/// `darner-hle`), which cannot wait for a present to look again.
pub(crate) fn on_change(hook: fn(&str, bool)) {
    HOOKS.lock().unwrap_or_else(|e| e.into_inner()).push(hook);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> Entry {
        Entry { name: name.to_string(), values: None }
    }

    #[test]
    fn switches_and_seconds_are_read_and_frames_summed_up() {
        let a = parse("10, DARNER_A,DARNER_B").unwrap();
        assert_eq!((a.seconds, a.switches), (10.0, vec![entry("DARNER_A"), entry("DARNER_B")]));
        assert!(parse("10").is_none());
        assert!(parse("x,DARNER_A").is_none());
        assert!(parse("0,DARNER_A").is_none());
        assert_eq!(frame_summary(&mut [30.0, 10.0, 20.0]), (20.0, 20.0, 30.0, 0));
        assert_eq!(frame_summary(&mut []), (0.0, 0.0, 0.0, 0));
        let mut many: Vec<f32> = (1..=200).map(|n| n as f32 / 2.0).collect();
        assert_eq!(frame_summary(&mut many), (50.25, 50.5, 99.5, 120));
        assert_eq!(pick("DARNER_NONE_SUCH"), None);
        assert_eq!(values("DARNER_NONE_SUCH"), None);
    }

    #[test]
    fn a_switch_with_values_is_read_as_name_off_value_on_value() {
        let a = parse("12,DARNER_CLOSE_LEAN=notes|2, DARNER_UAV_FOLD ,DARNER_NARROW_BARRIERS = place+groups | 0").unwrap();
        assert_eq!(a.switches[0], Entry { name: "DARNER_CLOSE_LEAN".into(), values: Some(("notes".into(), "2".into())) });
        assert_eq!(a.switches[1], entry("DARNER_UAV_FOLD"));
        assert_eq!(
            a.switches[2],
            Entry { name: "DARNER_NARROW_BARRIERS".into(), values: Some(("place+groups".into(), "0".into())) }
        );
        assert_eq!(a.switches[0].label(false), "DARNER_CLOSE_LEAN=notes");
        assert_eq!(a.switches[0].label(true), "DARNER_CLOSE_LEAN=2");
        assert_eq!(a.switches[1].label(true), "DARNER_UAV_FOLD=on");
        // A value pair needs its `|`, and a name.
        assert!(parse("10,DARNER_A=1").is_none());
        assert!(parse("10,=1|2").is_none());
        // An empty value is a value (the variable set empty).
        assert_eq!(parse("10,DARNER_A=|2").unwrap().switches[0].values, Some((String::new(), "2".into())));
        // Nine switches are too many.
        assert!(parse("10,A,B,C,D,E,F,G,H,I").is_none());
    }

    #[test]
    fn a_phases_figures_are_its_frames_and_the_totals_between() {
        let from = Totals { draws: 1_000, dispatches: 500, submit_ns: 7_000_000, list_us: 2_000 };
        let to = Totals { draws: 5_000, dispatches: 1_500, submit_ns: 47_000_000, list_us: 52_000 };
        let f = figures(&mut [20.0, 10.0, 50.0, 40.0], from, to);
        assert_eq!((f.frames, f.mean, f.median, f.p99, f.over_40), (4, 30.0, 40.0, 50.0, 1));
        assert_eq!((f.submit, f.list, f.list_us, f.draws, f.card), (10.0, 12.5, 10.0, 1000.0, None));
        // A total that went back counts nothing; no frames, no division by them.
        let g = figures(&mut [], to, from);
        assert_eq!((g.frames, g.submit, g.list, g.list_us, g.draws), (0, 0.0, 0.0, 0.0, 0.0));
        let line = phase_line(3, "DARNER_A=on DARNER_B=off", 101, 400, &Figures { card: Some(15.5), ..f });
        assert_eq!(
            line,
            "ab phase 3 (DARNER_A=on DARNER_B=off), presents 101-400: 4 frames, frame mean 30.00 ms, median 40.00, \
             p99 50.00, over 40 ms 1; card 15.50 ms; submit 10.00 ms; list 12.50 ms on a processor, 10.00 us a draw or \
             dispatch; 1000 draws"
        );
        assert!(phase_line(0, "X=on", 0, 1, &g).contains("; card - ms;"));
    }

    /// Two switches, two full cycles and a phase of a third: A adds 5 ms to
    /// the frame, B 1 ms, the second cycle 0.5 ms; only A's phases read the
    /// card.
    fn phases() -> Vec<Done> {
        (0..9u64)
            .map(|number| {
                let bits = (number % 4) as u32;
                let (a, b, later) = (f64::from(bits & 1), f64::from(bits >> 1 & 1), (number / 4) as f64);
                let mean = 10.0 + 5.0 * a + b + 0.5 * later;
                let figures = Figures {
                    frames: 100,
                    mean,
                    median: mean,
                    p99: 2.0 * mean,
                    over_40: (10.0 * a) as usize,
                    card: (a > 0.0).then_some(12.0),
                    submit: 8.0 + b,
                    list: 90.0,
                    list_us: 16.0,
                    draws: 5_000.0,
                };
                Done { number, bits, figures }
            })
            .collect()
    }

    #[test]
    fn each_switch_is_on_in_the_phases_with_its_bit() {
        let done = phases();
        let numbers = |set: Vec<&Done>| set.iter().map(|d| d.number).collect::<Vec<_>>();
        let (on, off) = split(&done, 0);
        assert_eq!((numbers(on), numbers(off)), (vec![1, 3, 5, 7], vec![0, 2, 4, 6, 8]));
        let (on, off) = split(&done, 1);
        assert_eq!((numbers(on), numbers(off)), (vec![2, 3, 6, 7], vec![0, 1, 4, 5, 8]));
    }

    #[test]
    fn the_per_switch_lines_compare_on_with_off_cycle_by_cycle() {
        let switches = [entry("DARNER_A"), Entry { name: "DARNER_B".into(), values: Some(("named".into(), "ended".into())) }];
        let lines = switch_lines(&switches, &phases());
        assert_eq!(lines.len(), 2);
        // A: on 15.75 (cycles 15.5 and 16), off over five phases (the
        // third cycle's first among them) 10.8; each full cycle +5.
        assert!(lines[0].starts_with("ab switch DARNER_A (DARNER_A=on / DARNER_A=off), 4 phases on, 5 off, 2 full cycles: "), "{}", lines[0]);
        assert!(lines[0].contains("frame_mean 15.75 / 10.80 = +4.95 (cycles +5.00..+5.00, sd 0.00)"), "{}", lines[0]);
        assert!(lines[0].contains("over_40_per_1000 100.00 / 0.00 = +100.00"), "{}", lines[0]);
        // Read in A's phases only: nothing to compare.
        assert!(lines[0].contains("; card_ms -;"), "{}", lines[0]);
        assert!(lines[1].starts_with("ab switch DARNER_B (DARNER_B=ended / DARNER_B=named), 4 phases on, 5 off"), "{}", lines[1]);
        assert!(lines[1].contains("submit_ms 9.00 / 8.00 = +1.00 (cycles +1.00..+1.00, sd 0.00)"), "{}", lines[1]);
        // One full cycle: no spread to give.
        let one = switch_lines(&switches, &phases()[..4]);
        assert!(one[1].contains("frame_mean 13.50 / 12.50 = +1.00 (one cycle)"), "{}", one[1]);
        assert!(switch_lines(&switches, &[])[0].contains("frame_mean -"));
    }
}
