//! `DARNER_HW_RT_CENSUS=1` (off by default; logging only, with
//! `DARNER_HW_RT=1`): a table of the translated programs that hold at least
//! one of the console's walk loops, how many of their loops run as host ray
//! queries, how often they are used and, with `DARNER_CARD_METER_PIPELINES`,
//! the card's time of the pipelines that carry them; one block every 30 s.
//!
//! A program is keyed by the shader hash the pipeline names and the card
//! meter print (the first 16 hex digits of its container's blake3), with the
//! 8-digit key the translator's lines print beside it.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use darner_shader::HwStage;
use darner_shader::emit::RayQueries;

/// How often the block is logged.
const BLOCK: Duration = Duration::from_secs(30);
/// The most program lines a block holds.
const MOST: usize = 40;
/// The most refusal reasons a program line names.
const REASONS: usize = 4;

/// The refusals of a translation's loops by reason, the most frequent first,
/// at most `most` reasons ("live-out 2, callback 1", then "other N"); the loops past those the
/// translation keeps one by one are counted apart. "none" without any.
pub(crate) fn refusals(q: &RayQueries, most: usize) -> String {
    let counts = q.refusals();
    let mut s = counts
        .iter()
        .take(most)
        .map(|(r, n)| format!("{} {n}", r.code()))
        .collect::<Vec<_>>()
        .join(", ");
    if counts.len() > most {
        let n: u32 = counts[most..].iter().map(|(_, n)| n).sum();
        s.push_str(&format!(", other {n}"));
    }
    if q.loops_more > 0 {
        if !s.is_empty() {
            s.push_str(", ");
        }
        s.push_str(&format!("{} loops past the first {} not told", q.loops_more, q.loops.len()));
    }
    if s.is_empty() { "none".to_owned() } else { s }
}

/// `DARNER_HW_RT_CENSUS=1`, read once.
pub(crate) fn on() -> bool {
    crate::asked_for!("DARNER_HW_RT_CENSUS")
}

/// One program with walk loops.
#[derive(Clone, Debug, Default, PartialEq)]
struct Program {
    /// `darner_shader::emit::program_key` of its container.
    key: u32,
    stage: &'static str,
    /// The title's name of it, if the container holds one.
    name: Option<String>,
    found: u32,
    lifted: u32,
    /// Why the first loop not lifted was not, if the translation says.
    why: Option<String>,
    /// [`refusals`] of the translation, at most [`REASONS`] of them.
    refusals: String,
    /// Draws and dispatches, card microseconds: the 5 s period running.
    period: (u64, u64),
    /// The same of the last whole 5 s period.
    last: (u64, u64),
    /// The same since the last block.
    window: (u64, u64),
}

/// What the hardware path counted since the start (`super::STATS`,
/// `BUDGET`, `LRU`): bottom levels built, refitted; top levels built;
/// builds deferred behind the per-frame budget; bottom levels evicted,
/// built again after eviction; top-level lookups that missed; bottom levels
/// compacted, their bytes before and after, compactions deferred behind
/// their per-frame budget (`super::COMPACT`). Then the builds waiting now,
/// the bytes of host structures alive, whether compaction is on
/// (`DARNER_HW_RT_COMPACT`) and the bytes of structures replaced by their
/// compacted copy and not freed yet.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Totals {
    pub(crate) counts: [u64; COUNTS],
    pub(crate) waiting: usize,
    pub(crate) bytes: u64,
    pub(crate) compacting: bool,
    pub(crate) awaiting: u64,
}

/// The length of [`Totals::counts`].
const COUNTS: usize = 11;

struct Census {
    programs: HashMap<String, Program>,
    /// Frames since the last block, and of the last 5 s period.
    frames: f64,
    last_frames: f64,
    since: Instant,
    /// [`Totals::counts`] at the last block; `None` before the first period.
    base: Option<[u64; COUNTS]>,
}

static CENSUS: Mutex<Option<Census>> = Mutex::new(None);

fn stage_word(stage: HwStage) -> &'static str {
    match stage {
        HwStage::Vs => "vertex",
        HwStage::Ps => "pixel",
        HwStage::Ms => "mesh",
        HwStage::Cs => "compute",
        HwStage::Ls => "ls",
        HwStage::Hs => "hull",
        HwStage::Es => "es",
        HwStage::Gs => "geometry",
    }
}

/// The table's entry of a translated program; `None` without walk loops.
fn entry<'a>(
    programs: &'a mut HashMap<String, Program>,
    hash: &str,
    container: &[u8],
    stage: HwStage,
    q: &RayQueries,
) -> Option<&'a mut Program> {
    if q.found() == 0 {
        return None;
    }
    Some(programs.entry(hash.to_owned()).or_insert_with(|| Program {
        key: darner_shader::emit::program_key(container),
        stage: stage_word(stage),
        name: crate::cardmeter::program_name(container),
        found: q.found(),
        lifted: q.lifted(),
        why: q.why.clone(),
        refusals: if q.loops.is_empty() && q.loops_more == 0 { String::new() } else { refusals(q, REASONS) },
        ..Default::default()
    }))
}

/// A program's translation is there (`super::note_program`).
pub(crate) fn program(container: &[u8], stage: HwStage, q: &RayQueries) {
    if !on() || q.found() == 0 {
        return;
    }
    let hash = blake3::hash(container).to_hex()[..16].to_owned();
    let mut census = CENSUS.lock().unwrap_or_else(|e| e.into_inner());
    let c = census.get_or_insert_with(Census::new);
    entry(&mut c.programs, &hash, container, stage, q);
}

/// A draw or dispatch (direct or indirect, one each) bound `p`: counted to
/// each of its programs with walk loops.
pub(crate) fn used(p: &crate::pipeline::host::HostPipeline) {
    if !on() {
        return;
    }
    let mut guard = None;
    for s in &p.stages {
        let t = s.translated();
        if t.host.ray_queries.found() == 0 {
            continue;
        }
        let census = guard.get_or_insert_with(|| CENSUS.lock().unwrap_or_else(|e| e.into_inner()));
        let c = census.get_or_insert_with(Census::new);
        // Entered at its translation ([`program`]), which comes first.
        if let Some(e) = c.programs.get_mut(s.shader.hash.trim_end_matches("-mask")) {
            e.period.0 += 1;
        }
    }
}

/// The card meter read a pipeline's time (`DARNER_CARD_METER_PIPELINES`):
/// `us` goes to each program with walk loops the pipeline carries.
pub(crate) fn card_time(pipeline: &str, us: u64) {
    if !on() {
        return;
    }
    let mut census = CENSUS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = census.as_mut() else { return };
    for (_, hash) in crate::cardmeter::pipeline_shaders(pipeline) {
        if let Some(p) = c.programs.get_mut(hash) {
            p.period.1 += us;
        }
    }
}

impl Census {
    fn new() -> Self {
        Census {
            programs: HashMap::new(),
            frames: 0.0,
            last_frames: 0.0,
            since: Instant::now(),
            base: None,
        }
    }
}

/// The 5 s line (`super::report_line`) over `frames` frames: the period
/// ends; every 30 s the block is logged.
pub(crate) fn period(frames: f64, totals: Totals) {
    if !on() {
        return;
    }
    let lines = {
        let mut census = CENSUS.lock().unwrap_or_else(|e| e.into_inner());
        let c = census.get_or_insert_with(Census::new);
        if c.base.is_none() {
            // The first period: the counts and the time start here.
            c.base = Some(totals.counts);
            c.since = Instant::now();
            for p in c.programs.values_mut() {
                p.period = (0, 0);
            }
            return;
        }
        for p in c.programs.values_mut() {
            p.last = std::mem::take(&mut p.period);
            p.window.0 += p.last.0;
            p.window.1 += p.last.1;
        }
        c.frames += frames;
        c.last_frames = frames;
        if c.since.elapsed() < BLOCK {
            return;
        }
        let lines = block(c, &totals, crate::cardmeter::pipelines());
        for p in c.programs.values_mut() {
            p.window = (0, 0);
        }
        c.frames = 0.0;
        c.since = Instant::now();
        c.base = Some(totals.counts);
        lines
    };
    for line in lines {
        tracing::info!("{line}");
    }
}

/// Card microseconds as milliseconds a frame, or "time not seen".
fn card(us: u64, frames: f64, timed: bool) -> String {
    if timed {
        format!("card {:.3} ms a frame", us as f64 / 1e3 / frames.max(1.0))
    } else {
        "time not seen".to_owned()
    }
}

/// The block's lines: the head, a line a program (the busiest first, at most
/// [`MOST`]) and the totals. `timed`: the card meter times pipelines.
fn block(c: &Census, t: &Totals, timed: bool) -> Vec<String> {
    let mut rows: Vec<(&String, &Program)> = c.programs.iter().collect();
    // Card time, then uses, over the block; the hash keeps the order fixed.
    rows.sort_by(|a, b| {
        (b.1.window.1, b.1.window.0)
            .cmp(&(a.1.window.1, a.1.window.0))
            .then_with(|| a.0.cmp(b.0))
    });
    let lifted: u32 = rows.iter().map(|(_, p)| p.lifted).sum();
    let found: u32 = rows.iter().map(|(_, p)| p.found).sum();
    let used = rows.iter().filter(|(_, p)| p.window.0 > 0).count();
    let mut lines = vec![format!(
        "hardware ray tracing census (DARNER_HW_RT_CENSUS): {} programs with walks, {lifted} loops lifted, {} refused; \
         {used} used over the last {:.0} frames; card time {}; the busiest first (at most {MOST})",
        rows.len(),
        found - lifted,
        c.frames,
        if timed {
            "of the pipelines carrying each (DARNER_CARD_METER_PIPELINES)"
        } else {
            "not seen (DARNER_CARD_METER_PIPELINES unset)"
        },
    )];
    for (hash, p) in rows.iter().take(MOST) {
        let refused = p.found - p.lifted;
        let why = match (refused, p.refusals.is_empty(), &p.why) {
            (0, ..) => String::new(),
            (_, false, Some(why)) => format!(" ({}; first: {why})", p.refusals),
            (_, false, None) => format!(" ({})", p.refusals),
            (_, true, Some(why)) => format!(", first refusal: {why}"),
            (_, true, None) => ", reason not carried".to_owned(),
        };
        lines.push(format!(
            "  {hash} ({:08x}) {} {}: loops {}, lifted {}, refused {refused}{why}; last 5 s {} uses ({:.1} a frame), {}; \
             30 s {} uses, {}",
            p.key,
            p.stage,
            p.name.as_deref().unwrap_or("?"),
            p.found,
            p.lifted,
            p.last.0,
            p.last.0 as f64 / c.last_frames.max(1.0),
            card(p.last.1, c.last_frames, timed),
            p.window.0,
            card(p.window.1, c.frames, timed),
        ));
    }
    let base = c.base.unwrap_or_default();
    let delta = |i: usize| t.counts[i].saturating_sub(base[i]);
    let d = |i: usize| delta(i) as f64 / c.frames.max(1.0);
    let mut totals = format!(
        "hardware ray tracing census totals, a frame: bottom levels built {:.2}, refitted {:.2}; top levels built {:.2} \
         (never refitted); builds deferred behind the per-frame budget {:.2}, {} waiting now; bottom levels evicted {:.2}, \
         rebuilt after eviction {:.2}; card memory in structures {} MB; top-level lookups that missed {:.2}",
        d(0),
        d(1),
        d(2),
        d(3),
        t.waiting,
        d(4),
        d(5),
        t.bytes >> 20,
        d(6),
    );
    if t.compacting {
        let (before, after) = (delta(8), delta(9));
        let kept = if before > 0 { format!("{:.0}%", after as f64 * 100.0 / before as f64) } else { "-".to_owned() };
        totals.push_str(&format!(
            "; bottom levels compacted {:.2} ({} MB to {} MB, {kept} kept), compactions deferred {:.2}, {} MB awaiting \
             release",
            d(7),
            before >> 20,
            after >> 20,
            d(10),
            t.awaiting >> 20,
        ));
    }
    lines.push(totals);
    lines
}

#[cfg(test)]
mod tests {
    use super::{Census, Program, REASONS, Totals, block, refusals};
    use darner_shader::emit::{RayQueries, WalkLoop, WalkRefusal as R};

    #[test]
    fn a_program_line_names_up_to_four_refusal_reasons_with_counts() {
        let l = |refused| WalkLoop { bvh32: false, refused };
        let mut q = RayQueries {
            found: [9, 0],
            lifted: [1, 0],
            why: Some("bvh64: unrecognized live-out value".to_owned()),
            loops: [
                Some(R::LiveOut),
                Some(R::LiveOut),
                Some(R::LiveOut),
                None,
                Some(R::Callback),
                Some(R::Callback),
                Some(R::Triangle),
                Some(R::NodeLoad),
                Some(R::TlasSlots),
            ]
            .into_iter()
            .map(l)
            .collect(),
            ..Default::default()
        };
        assert_eq!(
            refusals(&q, REASONS),
            "live-out 3, callback 2, triangle 1, node-load 1, other 1"
        );
        q.loops_more = 3;
        assert!(refusals(&q, usize::MAX).ends_with("tlas-slots 1, 3 loops past the first 9 not told"));
        assert_eq!(refusals(&RayQueries::default(), REASONS), "none");
        let mut c = Census::new();
        let mut programs = std::mem::take(&mut c.programs);
        let p = super::entry(&mut programs, "00000000000000cc", b"no container", darner_shader::HwStage::Cs, &q)
            .expect("a program with loops")
            .clone();
        c.programs = programs;
        assert_eq!(p.refusals, "live-out 3, callback 2, triangle 1, node-load 1, other 1, 3 loops past the first 9 not told");
        let lines = block(&c, &Totals::default(), false);
        assert!(
            lines[1].contains(
                "loops 9, lifted 1, refused 8 (live-out 3, callback 2, triangle 1, node-load 1, other 1, \
                 3 loops past the first 9 not told; first: bvh64: unrecognized live-out value);"
            ),
            "{}",
            lines[1]
        );
    }

    #[test]
    fn the_census_lists_the_busiest_first_and_says_what_it_lacks() {
        let mut c = Census::new();
        c.frames = 100.0;
        c.last_frames = 20.0;
        let quiet = Program {
            key: 1,
            stage: "compute",
            found: 2,
            lifted: 1,
            window: (5, 0),
            ..Default::default()
        };
        let busy = Program {
            key: 0xabcd,
            stage: "compute",
            name: Some("CS_Trace".to_owned()),
            found: 1,
            lifted: 1,
            last: (40, 0),
            window: (200, 0),
            ..Default::default()
        };
        c.programs.insert("00000000000000aa".to_owned(), quiet);
        c.programs.insert("00000000000000bb".to_owned(), busy);
        let mut t = Totals {
            counts: [100, 50, 200, 0, 0, 0, 10, 0, 0, 0, 0],
            waiting: 3,
            bytes: 64 << 20,
            ..Default::default()
        };
        let lines = block(&c, &t, false);
        assert_eq!(lines.len(), 4);
        assert!(
            lines[0].contains("2 programs with walks, 2 loops lifted, 1 refused; 2 used"),
            "{}",
            lines[0]
        );
        assert_eq!(
            lines[1],
            "  00000000000000bb (0000abcd) compute CS_Trace: loops 1, lifted 1, refused 0; last 5 s 40 uses (2.0 a frame), \
             time not seen; 30 s 200 uses, time not seen"
        );
        assert!(
            lines[2].contains("compute ?: loops 2, lifted 1, refused 1, reason not carried;"),
            "{}",
            lines[2]
        );
        assert!(
            lines[3].contains("bottom levels built 1.00, refitted 0.50; top levels built 2.00"),
            "{}",
            lines[3]
        );
        assert!(
            lines[3].contains("3 waiting now")
                && lines[3].contains("64 MB")
                && lines[3].contains("missed 0.10")
        );
        assert!(!lines[3].contains("compacted"), "{}", lines[3]);
        // With DARNER_HW_RT_COMPACT: 50 compacted, 400 MB to 100 MB.
        t.compacting = true;
        t.counts[7..].copy_from_slice(&[50, 400 << 20, 100 << 20, 20]);
        t.awaiting = 30 << 20;
        let lines = block(&c, &t, false);
        assert!(
            lines[3].ends_with(
                "; bottom levels compacted 0.50 (400 MB to 100 MB, 25% kept), compactions deferred 0.20, 30 MB awaiting release"
            ),
            "{}",
            lines[3]
        );
    }
}
