//! The run's numbers on the picture, in every build (`DARNER_PANEL=1`; off
//! by default; F3 or the settings menu shows and hides it while our window
//! has the focus; the time spent recording is counted in diagnostics builds
//! with `DARNER_CALL_STATS=1` only): a slim box of names and numbers in the upper left corner of what
//! is shown, so that a screenshot carries them, with what it costs itself on
//! the submitting thread. Made again twice a second from the counters of
//! the frame-rate line, memory and textures; a frame itself only copies the
//! box out of a buffer in the card's memory. Copied onto the swap chain's
//! buffer, behind the title's picture: saved frames and the frame recorder
//! see the title's own.
//!
//! Drawn as the settings menu is (`font.rs`): anti-aliased text in the colours
//! of its theme, scaled by the picture's height. The start's notice and the
//! advisor (F2), at the top in the middle, are drawn the same way.

use std::sync::{Once, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use darner_core::i18n::{format as tr_format, text as tr};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F3, VK_F7, VK_F8};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, GetCursorInfo, GetForegroundWindow, GetWindowThreadProcessId,
};

use super::font::{Canvas, Face, Rgb, border, bpp, layout_scale, s, shadow, text_px, theme, ui_scale};
use super::{Host, HostList, transition};
use crate::cardledger::Kind as CardKind;

/// How often the numbers change.
const EVERY: Duration = Duration::from_millis(500);

/// The longest line of the PC's parts, in characters (`specs.rs` cuts them to it).
const COLUMNS: u32 = 40;

/// Graphs under the rows (FPS, the game's CPU, its memory, the card's
/// memory), the newest sample on the right: [`HISTORY`] samples across each
/// (two minutes at [`EVERY`]).
const GRAPHS: usize = 4;
const HISTORY: usize = 240;
/// What each graph shows, written in its corner.
const GRAPH_NAMES: [&str; GRAPHS] = ["panel.graph.fps", "panel.graph.cpu", "panel.graph.ram", "panel.graph.vram"];
const GRAPH_COLOURS: [Rgb; GRAPHS] = [theme::CYAN, theme::PINK, theme::AMBER, theme::MINT];

/// The VRAM bar's parts under this many bytes are joined into [`OTHER`].
const PIECE_LEAST: u64 = 100 << 20;
/// The short names of the joined small parts, and of what DXGI says is used past the
/// ledger's sum (the driver's own, what DLSS makes inside itself).
const OTHER: &str = "OTH";
const DRIVER: &str = "DRV";

/// The VRAM bar's short name, full name and colour of a kind of the card's memory.
fn look(kind: CardKind) -> (&'static str, &'static str, Rgb) {
    use CardKind as K;
    match kind {
        K::TextureBlockUsed => ("TEX", "panel.vram.texture_block_used", theme::CYAN),
        K::TextureCommitted => ("TXC", "panel.vram.texture_committed", (70, 160, 255)),
        K::TiledTexture => ("TIL", "panel.vram.tiled_texture", (140, 210, 235)),
        K::TextureBlockSpare | K::TextureBlockSlack => ("TXS", "panel.vram.texture_block_spare", (90, 140, 165)),
        K::RenderTarget => ("RT", "panel.vram.render_target", theme::PINK),
        K::DepthTarget => ("DS", "panel.vram.depth_target", (200, 120, 255)),
        K::UavTexture => ("UAV", "panel.vram.uav_texture", (255, 150, 220)),
        K::TwinTexture => ("TWN", "panel.vram.twin_texture", (205, 110, 190)),
        K::AliasHeap => ("ALI", "panel.vram.alias_heap", (235, 130, 180)),
        K::SwapChain => ("SWP", "panel.vram.swap_chain", (170, 155, 255)),
        K::Streamline => ("SL", "panel.vram.streamline", (150, 215, 60)),
        // (Streamed buffers' pieces stand in for their copies.)
        K::BufferCopy | K::BufferCopyMapped | K::PieceChunks => ("BUF", "panel.vram.buffer_copy", theme::AMBER),
        K::BeforeTwin => ("BTW", "panel.vram.before_twin", (215, 165, 110)),
        K::Window | K::WindowMapped => ("WIN", "panel.vram.window", (255, 140, 70)),
        K::PagedTiles => ("PGT", "panel.vram.paged_tiles", (245, 215, 120)),
        K::PagedSpare => ("PGS", "panel.vram.paged_spare", (165, 145, 105)),
        K::AheadStore => ("AHD", "panel.vram.ahead_store", (225, 185, 140)),
        K::AccelStructure => ("BVH", "panel.vram.accel_structure", theme::MINT),
        K::RtArena => ("RTA", "panel.vram.rt_arena", (70, 205, 145)),
        K::RtScratch => ("RTS", "panel.vram.rt_scratch", (160, 240, 205)),
        K::RtLeaseSpare => ("RTL", "panel.vram.rt_lease_spare", (100, 155, 130)),
        K::Scratch => ("SCR", "panel.vram.scratch", (255, 230, 100)),
        K::UavPool => ("UVP", "panel.vram.uav_pool", (170, 160, 105)),
        K::Indirect => ("IND", "panel.vram.indirect", (255, 200, 165)),
        K::DescriptorHeap => ("DSC", "panel.vram.descriptor_heap", (200, 190, 160)),
        K::External => ("EXT", "panel.vram.external", theme::LABEL),
        // (The pieces' heaps, `crate::heaps`, with the pieces path on: their own figures are
        // in the pieces' frame line.)
        K::OtherMapped | K::OtherLocal | K::PieceHeaps | K::Shared | K::PieceSpare => (OTHER, OTHER_NAME, theme::MUTED),
    }
}

const OTHER_NAME: &str = "panel.vram.other";
const DRIVER_NAME: &str = "panel.vram.driver";
const DRIVER_COLOUR: Rgb = (125, 118, 145);

/// A part of a bar under the graphs: its short and full name, amount (bytes, or
/// microseconds), how many objects it is (none where that is not known) and colour.
#[derive(Clone, Debug, PartialEq)]
struct Piece {
    name: &'static str,
    full: &'static str,
    amount: u64,
    count: Option<u64>,
    color: Rgb,
}

/// What a bar's amounts are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unit {
    Bytes,
    Micros,
}

/// `all` largest first, those under `least` and those named [`OTHER`] joined into one
/// [`OTHER`] part at the end, called `other`.
fn largest_first(all: Vec<Piece>, least: u64, other: &'static str) -> Vec<Piece> {
    let (mut out, small): (Vec<Piece>, Vec<Piece>) = all.into_iter().partition(|p| p.name != OTHER && p.amount >= least);
    out.sort_by(|a, b| b.amount.cmp(&a.amount).then(a.name.cmp(b.name)));
    let amount: u64 = small.iter().map(|p| p.amount).sum();
    if amount > 0 {
        let count = small.iter().any(|p| p.count.is_some()).then(|| small.iter().filter_map(|p| p.count).sum());
        out.push(Piece { name: OTHER, full: other, amount, count, color: theme::MUTED });
    }
    out
}

/// The VRAM bar's parts: the ledger's kinds (`kinds`: kind, bytes, count) by short name, and
/// what DXGI says is `used` past their sum; largest first, those under [`PIECE_LEAST`] joined
/// into [`OTHER`] at the end.
fn pieces(kinds: &[(CardKind, u64, u64)], used: u64) -> Vec<Piece> {
    let mut all: Vec<Piece> = Vec::new();
    for &(kind, bytes, count) in kinds {
        let (name, full, color) = look(kind);
        match all.iter_mut().find(|p| p.name == name) {
            Some(p) => {
                p.amount += bytes;
                p.count = p.count.map(|c| c + count);
            }
            None => all.push(Piece { name, full, amount: bytes, count: Some(count), color }),
        }
    }
    let sum: u64 = all.iter().map(|p| p.amount).sum();
    all.push(Piece { name: DRIVER, full: DRIVER_NAME, amount: used.saturating_sub(sum), count: None, color: DRIVER_COLOUR });
    largest_first(all, PIECE_LEAST, OTHER_NAME)
}

/// Where each part of a bar lies across `x0..x1`, as its parts over `whole`: at least a pixel
/// each, none past `x1`.
fn spans(pieces: &[Piece], whole: u64, x0: u32, x1: u32) -> Vec<(u32, u32)> {
    let across = u64::from(x1.saturating_sub(x0));
    let whole = whole.max(1);
    let mut at = x0;
    let mut out = Vec::with_capacity(pieces.len());
    for piece in pieces {
        let wide = ((piece.amount * across + whole / 2) / whole).max(1) as u32;
        let end = (at + wide).min(x1);
        if at >= end {
            break;
        }
        out.push((at, end));
        at = end;
    }
    out
}

/// The line under a bar for the part the mouse is on: its full name, and its GB and objects
/// or its milliseconds.
fn detail(piece: &Piece, unit: Unit) -> StatRow {
    let value = match (unit, piece.count) {
        (Unit::Bytes, Some(n)) => format!("{:.2} GB ({n})", piece.amount as f64 / (1u64 << 30) as f64),
        (Unit::Bytes, None) => format!("{:.2} GB", piece.amount as f64 / (1u64 << 30) as f64),
        (Unit::Micros, _) => format!("{:.1} MS", piece.amount as f64 / 1e3),
    };
    StatRow::Metric { label: tr(piece.full).to_owned(), value, color: piece.color, bold: true, small: true }
}

/// The frame time the time bars hold up to, in microseconds: 30 FPS. The bars run on past
/// it to half as much again, on a red ground.
const TARGET_US: u64 = 33_333;
/// The time bars' parts under this many microseconds are joined into [`OTHER`].
const TIME_LEAST: u64 = 500;
/// How much of each new sample (twice a second) the time bars take; the rest is what they
/// showed, so that one slow frame does not throw them about.
const SMOOTH: f64 = 0.25;

/// The submitting thread's parts of a frame: short and full name, colour, and which of the
/// counters of `super::SPLIT` they sum.
const STAGES: [(&str, &str, Rgb, &[usize]); 10] = [
    ("STP", "panel.submit.list_steps", theme::CYAN, &[2]),
    ("CPY", "panel.submit.card_copies", theme::PINK, &[4]),
    ("WW", "panel.submit.write_watch", theme::AMBER, &[0]),
    ("PLN", "panel.submit.card_steps", theme::MINT, &[12]),
    ("TB", "panel.submit.title_writes", (255, 140, 70), &[1]),
    ("SND", "panel.submit.send_lists", (170, 155, 255), &[5]),
    ("LCK", "panel.submit.lock_wait", theme::CORAL, &[11]),
    ("FLW", "panel.submit.flight_wait", (200, 120, 255), &[13]),
    ("HEP", "panel.submit.heap_records", (255, 230, 100), &[14, 15]),
    ("SNP", "panel.submit.snapshots", (140, 210, 235), &[3]),
];
const AFTER: (&str, &str, Rgb) = ("AFT", "panel.submit.after_sending", (160, 240, 205));
const OUTSIDE: (&str, &str, Rgb) = ("OUT", "panel.submit.outside_submissions", DRIVER_COLOUR);
const TIME_OTHER: &str = "panel.submit.other";
/// The time bar's samples: [`STAGES`], after sending, outside submissions.
const TIMES: usize = STAGES.len() + 2;

/// The time bar's samples of one text, in microseconds a frame, from [`Counters`] per frame
/// `c` and the frame's time `ms`.
fn time_samples(c: &[f64; COUNTERS], ms: f64) -> [f64; TIMES] {
    let mut out = [0.0; TIMES];
    for (out, (.., parts)) in out.iter_mut().zip(STAGES) {
        *out = parts.iter().map(|&i| c[SPLIT_AT + i]).sum::<f64>() / 1e3;
    }
    out[STAGES.len()] = c[AFTER_AT] / 1e3;
    let inside: f64 = out[..=STAGES.len()].iter().sum();
    out[STAGES.len() + 1] = (ms * 1e3 - inside).max(0.0);
    out
}

/// `smooth` moved toward `new` by [`SMOOTH`]; `new` itself the first time.
fn smoothed(smooth: Option<[f64; TIMES]>, new: [f64; TIMES]) -> [f64; TIMES] {
    match smooth {
        Some(old) => std::array::from_fn(|i| old[i] * (1.0 - SMOOTH) + new[i] * SMOOTH),
        None => new,
    }
}

/// The SUBMIT bar's parts from smoothed samples `t`: largest first, the small ones at the end.
fn time_pieces(t: &[f64; TIMES]) -> Vec<Piece> {
    let named = STAGES.iter().map(|&(name, full, color, _)| (name, full, color)).chain([AFTER, OUTSIDE]);
    let all = named.zip(t).map(|((name, full, color), &us)| Piece { name, full, amount: us.round() as u64, count: None, color }).collect();
    largest_first(all, TIME_LEAST, TIME_OTHER)
}

/// The texts are put into one of these in turn: the card reads the others,
/// at most half a second old.
const UPLOADS: usize = 4;

fn asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("DARNER_PANEL"))
}

/// Whether it is shown now.
pub(super) fn shown() -> &'static AtomicBool {
    static SHOWN: OnceLock<AtomicBool> = OnceLock::new();
    SHOWN.get_or_init(|| AtomicBool::new(asked()))
}

/// F3 was pressed since the last call, with one of our windows in front.
fn pressed() -> bool {
    static DOWN: AtomicBool = AtomicBool::new(false);
    // SAFETY: a plain query.
    let down = unsafe { GetAsyncKeyState(i32::from(VK_F3)) } < 0;
    if DOWN.swap(down, Ordering::Relaxed) || !down {
        return false;
    }
    let mut process = 0;
    // SAFETY: plain queries; room for the answer.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    process == std::process::id()
}

/// The F3 key, gathered on a thread of its own every 10 ms: a frame lasts
/// 50 ms and more, and a short press would fall between two presents and
/// never toggle the panel (the settings menu's keys run on one for the
/// same reason).
fn watch_f3() {
    static WATCH: Once = Once::new();
    WATCH.call_once(|| {
        let _ = std::thread::Builder::new().name("panel keys".into()).spawn(|| loop {
            std::thread::sleep(Duration::from_millis(10));
            if pressed() {
                shown().fetch_xor(true, Ordering::Relaxed);
            }
        });
    });
}

/// F8 or F7 was pressed since the last call, with one of our windows in
/// front: the flush it asks for (`crate::resource::ask_flush`).
fn flush_pressed() -> Option<u8> {
    static DOWN: [AtomicBool; 2] = [const { AtomicBool::new(false) }; 2];
    let mut asked = None;
    let keys = [
        (VK_F8, crate::resource::FLUSH_SOFT),
        (VK_F7, crate::resource::FLUSH_HARD),
    ];
    for (was, (key, kind)) in DOWN.iter().zip(keys) {
        // SAFETY: a plain query.
        let down = unsafe { GetAsyncKeyState(i32::from(key)) } < 0;
        if !was.swap(down, Ordering::Relaxed) && down {
            asked = Some(kind);
        }
    }
    let kind = asked?;
    let mut process = 0;
    // SAFETY: plain queries; room for the answer.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    (process == std::process::id()).then_some(kind)
}

/// Which box: the stats panel, the start's notice (its longest line in characters, and its
/// lines), or the advisor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Stats,
    Notice(u32, u32),
    Advisor,
}

/// The stats panel's width at 100%, and the most rows it shows (every part on): rows of a
/// name and a number, rows of smaller text, and lines between parts.
const STATS_WIDTH: u32 = 264;
const STATS_MOST: (u32, u32, u32) = (22, 7, 7);
/// The most bars under the graphs ([`below`]).
const BARS: u32 = 2;

/// The biggest picture of a box of `kind` at `pct` percent, in pixels: its buffers are that
/// big, and what is drawn of it may be less high.
fn box_size(kind: Kind, pct: u32) -> (u32, u32) {
    let lp = layout_scale(pct);
    match kind {
        Kind::Stats => {
            let m = stats_measures(pct);
            let (rows, small, dividers) = STATS_MOST;
            let graphs = m.divider + GRAPHS as u32 * (m.graph + m.graph_gap) - m.graph_gap;
            let bars = m.graph_gap + BARS * (m.graph + m.graph_gap);
            (m.width, m.top + rows * m.step + small * m.small_step + dividers * m.divider + bars + graphs + m.bottom)
        }
        Kind::Notice(columns, lines) => {
            let (_, top, _, step) = notice_measures(pct);
            (s((columns.max(20) * 9 + 28).min(560), lp), top + lines.max(1) * step + s(6, lp))
        }
        Kind::Advisor => {
            let (_, top, _, step) = advisor_measures(pct);
            (s(610, lp), top + (ADVICE_LINES + FIRST_START.len()) as u32 * step + s(6, lp))
        }
    }
}

/// Which parts the panel shows: F1's STATS PANEL page, read at each text (its
/// rows change these at once).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Parts {
    fps: bool,
    game: bool,
    picture: bool,
    gpu: bool,
    memory: bool,
    cpu: bool,
    specs: bool,
    cost: bool,
    graphs: bool,
}

fn parts() -> Parts {
    let on = |var: &str, default: bool| match std::env::var(var).as_deref() {
        Ok("0") => false,
        Ok("1") => true,
        _ => default,
    };
    Parts {
        fps: on("DARNER_PANEL_FPS", true),
        game: on("DARNER_PANEL_GAME", true),
        picture: on("DARNER_PANEL_PICTURE", true),
        gpu: on("DARNER_PANEL_GPU", true),
        memory: on("DARNER_PANEL_MEMORY", true),
        cpu: on("DARNER_PANEL_CPU", true),
        specs: on("DARNER_PANEL_SPECS", true),
        cost: on("DARNER_PANEL_COST", false),
        graphs: on("DARNER_PANEL_GRAPHS", true),
    }
}

/// The counters read for it. They grow, and go back to 0 with the frame-rate
/// line (right behind a look of ours).
#[derive(Clone, Copy, Default)]
struct Counters([u64; COUNTERS]);

const COUNTERS: usize = 28;
/// Where `super::SPLIT`'s counters and `super::AFTER_SEND` lie among the [`Counters`].
const SPLIT_AT: usize = 11;
const AFTER_AT: usize = SPLIT_AT + 16;

impl Counters {
    fn now() -> Counters {
        use super::{CARD_CLOCK_US, COPY_BACK, PREPARING};
        #[cfg(feature = "diagnostics")]
        let recording = crate::copystat::peek(crate::copystat::C::RecordNs);
        #[cfg(not(feature = "diagnostics"))]
        let recording = 0;
        let get = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
        let mut all = [0; COUNTERS];
        all[..SPLIT_AT].copy_from_slice(&[
            super::worked(),
            get(&CARD_CLOCK_US[0]),
            get(&CARD_CLOCK_US[1]),
            get(&CARD_CLOCK_US[2]),
            get(&PREPARING[3]),
            get(&COPY_BACK[0]),
            get(&COPY_BACK[1]),
            get(&crate::shadow::CARD_STATS[0]),
            crate::draw::dropped_now(),
            recording,
            crate::draw::drawn(),
        ]);
        for (i, to) in all[SPLIT_AT..AFTER_AT].iter_mut().enumerate() {
            *to = super::total(&super::SPLIT[i], &super::SPLIT_TAKEN[i]);
        }
        all[AFTER_AT] = super::total(&super::AFTER_SEND, &super::AFTER_SEND_TAKEN);
        Counters(all)
    }

    /// What came since `before`, per frame.
    fn since(self, before: Counters, frames: f64) -> [f64; COUNTERS] {
        let mut out = [0.0; COUNTERS];
        for (i, out) in out.iter_mut().enumerate() {
            let (was, is) = (before.0[i], self.0[i]);
            *out = if is >= was { is - was } else { is } as f64 / frames;
        }
        out
    }
}

/// The process's memory in bytes: in physical memory, and committed
/// (private bytes).
pub(super) fn process_memory() -> (u64, u64) {
    use crate::memcalls::ps::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    (c.WorkingSetSize as u64, c.PagefileUsage as u64)
}

/// The PC's memory in bytes: physical free and in all, and what is left to
/// commit before the system's limit.
pub(super) fn pc_memory() -> (u64, u64, u64) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain data the call fills in.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    unsafe { GlobalMemoryStatusEx(&mut m) };
    (m.ullAvailPhys, m.ullTotalPhys, m.ullAvailPageFile)
}

/// CPU time in 100 ns units: this process's (kernel and user), and the
/// whole PC's idle and busy-or-idle (kernel, which holds idle, and user).
fn cpu_times() -> (u64, u64, u64) {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes, GetSystemTimes};
    let t = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    let z = || FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut created, mut exited, mut kernel, mut user) = (z(), z(), z(), z());
    // SAFETY: our own process; room for the answers.
    unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) };
    let (mut idle, mut sys_kernel, mut sys_user) = (z(), z(), z());
    // SAFETY: room for the answers.
    unsafe { GetSystemTimes(&mut idle, &mut sys_kernel, &mut sys_user) };
    (t(kernel) + t(user), t(idle), t(sys_kernel) + t(sys_user))
}

/// The game's and the PC's CPU use in percent between two [`cpu_times`]
/// `seconds` apart on `cores` logical processors.
fn cpu_percent(before: (u64, u64, u64), now: (u64, u64, u64), seconds: f64, cores: f64) -> (f64, f64) {
    let ours = now.0.saturating_sub(before.0) as f64 / 1e7;
    let game = 100.0 * ours / (seconds * cores).max(1e-9);
    let (idle, all) = (now.1.saturating_sub(before.1) as f64, now.2.saturating_sub(before.2) as f64);
    let pc = if all > 0.0 { 100.0 * (all - idle) / all } else { 0.0 };
    (game.clamp(0.0, 100.0), pc.clamp(0.0, 100.0))
}

/// What the panel says of the PC beside the run's counters.
#[derive(Clone, Copy, Default)]
struct Pc {
    cpu_game: f64,
    cpu_pc: f64,
    free: u64,
    total: u64,
    commit_left: u64,
}

/// A row of the stats panel.
#[derive(Clone, Debug, PartialEq)]
enum StatRow {
    /// A name on the left and its number on the right, in `color`; `small`: in the smaller
    /// text of what matters less.
    Metric { label: String, value: String, color: Rgb, bold: bool, small: bool },
    /// A whole line of small text (the PC's parts).
    Line(String),
    /// A line between two parts.
    Divider,
    /// A bar under the graphs, named in its corner: its parts left to right across `whole`,
    /// where a line marks `mark` (the budget, the time a frame may take), whether what lies
    /// past the mark is too much (on a red ground), and the part the mouse is on.
    Bar { name: &'static str, unit: Unit, pieces: Vec<Piece>, whole: u64, mark: u64, over: bool, hover: Option<usize> },
}

/// The GAME RAM value from bytes: the working set, and committed memory after it.
fn game_ram(working: u64, private: u64) -> String {
    let gb = |bytes: u64| format!("{:.1}", bytes as f64 / (1u64 << 30) as f64);
    tr_format("panel.metric.game_ram_value", &[&gb(working), &gb(private)])
}

fn metric(label: &str, value: String, color: Rgb) -> StatRow {
    StatRow::Metric { label: tr(label).to_owned(), value, color, bold: false, small: false }
}

/// The frame generation row: the applied mode and, when the backend reports it, the frames
/// shown with the last present count.
fn generated(fps: f64, reading: crate::streamline::FramegenReading) -> StatRow {
    use crate::streamline::FramegenReading;
    let (label, value, color) = match reading {
        FramegenReading::Off => (tr("panel.metric.frame_generation").to_owned(), tr("panel.frame_generation.off").to_owned(), theme::MUTED),
        FramegenReading::Dlss(None) => (tr("panel.metric.frame_generation").to_owned(), tr("panel.frame_generation.waiting_for_present").to_owned(), theme::AMBER),
        FramegenReading::Dlss(Some(per)) => (
            tr_format("panel.frame_generation.multiplier", &[&per]),
            tr_format("panel.frame_generation.shown_fps", &[&format_args!("{:.1}", fps * f64::from(per))]),
            theme::MINT,
        ),
        FramegenReading::Fsr(version) => {
            let label = match version {
                Some(version) => tr_format("panel.metric.fsr_frame_generation_version", &[&version]),
                None => tr("panel.metric.fsr_frame_generation").to_owned(),
            };
            (label, tr("panel.frame_generation.fsr_target").to_owned(), theme::MINT)
        }
        FramegenReading::FsrOffHdr => (tr("panel.metric.fsr_frame_generation").to_owned(), tr("panel.frame_generation.off_hdr").to_owned(), theme::AMBER),
    };
    StatRow::Metric { label, value, color, bold: true, small: false }
}

/// The NVIDIA Reflex row: off, or on/boost (with the latest PCL sim-to-GPU latency when available).
fn reflex_row(reading: crate::streamline::ReflexReading) -> StatRow {
    use crate::streamline::{ReflexMode, ReflexReading};
    match reading {
        ReflexReading::Off => StatRow::Metric {
            label: tr("panel.metric.reflex").to_owned(),
            value: tr("panel.reflex.off").to_owned(),
            color: theme::MUTED,
            bold: false,
            small: false,
        },
        ReflexReading::Active { mode, latency_us } => {
            let mode_text = match mode {
                ReflexMode::Boost => tr("panel.reflex.boost"),
                ReflexMode::On | ReflexMode::Off => tr("panel.reflex.on"),
            };
            let value = match latency_us {
                Some(us) => tr_format("panel.reflex.latency", &[&mode_text, &format_args!("{:.1}", us as f64 / 1e3)]),
                None => mode_text.to_owned(),
            };
            StatRow::Metric {
                label: tr("panel.metric.reflex").to_owned(),
                value,
                color: theme::MINT,
                bold: true,
                small: false,
            }
        }
    }
}

fn dlss_mode(mode: &str) -> &str {
    let key = match mode {
        "off" => "panel.dlss.mode.off",
        "performance" => "panel.dlss.mode.performance",
        "balanced" => "panel.dlss.mode.balanced",
        "quality" => "panel.dlss.mode.quality",
        "ultra performance" => "panel.dlss.mode.ultra_performance",
        "ultra quality" => "panel.dlss.mode.ultra_quality",
        "DLAA" => "panel.dlss.mode.dlaa",
        _ => return mode,
    };
    tr(key)
}

/// The upscaling row: DLSS's mode and preset, or that the title's own
/// upscaling runs.
fn upscaler(dlss: Option<(&str, Option<char>)>) -> StatRow {
    match dlss {
        Some((mode, Some(preset))) => {
            let value = tr_format("panel.dlss.model", &[&dlss_mode(mode), &preset.to_uppercase()]);
            metric("panel.metric.dlss", value, theme::CYAN)
        }
        Some((mode, None)) => {
            let value = dlss_mode(mode).to_owned();
            metric("panel.metric.dlss", value, theme::CYAN)
        }
        None => metric("panel.metric.dlss", tr("panel.dlss.title_upscales").to_owned(), theme::MUTED),
    }
}

/// The upscaling row once AMD's PC FidelityFX upscaler was made: the version
/// of the provider AMD's DLL chose (FSR 4.x, else FSR 3.1.x), and the scale
/// while it upscales, else idle (such as on a loading screen).
fn fsr_upscaler(version: &str, mode: Option<crate::streamline::Mode>, upscaling: bool) -> StatRow {
    use crate::streamline::Mode;
    if !upscaling {
        return metric("panel.metric.fsr", format!("{version}  {}", tr("panel.fsr.idle")), theme::MUTED);
    }
    let scale = mode.map(|mode| match mode {
        Mode::Dlaa => tr("panel.fsr.mode.native"),
        Mode::Quality => tr("panel.dlss.mode.quality"),
        Mode::Balanced => tr("panel.dlss.mode.balanced"),
        Mode::Performance => tr("panel.dlss.mode.performance"),
        Mode::UltraPerformance => tr("panel.dlss.mode.ultra_performance"),
    });
    let value = match scale {
        Some(scale) => format!("{version}  {scale}"),
        None => version.to_owned(),
    };
    metric("panel.metric.fsr", value, theme::MINT)
}

/// What a text is made from, beside [`Counters`] per frame (`c`): `ms` a frame's time,
/// `worst` the longest frame's, `cost` what the panel takes of a frame, in microseconds.
struct Numbers {
    ms: f64,
    worst: f64,
    cost: f64,
    c: [f64; COUNTERS],
    pc: Pc,
    /// The game's memory (its working set, and committed), and the card's: the budget,
    /// what is used, and shared.
    working: u64,
    private: u64,
    budget: u64,
    windows_budget: u64,
    used: u64,
    shared: u64,
    /// The card ledger's live bytes by kind (`crate::cardledger::on_card`).
    card: Option<Vec<(CardKind, u64, u64)>>,
    /// The SUBMIT bar's parts, smoothed ([`time_pieces`]); none before the first text.
    submit: Vec<Piece>,
    console: &'static str,
    build: String,
    /// The size the scene is drawn at under DLSS, and the size shown.
    scene: Option<[u32; 2]>,
    output: [u32; 2],
    upscaler: StatRow,
    framegen: StatRow,
    reflex: StatRow,
    /// The display's peak in nits while the swap chain shows an HDR colour
    /// space (`HDR` and the nits after the output size).
    hdr: Option<u32>,
    /// Which ray tracing runs, and whether any does.
    rays: (&'static str, bool),
    /// The PC's parts (`specs.rs`).
    specs: Vec<String>,
}

/// The rows: the parts shown, top to bottom, a line between two of them.
fn rows(n: &Numbers, parts: Parts) -> Vec<StatRow> {
    let gb = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
    let size = |[w, h]: [u32; 2]| format!("{w}X{h}");
    let (ms, c, pc) = (n.ms, &n.c, n.pc);
    let idle = (c[1] / 1e3).min(ms);
    let fps = 1e3 / ms.max(0.001);
    let small = |label: &str, value: String| StatRow::Metric { label: tr(label).to_owned(), value, color: theme::MUTED, bold: false, small: true };
    let mut groups: Vec<Vec<StatRow>> = Vec::new();
    if parts.fps {
        groups.push(vec![
            StatRow::Metric { label: tr("panel.metric.fps").to_owned(), value: format!("{fps:.1}"), color: theme::CYAN, bold: true, small: false },
            metric("panel.metric.frame_time", format!("{ms:.1} MS"), theme::TEXT),
            metric("panel.metric.longest_frame", format!("{:.0} MS", n.worst), theme::MUTED),
        ]);
    }
    if parts.game {
        groups.push(vec![metric("panel.metric.console", tr(n.console).to_owned(), theme::TEXT), metric("panel.metric.build", n.build.to_uppercase().chars().take(28).collect(), theme::MUTED)]);
    }
    if parts.picture {
        let mut group = Vec::new();
        if let Some(scene) = n.scene {
            group.push(metric("panel.metric.scene", size(scene), theme::TEXT));
        }
        let output = match n.hdr {
            Some(nits) => tr_format("panel.output.hdr_nits", &[&size(n.output), &nits]),
            None => size(n.output),
        };
        group.push(metric("panel.metric.output", output, theme::TEXT));
        group.push(n.upscaler.clone());
        group.push(n.framegen.clone());
        group.push(n.reflex.clone());
        let (rays, on) = n.rays;
        group.push(StatRow::Metric { label: tr("panel.metric.ray_tracing").to_owned(), value: tr(rays).to_owned(), color: if on { theme::PINK } else { theme::MUTED }, bold: on, small: false });
        groups.push(group);
    }
    if parts.gpu {
        // Draws skipped show in the warning colour.
        let dropped = if c[8] >= 1.0 { theme::CORAL } else { theme::MINT };
        groups.push(vec![
            metric("panel.metric.gpu_busy", format!("{:.1} MS", ms - idle), theme::TEXT),
            metric("panel.metric.gpu_wait", format!("{:.1} MS", c[3] / 1e3), theme::TEXT),
            metric("panel.metric.draws", format!("{:.0}", c[10]), theme::TEXT),
            metric("panel.metric.dropped", format!("{:.0}", c[8]), dropped),
        ]);
    }
    if parts.memory {
        // Video memory near its budget shows in the warning colour.
        let vram = if n.budget > 0 && n.used as f64 > n.budget as f64 * 0.85 { theme::CORAL } else { theme::TEXT };
        let label = if n.budget < n.windows_budget { "panel.metric.vram_limit" } else { "panel.metric.vram" };
        groups.push(vec![
            metric("panel.metric.game_ram", game_ram(n.working, n.private), theme::TEXT),
            metric(label, format!("{:.1}/{:.1} GB", gb(n.used), gb(n.budget)), vram),
            metric("panel.metric.shared_vram", format!("{:.1} GB", gb(n.shared)), theme::MUTED),
        ]);
    }
    if parts.cpu {
        // Little free memory shows in the note's colour.
        let free = if pc.free < (3u64 << 30) { theme::AMBER } else { theme::TEXT };
        groups.push(vec![
            metric("panel.metric.game_cpu", format!("{:.0}%", pc.cpu_game), theme::TEXT),
            metric("panel.metric.system_cpu", format!("{:.0}%", pc.cpu_pc), theme::TEXT),
            metric("panel.metric.free_ram", format!("{:.1}/{:.0} GB", gb(pc.free), gb(pc.total)), free),
            small("panel.metric.commit_left", format!("{:.1} GB", gb(pc.commit_left))),
            // Shaders the processor is still making: while there are any, stutter and
            // missing objects are the compiling, not the settings.
            {
                let making = crate::pipeline::making();
                if making > 0 {
                    metric("panel.metric.shaders", tr_format("panel.shaders.compiling", &[&making]), theme::AMBER)
                } else {
                    metric("panel.metric.shaders", tr("panel.shaders.ready").to_owned(), theme::MUTED)
                }
            },
        ]);
    }
    if parts.specs && !n.specs.is_empty() {
        groups.push(n.specs.iter().map(|line| StatRow::Line(line.chars().take(COLUMNS as usize).collect())).collect());
    }
    if parts.cost {
        groups.push(vec![small("panel.metric.panel_cost", tr_format("panel.cost.microseconds_per_frame", &[&format_args!("{:.0}", n.cost)]))]);
    }
    let mut out = Vec::new();
    for group in groups {
        if !out.is_empty() {
            out.push(StatRow::Divider);
        }
        out.extend(group);
    }
    out
}

/// The rows under the graphs, with them: the submitting thread's time a frame against
/// [`TARGET_US`], and the VRAM bar.
fn below(n: &Numbers, parts: Parts) -> Vec<StatRow> {
    let mut out = Vec::new();
    if !parts.graphs {
        return out;
    }
    if !n.submit.is_empty() {
        out.push(StatRow::Bar { name: tr("panel.bar.submit"), unit: Unit::Micros, pieces: n.submit.clone(), whole: TARGET_US * 3 / 2, mark: TARGET_US, over: true, hover: None });
    }
    if let Some(kinds) = &n.card {
        let pieces = pieces(kinds, n.used);
        let whole = pieces.iter().map(|p| p.amount).sum::<u64>().max(n.budget).max(n.used);
        out.push(StatRow::Bar { name: tr("panel.bar.vram"), unit: Unit::Bytes, pieces, whole, mark: n.budget, over: false, hover: None });
    }
    out
}

/// The numbers now. `c`: [`Counters`] per frame, `output` the picture's size.
#[allow(clippy::too_many_arguments)]
fn numbers(c: [f64; COUNTERS], ms: f64, worst: f64, cost: f64, pc: Pc, output: (u32, u32), host: &Host, parts: Parts) -> Numbers {
    // The RAM row: first the private memory in the PC's physical memory,
    // the number Task Manager shows (as the port source's panel does), in
    // place of the whole working set; the committed bytes after it.
    let (_, private) = process_memory();
    let working = super::private_resident();
    let ([budget, used, _, shared], windows_budget) = host.video_memory_with_windows_budget().unwrap_or_default();
    let console = match crate::console::current() {
        crate::console::Console::SeriesS => "panel.console.series_s",
        crate::console::Console::SeriesX => "panel.console.series_x",
    };
    let dlss = crate::streamline::upscaled_lately();
    let ray_mode = crate::hwrt::active_mode();
    let rays = (
        match ray_mode {
            crate::hwrt::Mode::Hardware => "panel.ray_tracing.hardware",
            crate::hwrt::Mode::Software => "panel.ray_tracing.software",
            crate::hwrt::Mode::Off => "panel.ray_tracing.off",
        },
        ray_mode != crate::hwrt::Mode::Off,
    );
    Numbers {
        ms,
        worst,
        cost,
        c,
        pc,
        working,
        private,
        budget,
        windows_budget,
        used,
        shared,
        card: crate::cardledger::on_card(),
        submit: Vec::new(),
        console,
        build: env!("DARNER_BUILD").to_owned(),
        scene: dlss.map(|(_, scene, ..)| scene),
        output: dlss.map_or([output.0, output.1], |(_, _, out, _)| out),
        upscaler: match (dlss, crate::streamline::host_upscaler()) {
            (None, Some((version, mode, upscaling))) => fsr_upscaler(&version, mode, upscaling),
            _ => upscaler(dlss.map(|(mode, _, _, preset)| (mode, preset))),
        },
        framegen: generated(1e3 / ms.max(0.001), crate::streamline::framegen_reading()),
        reflex: reflex_row(crate::streamline::reflex_reading()),
        hdr: crate::host::hdr_display_info().filter(|_| super::hdr_active()).map(|[_, max, _]| max.round() as u32),
        rays,
        specs: if parts.specs { super::specs::lines(host, COLUMNS as usize) } else { Vec::new() },
    }
}

/// The measures of the stats panel at a scale, in pixels.
#[derive(Clone, Copy)]
struct StatsMeasures {
    width: u32,
    pad: u32,
    /// The first row's top, and the room under the last.
    top: u32,
    bottom: u32,
    /// The rows' text and their step down, and the smaller rows'.
    face: u32,
    step: u32,
    small_face: u32,
    small_step: u32,
    /// A dividing line's room, and how far under the row above it lies.
    divider: u32,
    divider_at: u32,
    graph: u32,
    graph_gap: u32,
}

fn stats_measures(pct: u32) -> StatsMeasures {
    let lp = layout_scale(pct);
    StatsMeasures {
        width: s(STATS_WIDTH, lp),
        pad: s(10, lp),
        top: bar(pct) + s(7, lp),
        bottom: s(7, lp),
        face: text_px(12, pct),
        step: s(15, lp),
        small_face: text_px(10, pct),
        small_step: s(13, lp),
        divider: s(7, lp),
        divider_at: s(2, lp),
        graph: s(14, lp),
        graph_gap: s(4, lp),
    }
}

/// Where the stats panel's rows lie: the top of each row, of each graph and of each row under
/// the graphs, and the height of the box that holds them. The drawing and the size of what is
/// copied both come from here.
#[derive(Debug, PartialEq)]
struct StatsPlaces {
    rows: Vec<u32>,
    graphs: Vec<u32>,
    below: Vec<u32>,
    height: u32,
}

/// The ground of a time bar past the time a frame may take.
const OVER_BG: Rgb = (64, 22, 40);

/// How far down the next row lies after `row`.
fn row_step(m: &StatsMeasures, row: &StatRow) -> u32 {
    match row {
        StatRow::Metric { small: false, .. } => m.step,
        StatRow::Metric { small: true, .. } | StatRow::Line(_) => m.small_step,
        StatRow::Divider => m.divider,
        StatRow::Bar { .. } => m.graph + m.graph_gap,
    }
}

fn stats_places(rows: &[StatRow], graphs: bool, below: &[StatRow], pct: u32) -> StatsPlaces {
    let m = stats_measures(pct);
    let mut y = m.top;
    let mut tops = Vec::with_capacity(rows.len());
    for row in rows {
        tops.push(y);
        y += row_step(&m, row);
    }
    // A dividing line, unless the graphs and what is under them are all there is.
    if (graphs || !below.is_empty()) && !rows.is_empty() {
        y += m.divider;
    }
    let mut graph_tops = Vec::new();
    if graphs {
        for _ in 0..GRAPHS {
            graph_tops.push(y);
            y += m.graph + m.graph_gap;
        }
        y -= m.graph_gap;
        if !below.is_empty() {
            y += m.graph_gap;
        }
    }
    let mut below_tops = Vec::with_capacity(below.len());
    for row in below {
        below_tops.push(y);
        y += row_step(&m, row);
    }
    StatsPlaces { rows: tops, graphs: graph_tops, below: below_tops, height: y + m.bottom }
}

/// Draws `row` at `y` in a stats box `w` wide at `pct` percent.
fn draw_row(c: &mut Canvas, row: &StatRow, y: u32, w: u32, pct: u32) {
    let m = stats_measures(pct);
    let line = border(pct);
    let shade = shadow(pct);
    let (left, right) = (m.pad as i32, (w - m.pad) as i32);
    match row {
        StatRow::Metric { label, value, color, bold, small } => {
            let px = if *small { m.small_face } else { m.face };
            let name = if *small { theme::MUTED } else { theme::LABEL };
            c.text(left, y as i32, label, Face::mono(px, false), name, shade);
            // (A number too long for its row, as a long build name, is cut, not drawn over the name.)
            let room = right - left - c.text_width(label, Face::mono(px, false)) - c.text_width(" ", Face::mono(px, false));
            let value = c.fitted(value, Face::mono(px, *bold), room);
            c.text_right(right, y as i32, value, Face::mono(px, *bold), *color, shade);
        }
        StatRow::Line(text) => {
            let face = Face::mono(m.small_face, false);
            let text = c.fitted(text, face, right - left);
            c.text(left, y as i32, text, face, theme::MUTED, shade);
        }
        StatRow::Divider => c.fill_rect(m.pad, y + m.divider_at, w - m.pad, y + m.divider_at + line, theme::DIVIDER),
        StatRow::Bar { name, pieces, whole, mark, over, hover, .. } => {
            let (x0, x1) = (m.pad, w - m.pad);
            let whole = (*whole).max(1);
            let at_mark = x0 + (mark.min(&whole) * u64::from(x1 - x0) / whole) as u32;
            c.fill_rect(x0, y, x1, y + m.graph, theme::GRAPH_BG);
            if *over {
                c.fill_rect(at_mark, y, x1, y + m.graph, OVER_BG);
            }
            let face = Face::mono(text_px(9, pct), true);
            for (i, (piece, &(at, end))) in pieces.iter().zip(&spans(pieces, whole, x0, x1)).enumerate() {
                // A line of the background between two parts.
                let right = if end - at > 2 { end - line.max(1) } else { end };
                c.fill_rect(at, y, right, y + m.graph, piece.color);
                if c.text_width(piece.name, face) + 2 <= (right - at) as i32 {
                    c.text(at as i32 + 2, y as i32, piece.name, face, theme::BG, 0);
                }
                if *hover == Some(i) {
                    c.fill_rect(at, y + m.graph - 2 * line, right, y + m.graph, theme::TEXT);
                }
            }
            if *mark > 0 && (*over || *mark < whole) {
                c.fill_rect(at_mark, y, (at_mark + line).min(x1), y + m.graph, theme::TEXT);
            }
            // Its name in the right corner, on a patch of the bar's background; in the warning
            // colour when the bar is too short for its parts.
            let cut = pieces.iter().map(|p| p.amount).sum::<u64>() > whole;
            let patch = c.text_width(name, face).max(0) as u32 + 2 * line + 2;
            c.fill_rect(x1.saturating_sub(patch).max(x0), y, x1, y + (face.px + 2 * line).min(m.graph), theme::GRAPH_BG);
            c.text_right(x1 as i32 - 2, y as i32, name, face, if cut { theme::CORAL } else { theme::TEXT }, 0);
        }
    }
}

/// The stats panel's picture and how much of its height is drawn. `graphs`: the samples of
/// each graph, 0 to 1 of its scale, or none for a panel without graphs.
fn render_stats(rows: &[StatRow], graphs: Option<&[Vec<f32>]>, below: &[StatRow], pct: u32) -> Option<(Canvas, u32)> {
    let (w, most) = box_size(Kind::Stats, pct);
    let mut c = Canvas::new(w, most)?;
    let m = stats_measures(pct);
    let places = stats_places(rows, graphs.is_some(), below, pct);
    let height = places.height.min(most);
    let line = border(pct);

    c.clear(theme::BG);
    c.stroke_border(line, height, theme::BORDER);
    c.top_gradient_bar(w, bar(pct), theme::PINK, theme::CYAN);

    for (row, &y) in rows.iter().zip(&places.rows) {
        draw_row(&mut c, row, y, w, pct);
    }
    if let (Some(&first), false) = (places.graphs.first().or(places.below.first()), rows.is_empty()) {
        let at = first - m.divider + m.divider_at;
        c.fill_rect(m.pad, at, w - m.pad, at + line, theme::DIVIDER);
    }
    if let Some(history) = graphs {
        let (x0, x1) = (m.pad, w - m.pad);
        let across = x1 - x0;
        for (i, &top) in places.graphs.iter().enumerate() {
            c.fill_rect(x0, top, x1, top + m.graph, theme::GRAPH_BG);
            let samples = history.get(i).map_or(&[][..], Vec::as_slice);
            for dx in 0..across {
                // The newest on the right; the whole history across the graph, whatever its width.
                let back = ((across - 1 - dx) as usize * HISTORY) / across as usize;
                let Some(&value) = samples.len().checked_sub(1 + back).and_then(|k| samples.get(k)) else { continue };
                let high = (value.clamp(0.0, 1.0) * m.graph as f32).round() as u32;
                c.fill_rect(x0 + dx, top + m.graph - high, x0 + dx + 1, top + m.graph, GRAPH_COLOURS[i]);
            }
            // Its name in its corner, on a patch of the graph's background: the bars under it
            // are bright.
            let face = Face::mono(text_px(9, pct), true);
            let label = tr(GRAPH_NAMES[i]);
            let patch = c.text_width(label, face).max(0) as u32 + 2 * line + 2;
            c.fill_rect(x0, top, (x0 + patch).min(x1), top + (face.px + 2 * line).min(m.graph), theme::GRAPH_BG);
            c.text(x0 as i32 + 2, top as i32, label, face, theme::TEXT, 0);
        }
    }
    for (row, &y) in below.iter().zip(&places.below) {
        draw_row(&mut c, row, y, w, pct);
    }
    Some((c, height))
}

/// The bar under the graphs and its part under `mouse`, given in the box's own pixels: which
/// bar of `below`, counting bars only, and which part. `rows`, `graphs` and `below` as the box
/// is laid out at `pct` percent.
fn bar_hover(rows: &[StatRow], graphs: bool, below: &[StatRow], pct: u32, mouse: (u32, u32)) -> Option<(usize, usize)> {
    let m = stats_measures(pct);
    let places = stats_places(rows, graphs, below, pct);
    let bars = below.iter().zip(&places.below).filter_map(|(row, &top)| match row {
        StatRow::Bar { pieces, whole, .. } => Some((pieces, *whole, top)),
        _ => None,
    });
    bars.enumerate().find_map(|(i, (pieces, whole, top))| {
        if !(top..top + m.graph).contains(&mouse.1) {
            return None;
        }
        let part = spans(pieces, whole, m.pad, m.width - m.pad).iter().position(|&(at, end)| (at..end).contains(&mouse.0))?;
        Some((i, part))
    })
}

/// Whether the mouse pointer is shown: not while the game holds it to look around.
fn cursor_shown() -> bool {
    let mut info = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
    // SAFETY: a sized structure to fill.
    unsafe { GetCursorInfo(&mut info) != 0 && info.flags & CURSOR_SHOWING != 0 }
}

/// `below` with the part `hover` (which bar, counting bars only, which part) marked and its
/// line under its bar.
fn hovered(below: &[StatRow], hover: Option<(usize, usize)>) -> Vec<StatRow> {
    let mut out = Vec::with_capacity(below.len() + 1);
    let mut bars = 0;
    for row in below {
        let mut row = row.clone();
        let mut told = None;
        if let StatRow::Bar { pieces, unit, hover: mark, .. } = &mut row {
            if let Some((bar, part)) = hover
                && bar == bars
                && let Some(piece) = pieces.get(part)
            {
                *mark = Some(part);
                told = Some(detail(piece, *unit));
            }
            bars += 1;
        }
        out.push(row);
        out.extend(told);
    }
    out
}

/// The coloured bar along the top of a box.
fn bar(pct: u32) -> u32 {
    s(3, layout_scale(pct))
}

/// The measures of the notice and of the advisor: the text's left edge, its first line's top,
/// its size and its step down.
fn notice_measures(pct: u32) -> (u32, u32, u32, u32) {
    let lp = layout_scale(pct);
    (s(14, lp), bar(pct) + s(9, lp), text_px(13, pct), s(18, lp))
}

fn advisor_measures(pct: u32) -> (u32, u32, u32, u32) {
    let lp = layout_scale(pct);
    (s(14, lp), bar(pct) + s(8, lp), text_px(12, pct), s(17, lp))
}

/// The start's notice: its first line as a heading, each line cut at the box's columns.
fn render_notice(lines: &[String], kind: Kind, pct: u32) -> Option<Canvas> {
    let (w, h) = box_size(kind, pct);
    let columns = match kind {
        Kind::Notice(columns, _) => columns as usize,
        _ => NOTICE_COLUMNS as usize,
    };
    let mut c = Canvas::new(w, h)?;
    let (left, top, px, step) = notice_measures(pct);
    c.clear(theme::BG);
    c.stroke_border(border(pct), h, theme::BORDER);
    c.top_gradient_bar(w, bar(pct), theme::PINK, theme::CYAN);
    for (i, line) in lines.iter().enumerate() {
        let text: String = line.chars().take(columns).collect();
        let face = Face::mono(px, i == 0);
        let text = c.fitted(&text, face, (w - 2 * left) as i32);
        let color = if i == 0 { theme::CYAN } else { theme::TEXT };
        c.text(left as i32, (top + i as u32 * step) as i32, text, face, color, shadow(pct));
    }
    Some(c)
}

/// How an advisor's line is drawn: the headline, what limits, what helps, a note, the rest.
fn advice_look(index: usize, line: &str) -> (Rgb, bool) {
    if index == 0 {
        (theme::CYAN, true)
    } else if line.starts_with(tr("advisor.label.limit")) || line.starts_with(tr("advisor.label.also")) {
        (theme::CORAL, true)
    } else if line.trim_start().starts_with(tr("advisor.label.try")) {
        (theme::MINT, false)
    } else if line.starts_with(tr("advisor.label.note")) {
        (theme::AMBER, false)
    } else {
        (theme::MUTED, false)
    }
}

/// The height of an advisor of `lines` lines at `pct` percent.
fn advisor_height(lines: usize, pct: u32) -> u32 {
    let (_, top, _, step) = advisor_measures(pct);
    (top + lines.max(1) as u32 * step + s(6, layout_scale(pct))).min(box_size(Kind::Advisor, pct).1)
}

/// The advisor's picture and how much of its height is drawn: as high as its lines.
fn render_advisor(lines: &[String], pct: u32) -> Option<(Canvas, u32)> {
    let (w, most) = box_size(Kind::Advisor, pct);
    let mut c = Canvas::new(w, most)?;
    let (left, top, px, step) = advisor_measures(pct);
    let height = advisor_height(lines.len(), pct);
    c.clear(theme::BG);
    c.stroke_border(border(pct), height, theme::BORDER);
    c.top_gradient_bar(w, bar(pct), theme::PINK, theme::CYAN);
    for (i, line) in lines.iter().enumerate() {
        let (color, bold) = advice_look(i, line);
        let face = Face::mono(px, bold);
        let line = c.fitted(line, face, (w - 2 * left) as i32);
        c.text(left as i32, (top + i as u32 * step) as i32, line, face, color, shadow(pct));
    }
    Some((c, height))
}

/// The buffers of a box of that kind, format and scale.
struct Buffers {
    /// Painted as 8-bit RGBA with alpha for [`super::overlay`], not in `format`.
    blend: bool,
    format: DXGI_FORMAT,
    pct: u32,
    /// The size of the biggest picture ([`box_size`]), and the height of the one written last.
    width: u32,
    height: u32,
    drawn: u32,
    pitch: u32,
    uploads: Vec<(ID3D12Resource, *mut u8)>,
    card: ID3D12Resource,
    /// The upload written last.
    turn: usize,
    /// It is not in the card's buffer yet.
    fresh: bool,
}

// SAFETY: free-threaded resources, and memory only written under the presenter's lock.
unsafe impl Send for Buffers {}

impl Buffers {
    fn new(host: &Host, kind: Kind, format: DXGI_FORMAT, pct: u32) -> Option<Buffers> {
        Self::new_for(host, kind, format, pct, false)
    }

    fn new_for(host: &Host, kind: Kind, format: DXGI_FORMAT, pct: u32, blend: bool) -> Option<Buffers> {
        let (width, height) = box_size(kind, pct);
        let bytes_each = if blend { 4 } else { bpp(format)? };
        let pitch = (width * bytes_each).next_multiple_of(256);
        let bytes = u64::from(pitch) * u64::from(height);
        let uploads = (0..UPLOADS).map(|_| host.upload_buffer(bytes)).collect::<Option<Vec<_>>>()?;
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut card: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a buffer.
        unsafe {
            host.device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut card)
                .ok()?;
        }
        let card = card?;
        crate::cardledger::made(&host.device, &card, crate::cardledger::Kind::OtherLocal);
        Some(Buffers { blend, format, pct, width, height, drawn: height, pitch, uploads, card, turn: 0, fresh: false })
    }

    /// Writes the picture `canvas`, of the buffers' size, of which the first `drawn` rows are
    /// shown.
    fn write(&mut self, canvas: &Canvas, drawn: u32) {
        if (canvas.width, canvas.height) != (self.width, self.height) {
            return;
        }
        let picture = if self.blend { canvas.pack_see(self.pitch as usize, theme::BG) } else { canvas.pack(self.format, self.pitch as usize) };
        let Some(picture) = picture else { return };
        self.drawn = drawn.min(self.height);
        self.turn = (self.turn + 1) % UPLOADS;
        // SAFETY: a mapped upload buffer of the picture's size, which the card read a second or more ago.
        unsafe { std::ptr::copy_nonoverlapping(picture.as_ptr(), self.uploads[self.turn].1, picture.len()) };
        self.fresh = true;
    }

    /// Records the copy of the box onto `back` (of `width` x `height`, in the
    /// state to be copied into), its upper left corner at `at`.
    fn copy(&mut self, list: &ID3D12GraphicsCommandList, back: &ID3D12Resource, at: (u32, u32), (width, height): (u32, u32)) {
        let (w, h) = (self.width, self.drawn);
        if at.0 >= width || at.1 >= height {
            return;
        }
        // SAFETY: an open list and live resources; the box lies within both.
        unsafe {
            if std::mem::take(&mut self.fresh) {
                list.CopyResource(&self.card, &self.uploads[self.turn].0);
                crate::barstat::rb(list, &[transition(&self.card, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            }
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&self.card),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: self.format,
                            Width: self.width,
                            Height: self.height,
                            Depth: 1,
                            RowPitch: self.pitch,
                        },
                    },
                },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(back),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let part = D3D12_BOX { left: 0, top: 0, front: 0, right: w.min(width - at.0), bottom: h.min(height - at.1), back: 1 };
            crate::texcopy::region(crate::texcopy::Cause::Overlay, &to, &from, Some(&part));
            list.CopyTextureRegion(&to, at.0, at.1, 0, &from, Some(&part));
        }
    }
}

/// Where a box in a top corner lies (the left one, or the right with `right`): its margin
/// from the picture's edges, as far as it fits.
fn corner(pct: u32, (w, h): (u32, u32), (width, height): (u32, u32), (right, bottom): (bool, bool)) -> (u32, u32) {
    let margin = s(10, layout_scale(pct));
    (super::menu::hud_x(right, w, width, margin), super::menu::hud_y(bottom, h, height, margin))
}

/// The panel of a presenter.
pub(super) struct Panel {
    since: Instant,
    frames: u32,
    last: Instant,
    worst: f64,
    /// What this took since the last text.
    cost: Duration,
    before: Counters,
    /// The rows of the last text, whether the graphs are under them, and the rows under those.
    rows: Vec<StatRow>,
    graphs: bool,
    below: Vec<StatRow>,
    /// A text was made: there is something to show.
    made: bool,
    changed: bool,
    buffers: Option<Buffers>,
    failed: bool,
    /// The picture the failed buffers were for: a change of it tries again.
    failed_at: Option<(DXGI_FORMAT, u32)>,
    /// The picture's size, as the last draw had it.
    output: (u32, u32),
    /// The graphs' samples, 0 to 1 of their scales ([`GRAPHS`]).
    history: Vec<Vec<f32>>,
    /// The bar under the graphs the mouse is on, and its part; and `below` with it marked
    /// ([`hovered`]).
    hover: Option<(usize, usize)>,
    shown_below: Vec<StatRow>,
    /// The time bar's samples, smoothed ([`smoothed`]).
    times: Option<[f64; TIMES]>,
    /// [`cpu_times`] at the last text, and when.
    cpu: Option<((u64, u64, u64), Instant)>,
}

impl Panel {
    pub(super) fn new() -> Panel {
        watch_f3();
        let now = Instant::now();
        Panel {
            since: now,
            frames: 0,
            last: now,
            worst: 0.0,
            cost: Duration::ZERO,
            before: Counters::default(),
            rows: Vec::new(),
            graphs: false,
            below: Vec::new(),
            made: false,
            changed: false,
            buffers: None,
            failed: false,
            failed_at: None,
            output: (0, 0),
            history: vec![Vec::new(); GRAPHS],
            hover: None,
            shown_below: Vec::new(),
            times: None,
            cpu: None,
        }
    }

    /// The PC's numbers now, and a sample for each graph.
    fn sample(&mut self, fps: f64, host: &Host) -> Pc {
        let now = (cpu_times(), Instant::now());
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get()) as f64;
        let (cpu_game, cpu_pc) = match self.cpu.replace(now) {
            Some((before, at)) => cpu_percent(before, now.0, (now.1 - at).as_secs_f64(), cores),
            None => (0.0, 0.0),
        };
        let (free, total, commit_left) = pc_memory();
        let private = super::private_resident();
        let [budget, used, ..] = host.video_memory().unwrap_or_default();
        let ratio = |a: u64, b: u64| if b == 0 { 0.0 } else { a as f32 / b as f32 };
        let samples = [(fps / 60.0) as f32, (cpu_game / 100.0) as f32, ratio(private, total), ratio(used, budget)];
        for (graph, sample) in self.history.iter_mut().zip(samples) {
            if graph.len() == HISTORY {
                graph.remove(0);
            }
            graph.push(sample);
        }
        Pc { cpu_game, cpu_pc, free, total, commit_left }
    }

    /// A frame was presented; `line`: the counters go back to 0 right behind
    /// this call. (Not shown it asks for the key's state and no more.)
    pub(super) fn frame(&mut self, line: bool) {
        if let Some(kind) = flush_pressed() {
            crate::resource::ask_flush(kind);
        }
        if !shown().load(Ordering::Relaxed) {
            self.frames = 0;
            return;
        }
        let now = Instant::now();
        if self.frames == 0 {
            // Shown from here on, whatever the hidden gap was: a window
            // that keeps it in `since` and `last` prints the gap as a
            // frame time (the panel re-shown within a second printed
            // about a second a frame) and spreads the counters over it.
            (self.since, self.last, self.worst, self.before) = (now, now, 0.0, Counters::now());
            self.times = None;
        }
        self.frames += 1;
        self.worst = self.worst.max((now - self.last).as_secs_f64() * 1e3);
        self.last = now;
        let elapsed = now - self.since;
        if elapsed < EVERY && !(line && elapsed * 2 >= EVERY) {
            return;
        }
        let Some(host) = super::host() else { return };
        let frames = f64::from(self.frames);
        let counters = Counters::now();
        let c = counters.since(self.before, frames);
        self.before = counters;
        let cost = self.cost.as_secs_f64() * 1e6 / frames;
        let ms = elapsed.as_secs_f64() * 1e3 / frames;
        let pc = self.sample(1e3 / ms.max(0.001), host);
        let parts = parts();
        let mut numbers = numbers(c, ms, self.worst, cost, pc, self.output, host, parts);
        let times = smoothed(self.times, time_samples(&c, ms));
        self.times = Some(times);
        numbers.submit = time_pieces(&times);
        self.rows = rows(&numbers, parts);
        self.below = below(&numbers, parts);
        self.shown_below = hovered(&self.below, self.hover);
        self.graphs = parts.graphs;
        self.made = true;
        self.changed = true;
        (self.since, self.frames, self.worst) = (now, 0, 0.0);
        self.cost = now.elapsed();
    }

    /// Records the copy of the box onto `back`, a buffer of the swap chain of
    /// that size and format in the state to be copied into.
    pub(super) fn draw(
        &mut self,
        host: &Host,
        list: &HostList,
        back: &ID3D12Resource,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
    ) {
        // A failed making of the buffers gives up on this picture only: a
        // resize (or a format change) tries again.
        let pct = ui_scale(height);
        if self.failed && self.failed_at == Some((format, pct)) {
            return;
        }
        if !shown().load(Ordering::Relaxed) || !self.made || (self.rows.is_empty() && !self.graphs && self.below.is_empty()) {
            return;
        }
        let began = Instant::now();
        self.output = (width, height);
        // Not the title's: the frame recorder leaves it out.
        #[cfg(any(feature = "diagnostics", feature = "record"))]
        let _ours = crate::replay::record::unrecorded();
        // See-through (`DARNER_PANEL_SEE`): painted with alpha and blended.
        let solid = super::overlay::solid().filter(|_| super::overlay::takes(format));
        let blend = solid.is_some();
        if self.buffers.as_ref().is_none_or(|b| (b.format, b.pct, b.blend) != (format, pct, blend)) {
            // (What the card may still read stays: a picture's size changes once or twice in a run.)
            std::mem::forget(self.buffers.take());
            self.buffers = Buffers::new_for(host, Kind::Stats, format, pct, blend);
            self.failed = self.buffers.is_none();
            self.failed_at = self.failed.then_some((format, pct));
            self.changed = true;
        }
        let Some(buffers) = &mut self.buffers else { return };
        let right = (super::menu::hud_right().load(Ordering::Relaxed), super::menu::hud_bottom().load(Ordering::Relaxed));
        if self.below.iter().any(|r| matches!(r, StatRow::Bar { .. })) {
            let at = corner(pct, (buffers.width, buffers.drawn), (width, height), right);
            let hover = cursor_shown()
                .then(|| super::menu::cursor_on((width, height)))
                .flatten()
                .and_then(|(x, y)| Some((x.checked_sub(at.0)?, y.checked_sub(at.1)?)))
                .filter(|&(x, y)| x < buffers.width && y < buffers.drawn)
                .and_then(|mouse| bar_hover(&self.rows, self.graphs, &self.shown_below, pct, mouse));
            if hover != self.hover {
                self.hover = hover;
                self.shown_below = hovered(&self.below, hover);
                self.changed = true;
            }
        }
        if std::mem::take(&mut self.changed)
            && let Some((canvas, drawn)) = render_stats(&self.rows, self.graphs.then_some(&self.history[..]), &self.shown_below, pct)
        {
            buffers.write(&canvas, drawn);
        }
        let size = (buffers.width, buffers.drawn);
        let at = corner(pct, size, (width, height), right);
        match solid {
            Some(solid) => {
                // SAFETY: an open list and live buffers.
                unsafe {
                    if std::mem::take(&mut buffers.fresh) {
                        list.list.CopyResource(&buffers.card, &buffers.uploads[buffers.turn].0);
                        crate::barstat::rb(&list.list, &[transition(&buffers.card, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE)]);
                    }
                }
                if !super::overlay::draw(host, list, back, format, (width, height), &buffers.card, buffers.pitch, at, size, solid) {
                    // No pipeline: solid from the next frame on.
                    // SAFETY: plain variable change, read by this thread.
                    unsafe { std::env::remove_var("DARNER_PANEL_SEE") };
                    self.changed = true;
                }
            }
            None => buffers.copy(&list.list, back, at, (width, height)),
        }
        self.cost += began.elapsed();
    }
}

/// How long the start's notice stays.
const NOTICE_FOR: Duration = Duration::from_secs(30);
/// The longest notice line, in characters.
const NOTICE_COLUMNS: u32 = 52;

/// What this card does for frame generation, said at the top of the picture
/// for the first [`NOTICE_FOR`] of a run (`crate::streamline::notice`); in
/// every build, nothing without a notice.
pub(super) struct Notice {
    lines: Vec<String>,
    kind: Kind,
    since: Option<Instant>,
    buffers: Option<Buffers>,
    written: bool,
    done: bool,
}

impl Notice {
    pub(super) fn new() -> Notice {
        // The first start of a new darner.exe says first that it restarts by itself (menu.rs).
        let warmup = super::menu::warmup_seconds().map(super::menu::warmup_notice).unwrap_or_default();
        // What the start itself has to say comes before both, with an empty line after it.
        let mut start = crate::start_notice::lines();
        if !start.is_empty() {
            start.push(String::new());
        }
        let lines: Vec<String> =
            start.into_iter().chain(warmup).chain(crate::streamline::notice()).map(|l| l.to_ascii_uppercase()).collect();
        let columns = lines.iter().map(|l| l.chars().count() as u32).max().unwrap_or(0).min(NOTICE_COLUMNS);
        let kind = Kind::Notice(columns, lines.len() as u32);
        Notice { done: lines.is_empty(), lines, kind, since: None, buffers: None, written: false }
    }

    /// A notice of these lines, shown from its first draw for [`NOTICE_FOR`] (as the start's).
    pub(super) fn of(lines: &[&str]) -> Notice {
        let lines: Vec<String> = lines.iter().map(|l| l.to_ascii_uppercase()).collect();
        let columns = lines.iter().map(|l| l.chars().count() as u32).max().unwrap_or(0).min(NOTICE_COLUMNS);
        let kind = Kind::Notice(columns, lines.len() as u32);
        Notice { done: lines.is_empty(), lines, kind, since: None, buffers: None, written: false }
    }

    /// Records the copy of the notice onto `back` (as [`Panel::draw`]), at
    /// the top in the middle, while it is due.
    pub(super) fn draw(&mut self, host: &Host, list: &HostList, back: &ID3D12Resource, (width, height): (u32, u32), format: DXGI_FORMAT) {
        if self.done {
            return;
        }
        let since = *self.since.get_or_insert_with(Instant::now);
        if since.elapsed() > NOTICE_FOR {
            // (Its buffers stay: the card may still read them.)
            std::mem::forget(self.buffers.take());
            self.done = true;
            return;
        }
        #[cfg(any(feature = "diagnostics", feature = "record"))]
        let _ours = crate::replay::record::unrecorded();
        let pct = ui_scale(height);
        if self.buffers.as_ref().is_none_or(|b| (b.format, b.pct) != (format, pct)) {
            std::mem::forget(self.buffers.take());
            self.buffers = Buffers::new(host, self.kind, format, pct);
            self.written = false;
            if self.buffers.is_none() {
                self.done = true;
                return;
            }
        }
        let Some(buffers) = &mut self.buffers else { return };
        if !std::mem::replace(&mut self.written, true)
            && let Some(canvas) = render_notice(&self.lines, self.kind, pct)
        {
            buffers.write(&canvas, canvas.height);
        }
        let at = (width.saturating_sub(buffers.width) / 2, s(18, layout_scale(pct)));
        buffers.copy(&list.list, back, at, (width, height));
    }
}

/// Whether the performance explainer is shown (`DARNER_ADVISOR=1`; the settings menu's
/// "WHAT LIMITS FPS" changes it).
pub(super) fn advisor_shown() -> &'static AtomicBool {
    static SHOWN: OnceLock<AtomicBool> = OnceLock::new();
    SHOWN.get_or_init(|| AtomicBool::new(crate::switch::on("DARNER_ADVISOR")))
}

/// Whether the stats panel (F3) or the advisor (F2) is asked for: the window then shows the
/// pointer, as it does while F1 is open (the first start's automatic minute does not count).
pub fn panels_open() -> bool {
    shown().load(Ordering::Relaxed) || advisor_shown().load(Ordering::Relaxed)
}

/// The lines [`advice`] may fill; the first start's two ([`FIRST_START`]) come under them.
const ADVICE_LINES: usize = 7;
/// The longest line of the advisor, in characters.
#[cfg(test)]
const ADVICE_COLUMNS: usize = 68;

/// F2 was pressed since the last call, with one of our windows in front: the explainer is
/// shown or hidden.
fn f2_pressed() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_F2;
    static DOWN: AtomicBool = AtomicBool::new(false);
    // SAFETY: a plain query.
    let down = unsafe { GetAsyncKeyState(i32::from(VK_F2)) } < 0;
    if DOWN.swap(down, Ordering::Relaxed) || !down {
        return false;
    }
    let mut process = 0;
    // SAFETY: plain queries; room for the answer.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    process == std::process::id()
}

/// How long the explainer is shown on the first start of a build, whether it is asked for.
const FIRST_START_FOR: Duration = Duration::from_secs(60);
/// What it says then, below the advice.
const FIRST_START: [&str; 2] = [
    "advisor.status.first_start_duration",
    "advisor.status.keep_open",
];

/// Whether this is the first start of this build here: its mark
/// (`%LOCALAPPDATA%\darner\advisor-shown\<build>`) is written now, so the next start is not.
/// `DARNER_ADVISOR_FIRST=0`: never shown by itself.
fn first_start_of_build() -> bool {
    if std::env::var_os("DARNER_ADVISOR_FIRST").is_some_and(|v| v == "0") {
        return false;
    }
    // Under DARNER_HOME when it is set, as the settings file is (old tracker #171).
    let set = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(std::path::PathBuf::from);
    let Some(home) = set("DARNER_HOME").or_else(|| set("LOCALAPPDATA").map(|base| base.join("darner"))) else { return false };
    let build: String = env!("DARNER_BUILD").chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).collect();
    let mark = home.join("advisor-shown").join(build);
    if mark.exists() {
        return false;
    }
    let _ = std::fs::create_dir_all(mark.parent().unwrap_or(&mark));
    // (Unwritten, it is shown again at the next start: no harm.)
    let _ = std::fs::write(&mark, "the performance explainer was shown on this build's first start\r\n");
    true
}

/// What a half second of play said, for [`advice`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Sample {
    fps: f64,
    /// A frame's time, the card's busy part of it and the submitting thread's wait for the card.
    ms: f64,
    gpu_ms: f64,
    wait_ms: f64,
    /// Pipelines being made, and draws a frame skipped for want of one.
    making: u64,
    dropped: f64,
    /// Local GPU memory in use, Darner's effective limit, and the DXGI budget, in GB.
    vram: f64,
    budget: f64,
    windows_budget: f64,
    /// The frame rate cap (0: none), ray tracing, the upscaler's mode, frame generation's factor.
    cap: f64,
    rays: bool,
    dlss: Option<&'static str>,
    framegen: u32,
    /// What Windows can still promise (RAM plus page file), in GB; `None`: not known.
    commit_left: Option<f64>,
    /// The PC's memory shared with the card: in use and Windows' budget for it, in GB.
    shared: f64,
    shared_budget: f64,
    /// Desktop memory below what its sticks are made for (XMP/EXPO off): (running, made for)
    /// in MT/s ([`super::specs::ram_below_rating`]).
    ram_slow: Option<(u32, u32)>,
}

/// At this share of its budget the memory shared with the card is called nearly full: on a
/// 16 GB PC Windows gives it about 8 GB, and buffers there failed with 0x8007000E from 7.4 GB on
/// (#70, 2026-12-02), with commit far from its limit.
const SHARED_FULL: f64 = 0.9;

/// Under this much RAM + page file left (GB), the advisor says so first: allocations start to
/// fail there and the run ends (logs of 2026-12-02: 0.2 to 0.3 GB left with 5.7 GB of
/// RAM free, a fixed page file, then 0x8007000E and a lost copy of title memory).
const COMMIT_LEFT_LOW_GB: f64 = 2.0;

/// The explainer's lines for `s`: a headline, then each cause with what helps.
fn advice(s: &Sample) -> Vec<String> {
    let mut out = vec![tr_format("advisor.status.frame_time", &[&format_args!("{:.0}", s.fps), &format_args!("{:.1}", s.ms)])];
    let mut add = |what: String, help: &str| {
        if out.len() + 2 <= ADVICE_LINES {
            out.push(what);
            out.push(format!("  {} {}", tr("advisor.label.try"), tr(help)));
        }
    };
    let capped = s.cap > 0.0 && s.fps >= s.cap * 0.95;
    // Waits for the card count only while it is busy half the frame or more: copying back
    // waits for the card to finish what it reads, and on a fast card at the lowest resolution
    // (RTX 3080 Ti, 18 ms busy of 61) that said "your GPU is fully busy" with the CPU the limit.
    let gpu = s.gpu_ms >= s.ms * 0.85 || (s.wait_ms >= s.ms * 0.25 && s.gpu_ms >= s.ms * 0.5);
    let gpu_help = if s.rays {
        "advisor.help.ray_tracing"
    } else if matches!(s.dlss, Some("quality" | "dlaa") | None) {
        "advisor.help.reduce_dlss_quality"
    } else if s.framegen < 2 {
        "advisor.help.enable_frame_generation"
    } else {
        "advisor.help.reduce_resolution_or_dlss"
    };
    if let Some(left) = s.commit_left.filter(|&left| left < COMMIT_LEFT_LOW_GB) {
        add(
            tr_format("advisor.warning.windows_commit", &[&format_args!("{left:.1}")]),
            // (#70: a full drive stops the page file growing; freeing ~30 GB ended the crashes.)
            "advisor.help.free_page_file_space",
        );
    }
    if s.shared_budget > 0.0 && s.shared >= s.shared_budget * SHARED_FULL {
        add(
            tr_format(
                "advisor.warning.gpu_shared_memory",
                &[&format_args!("{:.1}", s.shared), &format_args!("{:.1}", s.shared_budget)],
            ),
            "advisor.help.reduce_texture_quality_or_frame_generation",
        );
    }
    let gpu_line = |lead: &str| tr_format(
        "advisor.status.gpu_busy",
        &[&tr(lead), &format_args!("{:.0}", s.gpu_ms), &format_args!("{:.0}", s.ms)],
    );
    if s.making > 0 {
        // The processor is making them: what it says of the CPU then is the compiling.
        add(
            tr_format("advisor.limit.compiling_shaders", &[&s.making]),
            "advisor.help.precompile_shaders",
        );
        if gpu {
            add(gpu_line("advisor.label.also"), gpu_help);
        }
    } else if capped {
        add(
            tr_format("advisor.limit.frame_rate_cap", &[&format_args!("{:.0}", s.cap)]),
            "advisor.help.raise_frame_rate_cap",
        );
    } else if gpu {
        add(gpu_line("advisor.label.limit"), gpu_help);
    } else {
        let help = if s.framegen < 2 {
            "advisor.help.enable_frame_generation_if_cpu_bound"
        } else {
            "advisor.help.close_background_apps_if_cpu_bound"
        };
        let idle = (s.ms - s.gpu_ms).max(0.0);
        add(
            tr_format("advisor.limit.cpu_busy", &[&format_args!("{idle:.0}"), &format_args!("{:.0}", s.ms)]),
            help,
        );
    }
    if let Some((running, made_for)) = s.ram_slow {
        // The copies to and from the card run at the memory's speed (#suggestions: 2-3 fps).
        add(tr_format("advisor.note.ram_below_xmp", &[&running, &made_for]), "advisor.help.enable_xmp");
    }
    if s.windows_budget > 0.0 && s.vram >= s.windows_budget * 0.97 {
        add(
            tr_format(
                "advisor.status.windows_vram_budget",
                &[&format_args!("{:.1}", s.vram), &format_args!("{:.1}", s.windows_budget)],
            ),
            "advisor.help.reduce_textures_or_close_gpu_apps",
        );
    } else if s.budget > 0.0 && s.budget < s.windows_budget && s.vram >= s.budget * 0.97 {
        add(
            tr_format(
                "advisor.status.darner_vram_limit",
                &[&format_args!("{:.1}", s.vram), &format_args!("{:.1}", s.budget)],
            ),
            "advisor.help.adjust_vram_limit",
        );
    }
    if s.making == 0 && s.dropped >= 1.0 {
        add(
            tr_format("advisor.note.skipped_draws", &[&format_args!("{:.0}", s.dropped)]),
            "advisor.help.wait_for_shader_support",
        );
    }
    out
}

/// The explainer at the top in the middle (`DARNER_ADVISOR=1`, or F1): what limits the frame
/// rate now (shaders being made, video memory, the card, the processor or the cap) and what
/// helps, made again twice a second from the stats panel's counters.
pub(super) struct Advisor {
    since: Instant,
    frames: u32,
    before: Counters,
    lines: Vec<String>,
    changed: bool,
    buffers: Option<Buffers>,
    failed: bool,
    /// The first start of this build ([`first_start_of_build`]): shown for [`FIRST_START_FOR`]
    /// from when it is first drawn, whether it is asked for.
    first: bool,
    first_since: Option<Instant>,
}

impl Advisor {
    /// Whether it is shown now: asked for, or the first start's minute.
    fn on(&self) -> bool {
        advisor_shown().load(Ordering::Relaxed) || self.first
    }

    pub(super) fn new() -> Advisor {
        // Read (and logged) at the start, for the F2 note and for logs sent in.
        let _ = super::specs::ram_below_rating();
        Advisor {
            since: Instant::now(),
            frames: 0,
            before: Counters::default(),
            lines: Vec::new(),
            changed: false,
            buffers: None,
            failed: false,
            first: first_start_of_build(),
            first_since: None,
        }
    }

    /// A frame was presented.
    pub(super) fn frame(&mut self) {
        if f2_pressed() {
            // On during the first start's minute: kept on. Off: off, that minute too.
            let on = !self.on();
            advisor_shown().store(on, Ordering::Relaxed);
            self.first = false;
            self.changed = true;
        }
        if self.first_since.is_some_and(|at| at.elapsed() >= FIRST_START_FOR) {
            self.first = false;
            self.changed = true;
        }
        if !self.on() {
            self.frames = 0;
            return;
        }
        let now = Instant::now();
        if self.frames == 0 {
            (self.since, self.before) = (now, Counters::now());
        }
        self.frames += 1;
        let elapsed = now - self.since;
        if elapsed < EVERY || self.frames < 2 {
            return;
        }
        let Some(host) = super::host() else { return };
        let frames = f64::from(self.frames - 1);
        let counters = Counters::now();
        let c = counters.since(self.before, frames);
        self.before = counters;
        let ms = elapsed.as_secs_f64() * 1e3 / frames;
        let ([budget, used, shared_budget, shared], windows_budget) = host.video_memory_with_windows_budget().unwrap_or_default();
        let gb = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
        let dlss = crate::streamline::upscaled_lately().map(|(mode, ..)| mode);
        let dlss = dlss.and_then(|m| {
            ["quality", "balanced", "performance", "ultraperformance", "dlaa"].into_iter().find(|k| m.eq_ignore_ascii_case(k))
        });
        let cap = std::env::var("DARNER_MENU_FPS").ok().and_then(|v| v.parse::<f64>().ok()).filter(|&c| c < 1000.0);
        let sample = Sample {
            fps: 1e3 / ms.max(0.001),
            ms,
            gpu_ms: ms - (c[1] / 1e3).min(ms),
            wait_ms: c[3] / 1e3,
            making: crate::pipeline::making(),
            dropped: c[8],
            vram: gb(used),
            budget: gb(budget),
            windows_budget: gb(windows_budget),
            cap: cap.unwrap_or(0.0),
            rays: std::env::var_os("DARNER_BVH_BUILDER").is_some_and(|v| v == "1"),
            dlss,
            framegen: crate::streamline::shown_per_frame(),
            commit_left: Some(gb(pc_memory().2)),
            shared: gb(shared),
            shared_budget: gb(shared_budget),
            ram_slow: super::specs::ram_below_rating(),
        };
        self.lines = advice(&sample);
        self.changed = true;
        (self.since, self.frames) = (now, 1);
    }

    /// Records the copy of the box onto `back` (as [`Panel::draw`]), at the top in the middle;
    /// not while the start's notice has that place.
    pub(super) fn draw(
        &mut self,
        host: &Host,
        list: &HostList,
        back: &ID3D12Resource,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
        notice: bool,
    ) {
        if notice || !self.on() || self.lines.is_empty() || self.failed {
            return;
        }
        if self.first && self.first_since.is_none() {
            self.first_since = Some(Instant::now());
        }
        #[cfg(any(feature = "diagnostics", feature = "record"))]
        let _ours = crate::replay::record::unrecorded();
        let pct = ui_scale(height);
        if self.buffers.as_ref().is_none_or(|b| (b.format, b.pct) != (format, pct)) {
            std::mem::forget(self.buffers.take());
            self.buffers = Buffers::new(host, Kind::Advisor, format, pct);
            self.failed = self.buffers.is_none();
            self.changed = true;
        }
        let Some(buffers) = &mut self.buffers else { return };
        if std::mem::take(&mut self.changed) {
            let mut lines = self.lines.clone();
            lines.truncate(ADVICE_LINES);
            if self.first && !advisor_shown().load(Ordering::Relaxed) {
                lines.extend(FIRST_START.map(|line| tr(line).to_owned()));
            }
            if let Some((canvas, drawn)) = render_advisor(&lines, pct) {
                buffers.write(&canvas, drawn);
            }
        }
        let at = (width.saturating_sub(buffers.width) / 2, s(10, layout_scale(pct)).min(height.saturating_sub(buffers.drawn)));
        buffers.copy(&list.list, back, at, (width, height));
    }
}

impl Notice {
    /// Whether the start's notice is still due.
    pub(super) fn showing(&self) -> bool {
        !self.done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The scales a box is checked at: the override's least, the limits, 100%, and 1080 and
    /// 1440 lines.
    const SCALES: [u32; 6] = [50, 95, 100, 117, 156, 275];

    /// A panel re-shown within a second starts its window over: the hidden
    /// gap is not a frame time (`LONGEST` printed about a second), and the
    /// counters are not spread over it.
    #[test]
    fn a_re_shown_panel_starts_its_window_over() {
        let was = shown().load(Ordering::Relaxed);
        shown().store(true, Ordering::Relaxed);
        let mut p = Panel::new();
        p.frame(false);
        // Hidden again, its window frozen where the hide caught it.
        shown().store(false, Ordering::Relaxed);
        p.frame(false);
        p.last -= Duration::from_millis(800);
        p.since -= Duration::from_millis(800);
        // Re-shown within the second: the window starts over.
        shown().store(true, Ordering::Relaxed);
        p.frame(false);
        assert_eq!(p.worst, 0.0, "the hidden gap became a frame time");
        assert_eq!(p.frames, 1);
        shown().store(was, Ordering::Relaxed);
    }

    /// Every character the rows use is drawn, and as wide as every other: names and numbers
    /// line up, and a line's width is its characters' count.
    #[test]
    fn characters_are_drawn_and_line_up() {
        let used: Vec<u8> = (b'0'..=b'9').chain(b'A'..=b'Z').chain(*b"./-%:()+,").collect();
        let mut c = Canvas::new(64, 64).expect("a canvas");
        for pct in SCALES {
            let face = Face::mono(stats_measures(pct).face, false);
            let wide = c.text_width("0", face);
            assert!(wide > 0);
            for &ch in &used {
                let text = (ch as char).to_string();
                assert_eq!(c.text_width(&text, face), wide, "{text} at {pct}%");
                c.clear(theme::BG);
                c.text(8, 8, &text, face, theme::TEXT, 0);
                assert!((0..64).any(|x| (0..64).any(|y| c.pixel(x, y) != theme::BG)), "{text} is not drawn at {pct}%");
            }
            let room = c.text_width("预编译", face);
            assert_eq!(c.fitted("预编译线程数", face, room), "预编译");
        }
    }

    fn label_and_value(row: &StatRow) -> (&str, &str) {
        match row {
            StatRow::Metric { label, value, .. } => (label, value),
            other => panic!("not a metric: {other:?}"),
        }
    }

    /// The frame generation row says what is shown.
    #[test]
    fn generated_frames_are_told() {
        use crate::streamline::FramegenReading::*;
        let told = |fps: f64, reading| {
            let row = generated(fps, reading);
            let (label, value) = label_and_value(&row);
            format!("{label}: {value}")
        };
        assert_eq!(told(27.5, Off), "FRAME GEN: OFF");
        assert_eq!(told(27.5, Dlss(None)), "FRAME GEN: WAITING FOR PRESENT");
        assert_eq!(told(27.5, Dlss(Some(0))), "FRAME GEN 0X: SHOWN 0.0 FPS");
        assert_eq!(told(27.5, Dlss(Some(1))), "FRAME GEN 1X: SHOWN 27.5 FPS");
        assert_eq!(told(27.5, Dlss(Some(2))), "FRAME GEN 2X: SHOWN 55.0 FPS");
        assert_eq!(told(27.5, Fsr(Some("4.0.2".to_owned()))), "FSR 4.0.2 FRAME GEN: TARGET 2X");
        assert_eq!(told(27.5, Fsr(None)), "FSR FRAME GEN: TARGET 2X");
        assert_eq!(told(27.5, FsrOffHdr), "FSR FRAME GEN: OFF (HDR)");
        rows_fit(&[generated(999.9, Dlss(Some(6))), generated(27.5, Dlss(None)), generated(27.5, Fsr(Some("3.1.6".to_owned()))), generated(27.5, FsrOffHdr)]);
    }

    /// The NVIDIA Reflex row tells whether Reflex is off, on, or boost (with latency) and fits.
    #[test]
    fn reflex_status_is_told() {
        use crate::streamline::{ReflexMode, ReflexReading};
        assert_eq!(label_and_value(&reflex_row(ReflexReading::Off)), ("REFLEX", "OFF"));
        assert_eq!(
            label_and_value(&reflex_row(ReflexReading::Active { mode: ReflexMode::On, latency_us: None })),
            ("REFLEX", "ON")
        );
        assert_eq!(
            label_and_value(&reflex_row(ReflexReading::Active { mode: ReflexMode::On, latency_us: Some(12_400) })),
            ("REFLEX", "ON  12.4 MS")
        );
        assert_eq!(
            label_and_value(&reflex_row(ReflexReading::Active { mode: ReflexMode::Boost, latency_us: Some(18_700) })),
            ("REFLEX", "ON + BOOST  18.7 MS")
        );
        rows_fit(&[
            reflex_row(ReflexReading::Off),
            reflex_row(ReflexReading::Active { mode: ReflexMode::On, latency_us: None }),
            reflex_row(ReflexReading::Active { mode: ReflexMode::Boost, latency_us: Some(999_900) }),
        ]);
    }

    /// The upscaling row names DLSS's mode and preset, and fits the box.
    #[test]
    fn the_upscaler_is_told() {
        assert_eq!(label_and_value(&upscaler(Some(("quality", Some('K'))))), ("DLSS", "QUALITY  PRESET K"));
        assert_eq!(label_and_value(&upscaler(Some(("ultra performance", None)))), ("DLSS", "ULTRA PERFORMANCE"));
        assert_eq!(label_and_value(&upscaler(None)), ("DLSS", "OFF  THE TITLE UPSCALES"));
        rows_fit(&[upscaler(Some(("ultra performance", Some('M')))), upscaler(None)]);
        use crate::streamline::Mode;
        assert_eq!(label_and_value(&fsr_upscaler("4.1.2", Some(Mode::Quality), true)), ("FSR", "4.1.2  QUALITY"));
        assert_eq!(label_and_value(&fsr_upscaler("4.1.2", Some(Mode::Dlaa), true)), ("FSR", "4.1.2  NATIVE"));
        assert_eq!(label_and_value(&fsr_upscaler("3.1.6", None, true)), ("FSR", "3.1.6"));
        assert_eq!(label_and_value(&fsr_upscaler("4.1.2", Some(Mode::Quality), false)), ("FSR", "4.1.2  IDLE"));
        rows_fit(&[fsr_upscaler("4.1.2", Some(Mode::UltraPerformance), true)]);
    }

    /// GAME RAM shows the working set first and the committed memory after it.
    #[test]
    fn game_ram_shows_the_working_set() {
        assert_eq!(game_ram(12 << 30, 19 << 30), "12.0 GB (19.0 COMMITTED)");
        rows_fit(&[metric("panel.metric.game_ram", game_ram(99 << 30, 999 << 30), theme::TEXT)]);
    }

    /// Each row's name and number lie beside each other inside the box, with a space
    /// between, at every scale.
    fn rows_fit(rows: &[StatRow]) {
        let mut c = Canvas::new(8, 8).expect("a canvas");
        for pct in SCALES {
            let m = stats_measures(pct);
            let room = (m.width - 2 * m.pad) as i32;
            for row in rows {
                match row {
                    StatRow::Metric { label, value, bold, small, .. } => {
                        let px = if *small { m.small_face } else { m.face };
                        let gap = c.text_width(" ", Face::mono(px, false));
                        let wide = c.text_width(label, Face::mono(px, false)) + gap + c.text_width(value, Face::mono(px, *bold));
                        assert!(wide <= room, "{label} {value}: {wide} of {room} pixels at {pct}%");
                    }
                    StatRow::Line(text) => {
                        let wide = c.text_width(text, Face::mono(m.small_face, false));
                        assert!(wide <= room, "{text}: {wide} of {room} pixels at {pct}%");
                    }
                    StatRow::Divider | StatRow::Bar { .. } => {}
                }
            }
        }
    }

    /// The fullest panel: every number as long as it gets.
    fn fullest() -> Numbers {
        let mut c = [0.0; COUNTERS];
        (c[1], c[3], c[8], c[10]) = (1.0e6, 9_999_900.0, 99_999.0, 999_999.0);
        Numbers {
            ms: 9999.9,
            worst: 99_999.0,
            cost: 99_999.0,
            c,
            pc: Pc { cpu_game: 100.0, cpu_pc: 100.0, free: 127 << 30, total: 128 << 30, commit_left: 199 << 30 },
            working: 99 << 30,
            private: 999 << 30,
            budget: 48 << 30,
            windows_budget: 48 << 30,
            used: 47 << 30,
            shared: 99 << 30,
            card: Some(vec![
                (CardKind::TextureBlockUsed, 12 << 30, 99_999),
                (CardKind::RenderTarget, 9 << 30, 99_999),
                (CardKind::BufferCopy, 8 << 30, 99_999),
                (CardKind::AccelStructure, 6 << 30, 99_999),
                (CardKind::DepthTarget, 3 << 30, 99_999),
                (CardKind::UavTexture, 2 << 30, 99_999),
                (CardKind::Scratch, 1 << 30, 99_999),
                (CardKind::SwapChain, 1 << 30, 99_999),
                (CardKind::Window, 1 << 30, 99_999),
                (CardKind::TextureBlockSpare, 1 << 30, 99_999),
                (CardKind::Indirect, 50 << 20, 99_999),
            ]),
            submit: time_pieces(&std::array::from_fn(|i| 9_000.0 * (i + 1) as f64)),
            console: "panel.console.series_x",
            build: "v2026.11.30.01-123-and-more-than-fits".to_owned(),
            scene: Some([3840, 2160]),
            output: [7680, 4320],
            upscaler: upscaler(Some(("ultra performance", Some('M')))),
            framegen: generated(999.9, crate::streamline::FramegenReading::Dlss(Some(6))),
            reflex: reflex_row(crate::streamline::ReflexReading::Active { mode: crate::streamline::ReflexMode::Boost, latency_us: Some(99_900) }),
            hdr: Some(400),
            rays: ("panel.ray_tracing.hardware", true),
            specs: vec!["W".repeat(COLUMNS as usize + 5); 4],
        }
    }

    const ALL: Parts = Parts { fps: true, game: true, picture: true, gpu: true, memory: true, cpu: true, specs: true, cost: true, graphs: true };
    const NONE: Parts = Parts { fps: false, game: false, picture: false, gpu: false, memory: false, cpu: false, specs: false, cost: false, graphs: false };

    /// Every part shows its rows, and only while it is on; a line lies between two parts,
    /// never first or last.
    #[test]
    fn the_parts_shown_make_the_rows() {
        let n = fullest();
        let labels = |parts: Parts| -> Vec<String> {
            rows(&n, parts)
                .iter()
                .map(|r| match r {
                    StatRow::Metric { label, .. } => label.clone(),
                    StatRow::Line(text) => format!("LINE {}", text.len()),
                    StatRow::Divider => "-".to_owned(),
                    StatRow::Bar { .. } => "BAR".to_owned(),
                })
                .collect()
        };
        assert!(labels(NONE).is_empty());
        assert_eq!(labels(Parts { fps: true, ..NONE }), ["FPS", "FRAME", "LONGEST"]);
        assert_eq!(labels(Parts { game: true, ..NONE }), ["CONSOLE", "BUILD"]);
        assert_eq!(labels(Parts { picture: true, ..NONE }), ["SCENE", "OUTPUT", "DLSS", "FRAME GEN 6X", "REFLEX", "RAY TRACING"]);
        assert_eq!(labels(Parts { gpu: true, ..NONE }), ["GPU BUSY", "WAITS FOR GPU", "DRAWS", "DROPPED"]);
        assert_eq!(labels(Parts { memory: true, ..NONE }), ["GAME RAM", "VRAM", "SHARED"]);
        // The VRAM bar is under the graphs, with them, and not without the card ledger.
        let names = |rows: &[StatRow]| rows.iter().map(|r| match r {
            StatRow::Bar { name, .. } => *name,
            _ => "?",
        }).collect::<Vec<_>>();
        assert_eq!(names(&below(&n, Parts { graphs: true, ..NONE })), ["SUBMIT", "VRAM"]);
        assert_eq!(names(&below(&Numbers { submit: Vec::new(), ..fullest() }, ALL)), ["VRAM"]);
        assert!(below(&n, Parts { graphs: false, ..ALL }).is_empty());
        assert_eq!(names(&below(&Numbers { card: None, ..fullest() }, ALL)), ["SUBMIT"]);
        assert_eq!(labels(Parts { cpu: true, ..NONE }), ["CPU GAME", "CPU PC", "FREE RAM", "RAM + PAGE FILE LEFT", "SHADERS"]);
        assert_eq!(labels(Parts { specs: true, ..NONE }), ["LINE 40"; 4]);
        assert_eq!(labels(Parts { cost: true, ..NONE }), ["THIS PANEL"]);
        assert_eq!(labels(Parts { fps: true, cost: true, ..NONE }), ["FPS", "FRAME", "LONGEST", "-", "THIS PANEL"]);
        let all = labels(ALL);
        assert_eq!(all.iter().filter(|l| *l == "-").count(), 7);
        assert!(all.first().is_some_and(|l| l != "-") && all.last().is_some_and(|l| l != "-"));
        // Without DLSS there is no scene's size, and the size shown is the picture's.
        let plain = rows(&Numbers { scene: None, output: [1920, 1080], hdr: None, ..fullest() }, Parts { picture: true, ..NONE });
        assert_eq!(label_and_value(&plain[0]), ("OUTPUT", "1920X1080"));
        let hdr = rows(&Numbers { scene: None, output: [1920, 1080], ..fullest() }, Parts { picture: true, ..NONE });
        assert_eq!(label_and_value(&hdr[0]), ("OUTPUT", "1920X1080  HDR 400 NITS"));
        // What is wrong shows in the warning colours.
        let colour = |rows: &[StatRow], name: &str| rows.iter().find_map(|r| matches!(r, StatRow::Metric { label, .. } if label == name).then(|| match r {
            StatRow::Metric { color, .. } => *color,
            _ => unreachable!(),
        }));
        let full = rows(&n, ALL);
        assert_eq!(colour(&full, "DROPPED"), Some(theme::CORAL));
        assert_eq!(colour(&full, "VRAM"), Some(theme::CORAL));
        let limited = rows(&Numbers { budget: 32 << 30, ..fullest() }, Parts { memory: true, ..NONE });
        assert_eq!(label_and_value(&limited[1]), ("VRAM LIMIT", "47.0/32.0 GB"));
        assert_eq!(colour(&limited, "VRAM LIMIT"), Some(theme::CORAL));
        let calm = rows(&Numbers { c: [0.0; COUNTERS], used: 4 << 30, pc: Pc { free: 1 << 30, ..n.pc }, ..fullest() }, ALL);
        assert_eq!(colour(&calm, "DROPPED"), Some(theme::MINT));
        assert_eq!(colour(&calm, "VRAM"), Some(theme::TEXT));
        assert_eq!(colour(&calm, "FREE RAM"), Some(theme::AMBER));
    }

    /// The VRAM bar: kinds of one short name together, what DXGI says past the ledger as
    /// DRV, largest first, the small ones joined at the end.
    #[test]
    fn the_vram_bar_goes_largest_first() {
        let names = |p: &[Piece]| p.iter().map(|p| (p.name, p.amount >> 20, p.count)).collect::<Vec<_>>();
        let kinds = [
            (CardKind::RenderTarget, 1 << 30, 30),
            (CardKind::TextureBlockUsed, 3 << 30, 900),
            (CardKind::BufferCopy, 300 << 20, 40),
            (CardKind::BufferCopyMapped, 200 << 20, 2),
            (CardKind::Indirect, 60 << 20, 5),
            (CardKind::OtherLocal, 150 << 20, 7),
            (CardKind::Scratch, 0, 0),
        ];
        let used = (5 << 30) + (10 << 20);
        let p = pieces(&kinds, used);
        assert_eq!(
            names(&p),
            [("TEX", 3072, Some(900)), ("RT", 1024, Some(30)), ("BUF", 500, Some(42)), (DRIVER, 324, None), (OTHER, 210, Some(12))]
        );
        assert_eq!(p.iter().map(|p| p.amount).sum::<u64>(), used);
        // A ledger past DXGI's figure gives no DRV.
        assert!(pieces(&kinds, 1 << 30).iter().all(|p| p.name != DRIVER));
        assert_eq!(label_and_value(&detail(&p[1], Unit::Bytes)), ("RENDER TARGETS", "1.00 GB (30)"));
        assert_eq!(label_and_value(&detail(&p[3], Unit::Bytes)), (tr(DRIVER_NAME), "0.32 GB"));
    }

    /// The submitting thread's parts of a frame: from the split's counters (nanoseconds) to
    /// microseconds, what is outside submissions as the rest of the frame; largest first,
    /// the small ones at the end.
    #[test]
    fn the_time_bars_go_largest_first() {
        let mut c = [0.0; COUNTERS];
        c[SPLIT_AT + 2] = 20e6;
        c[SPLIT_AT + 4] = 6e6;
        c[SPLIT_AT + 14] = 1e6;
        c[SPLIT_AT + 15] = 2e6;
        c[SPLIT_AT + 3] = 0.2e6;
        c[AFTER_AT] = 0.1e6;
        let t = time_samples(&c, 40.0);
        let told = |p: &[Piece]| p.iter().map(|p| (p.name, p.amount)).collect::<Vec<_>>();
        assert_eq!(told(&time_pieces(&t)), [("STP", 20_000), ("OUT", 10_700), ("CPY", 6_000), ("HEP", 3_000), (OTHER, 300)]);
        // A frame shorter than the split's sum leaves nothing outside.
        assert_eq!(time_samples(&c, 20.0)[STAGES.len() + 1], 0.0);
        // A peak moves the bars a quarter of the way.
        let calm = [1_000.0; TIMES];
        assert_eq!(smoothed(None, calm), calm);
        assert_eq!(smoothed(Some(calm), [5_000.0; TIMES])[0], 2_000.0);
        assert_eq!(label_and_value(&detail(&time_pieces(&t)[0], Unit::Micros)), ("LISTS' STEPS", "20.0 MS"));
    }

    /// A time bar runs to half again the target, a red ground past the target; a frame
    /// longer than that is cut at the bar's end and its name is in the warning colour.
    #[test]
    fn a_long_frame_runs_past_the_mark() {
        let bar = |pieces| StatRow::Bar { name: "SUBMIT", unit: Unit::Micros, pieces, whole: TARGET_US * 3 / 2, mark: TARGET_US, over: true, hover: None };
        let part = |us| vec![Piece { name: "STP", full: "panel.submit.list_steps", amount: us, count: None, color: theme::CYAN }];
        for pct in SCALES {
            let m = stats_measures(pct);
            let (x0, x1) = (m.pad, m.width - m.pad);
            let mark = x0 + (TARGET_US * u64::from(x1 - x0) / (TARGET_US * 3 / 2)) as u32;
            let draw = |row: &StatRow| {
                let (canvas, _) = render_stats(&[], None, std::slice::from_ref(row), pct).expect("a picture");
                let top = stats_places(&[], false, std::slice::from_ref(row), pct).below[0];
                (canvas, top + m.graph - 1)
            };
            let (short, y) = draw(&bar(part(20_000)));
            assert_eq!(short.pixel(x0 + 1, y), theme::CYAN);
            assert_eq!(short.pixel(mark + 3, y), OVER_BG);
            assert_eq!(short.pixel(mark, y), theme::TEXT);
            let (long, y) = draw(&bar(part(45_000)));
            assert_eq!(long.pixel(mark + 3, y), theme::CYAN, "past the mark at {pct}%");
            let (cut, _) = draw(&bar(part(99_000)));
            let top = y + 1 - m.graph;
            // Under Wine the name is drawn in a face standing in for Consolas
            // ([`super::font`]), whose small bold letters may cover no pixel
            // fully: there a pixel close to the warning colour is enough.
            let warned = |(r, g, b): Rgb| (r, g, b) == theme::CORAL || (crate::resource::on_wine() && r >= 0xE0 && g < 0x80 && b < 0xA0);
            assert!((x1 - m.pad.min(30)..x1).any(|x| (top..top + m.graph / 2).any(|y| warned(cut.pixel(x, y)))), "no warning at {pct}%");
        }
    }

    /// Every part's line under the bar fits the box, the longest name with the most bytes.
    #[test]
    fn every_part_told_fits() {
        let kinds: Vec<(CardKind, u64, u64)> = NAMES_FOR_TEST.iter().map(|&k| (k, 99 << 30, 99_999)).collect();
        let mut told: Vec<StatRow> = pieces(&kinds, 0).iter().map(|p| detail(p, Unit::Bytes)).collect();
        told.push(detail(&Piece { name: DRIVER, full: DRIVER_NAME, amount: 99 << 30, count: None, color: DRIVER_COLOUR }, Unit::Bytes));
        let times = time_pieces(&[99_999_999.0; TIMES]);
        told.extend(times.iter().map(|p| detail(p, Unit::Micros)));
        told.push(detail(&Piece { name: OTHER, full: TIME_OTHER, amount: 99_999_999, count: None, color: theme::MUTED }, Unit::Micros));
        rows_fit(&told);
    }

    const NAMES_FOR_TEST: [CardKind; 31] = {
        use CardKind as K;
        [
            K::BufferCopy, K::BeforeTwin, K::Window, K::WindowMapped, K::BufferCopyMapped, K::RtArena, K::AheadStore,
            K::TextureBlockUsed, K::TextureBlockSpare, K::TextureBlockSlack, K::TextureCommitted, K::RenderTarget,
            K::DepthTarget, K::UavTexture, K::TwinTexture, K::TiledTexture, K::AliasHeap, K::PagedTiles, K::PagedSpare,
            K::AccelStructure, K::RtScratch, K::RtLeaseSpare, K::Scratch, K::UavPool, K::Indirect, K::SwapChain,
            K::DescriptorHeap, K::Streamline, K::External, K::OtherMapped, K::OtherLocal,
        ]
    };

    /// The mouse on a part of the VRAM bar marks it and puts its line under the bar; beside
    /// the bar, nothing.
    #[test]
    fn the_mouse_on_the_bar_tells_its_part() {
        let rows = rows(&fullest(), ALL);
        let below = below(&fullest(), ALL);
        for pct in SCALES {
            let m = stats_measures(pct);
            let places = stats_places(&rows, true, &below, pct);
            let at = |mouse| bar_hover(&rows, true, &below, pct, mouse);
            for (bar, (row, &top)) in below.iter().zip(&places.below).enumerate() {
                let StatRow::Bar { pieces, whole, .. } = row else { panic!("no bar") };
                let spans = spans(pieces, *whole, m.pad, m.width - m.pad);
                for (i, &(x0, x1)) in spans.iter().enumerate() {
                    assert_eq!(at(((x0 + x1) / 2, top + m.graph / 2)), Some((bar, i)), "bar {bar} part {i} at {pct}%");
                }
                assert_eq!(at((spans[0].0, top + m.graph)), None);
                assert_eq!(at((spans[0].0, top - 1)), None);
                assert_eq!(at((m.width - m.pad, top)), None);
            }
        }
        // The VRAM bar's second part: marked, its line under it, the bars above it as they were.
        let shown = hovered(&below, Some((1, 1)));
        assert_eq!(shown.len(), 3);
        assert_eq!(shown[0], below[0]);
        let StatRow::Bar { pieces, hover: Some(1), .. } = &shown[1] else { panic!("not marked") };
        assert_eq!(shown[2], detail(&pieces[1], Unit::Bytes));
        assert_eq!(hovered(&below, None), below);
        assert_eq!(hovered(&below, Some((1, 99))), below);
        assert_eq!(hovered(&below, Some((9, 0))), below);
        // From a part of the first bar, its line under it, onto the second bar: still the second.
        let shown = hovered(&below, Some((0, 0)));
        for pct in SCALES {
            let m = stats_measures(pct);
            let places = stats_places(&rows, true, &shown, pct);
            let top = places.below[2];
            assert_eq!(bar_hover(&rows, true, &shown, pct, (m.pad + 1, top + m.graph / 2)), Some((1, 0)), "at {pct}%");
        }
    }

    /// The fullest panel fits its box at every scale: each row across it, and all of them
    /// with the graphs down it.
    #[test]
    fn the_fullest_panel_fits_its_box() {
        let full = rows(&fullest(), ALL);
        rows_fit(&full);
        // The VRAM bar with the mouse on it: the most there is under the graphs.
        let below = hovered(&below(&fullest(), ALL), Some((0, 0)));
        for pct in SCALES {
            let (w, most) = box_size(Kind::Stats, pct);
            let places = stats_places(&full, true, &below, pct);
            assert_eq!(places.rows.len(), full.len());
            assert_eq!(places.graphs.len(), GRAPHS);
            assert_eq!(places.below.len(), BARS as usize + 1);
            assert!(places.rows.windows(2).all(|p| p[0] < p[1]), "rows out of order at {pct}%");
            assert!(places.rows.last() < places.graphs.first());
            assert!(places.graphs.last() < places.below.first());
            assert!(places.height <= most, "{} of {most} pixels at {pct}%", places.height);
            assert_eq!(w, stats_measures(pct).width);
            // Fewer parts make a lower box, and none but the graphs still a box.
            let few = stats_places(&rows(&fullest(), Parts { fps: true, ..NONE }), false, &[], pct);
            assert!(few.height < places.height && few.graphs.is_empty());
            let only = stats_places(&[], true, &[], pct);
            assert_eq!(only.graphs.len(), GRAPHS);
            assert!(only.height < places.height);
        }
    }

    /// The panel's picture: a border round what is drawn of it, the coloured bar on top,
    /// its text inside, and its bytes in every format the swap chain may have.
    #[test]
    fn a_box_is_painted() {
        let full = rows(&fullest(), ALL);
        let history = vec![vec![0.5; HISTORY]; GRAPHS];
        for pct in SCALES {
            let (canvas, drawn) = render_stats(&full, Some(&history), &[], pct).expect("a picture");
            let (w, most) = box_size(Kind::Stats, pct);
            assert_eq!((canvas.width, canvas.height), (w, most));
            assert_eq!(drawn, stats_places(&full, true, &[], pct).height);
            // The bar on top runs from pink to cyan; the border goes round the rest.
            assert_eq!(canvas.pixel(0, 0), theme::PINK);
            assert_eq!(canvas.pixel(w - 1, 0), theme::CYAN);
            assert_eq!(canvas.pixel(0, drawn - 1), theme::BORDER);
            assert_eq!(canvas.pixel(w - 1, drawn / 2), theme::BORDER);
            assert_eq!(canvas.pixel(w / 2, drawn - 1), theme::BORDER);
            // The first row's name is drawn at the left, its number at the right, and the
            // space under the last graph is empty.
            let m = stats_measures(pct);
            let top = stats_places(&full, true, &[], pct).rows[0];
            let lit = |x0: u32, x1: u32| (x0..x1).any(|x| (top..top + m.step).any(|y| canvas.pixel(x, y) != theme::BG));
            assert!(lit(m.pad, w / 3), "no name at {pct}%");
            assert!(lit(w * 2 / 3, w - m.pad), "no number at {pct}%");
            assert!((m.pad..w - m.pad).all(|x| canvas.pixel(x, drawn - 1 - border(pct)) == theme::BG));
            for format in [DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT] {
                let pitch = (w * bpp(format).unwrap()).next_multiple_of(256) as usize;
                assert_eq!(canvas.pack(format, pitch).expect("packed").len(), pitch * most as usize);
            }
            let pitch = (w * 4).next_multiple_of(256) as usize;
            assert_eq!(canvas.pack_see(pitch, theme::BG).expect("packed").len(), pitch * most as usize);
        }
    }

    /// A graph's newest sample is its rightmost column, as high as its value;
    /// a column with no sample yet shows the graph's own background.
    #[test]
    fn graphs_are_bars_of_their_samples() {
        for pct in SCALES {
            let graphs = vec![vec![0.0, 1.0], vec![0.5], Vec::new(), vec![1.0; HISTORY]];
            let (canvas, drawn) = render_stats(&[], Some(&graphs), &[], pct).expect("a picture");
            let places = stats_places(&[], true, &[], pct);
            let m = stats_measures(pct);
            let (left, right) = (m.pad, m.width - m.pad - 1);
            let (first, second, third, fourth) = (places.graphs[0], places.graphs[1], places.graphs[2], places.graphs[3]);
            // First graph, newest sample 1.0: its colour from the top down.
            assert_eq!(canvas.pixel(right, first), GRAPH_COLOURS[0]);
            assert_eq!(canvas.pixel(right, first + m.graph - 1), GRAPH_COLOURS[0]);
            // No sample further left: the graph's background.
            assert_eq!(canvas.pixel(right - (m.width - 2 * m.pad) / 6, first + m.graph - 1), theme::GRAPH_BG);
            // Second graph, 0.5: its background at the top, its colour at the bottom.
            assert_eq!(canvas.pixel(right, second), theme::GRAPH_BG);
            assert_eq!(canvas.pixel(right, second + m.graph - 1), GRAPH_COLOURS[1]);
            // The gap between graphs is the box's background, and the third graph is empty.
            assert_eq!(canvas.pixel(right, first + m.graph), theme::BG);
            assert_eq!(canvas.pixel(right, third + m.graph - 1), theme::GRAPH_BG);
            // A full history reaches the graph's left edge, whatever the scale: right up to
            // the patch its name is written on, in the corner.
            let name = Canvas::new(8, 8).unwrap().text_width(tr(GRAPH_NAMES[3]), Face::mono(text_px(9, pct), true)) as u32;
            let patch = name + 2 * border(pct) + 2;
            assert_eq!(canvas.pixel(left, fourth), theme::GRAPH_BG);
            assert_eq!(canvas.pixel(left + patch, fourth), GRAPH_COLOURS[3]);
            assert_eq!(canvas.pixel(left + patch, fourth + m.graph - 1), GRAPH_COLOURS[3]);
            assert_eq!(canvas.pixel(left - 1, fourth + m.graph - 1), theme::BG);
            // The box holds the graphs.
            assert!(fourth + m.graph < drawn);
        }
    }

    /// CPU use in percent: the game's of all processors, the PC's of its
    /// busy time.
    #[test]
    fn cpu_use_is_told_in_percent() {
        // One second on 4 processors; the game used 2 s of CPU; the PC was
        // idle 1 s of 4.
        let (game, pc) = cpu_percent((0, 0, 0), (20_000_000, 10_000_000, 40_000_000), 1.0, 4.0);
        assert!((game - 50.0).abs() < 1e-6);
        assert!((pc - 75.0).abs() < 1e-6);
        assert_eq!(cpu_percent((5, 5, 5), (5, 5, 5), 1.0, 4.0), (0.0, 0.0));
    }

    #[test]
    fn counters_that_went_back_to_nothing_count_from_there() {
        let (mut a, mut b) = (Counters::default(), Counters::default());
        (a.0[0], b.0[0]) = (10, 30);
        (a.0[1], b.0[1]) = (50, 20);
        let c = b.since(a, 10.0);
        assert_eq!((c[0], c[1]), (2.0, 2.0));
    }

    /// The start's notice holds its lines at every scale: the longest across its box (a
    /// longer one is cut at the box's columns), all of them down it.
    #[test]
    fn the_notice_fits_its_box() {
        let lines: Vec<String> = super::super::menu::warmup_notice(120).into_iter().chain(["W".repeat(80), "SHORT".to_owned()]).collect();
        let columns = lines.iter().map(|l| l.len() as u32).max().unwrap().min(NOTICE_COLUMNS);
        assert_eq!(columns, NOTICE_COLUMNS);
        for kind in [Kind::Notice(columns, lines.len() as u32), Kind::Notice(5, 1)] {
            let Kind::Notice(columns, count) = kind else { unreachable!() };
            for pct in SCALES {
                let (w, h) = box_size(kind, pct);
                let (left, top, px, step) = notice_measures(pct);
                let canvas = render_notice(&lines[..count as usize], kind, pct).expect("a picture");
                assert_eq!((canvas.width, canvas.height), (w, h));
                let mut measure = Canvas::new(8, 8).unwrap();
                let wide = measure.text_width(&"W".repeat(columns as usize), Face::mono(px, true)) as u32;
                assert!(left + wide + left <= w, "{columns} columns: {wide} of {w} pixels at {pct}%");
                assert!(top + count * step <= h - border(pct), "{count} lines at {pct}%");
                // Nothing is drawn over the right border, nor under the last line's room.
                assert!((top..h - border(pct)).all(|y| canvas.pixel(w - 1 - border(pct), y) == theme::BG), "{columns} columns at {pct}%");
            }
        }
    }

    #[test]
    fn the_advisor_names_what_limits_the_frame_rate() {
        let base = Sample {
            fps: 20.0,
            ms: 50.0,
            gpu_ms: 46.0,
            wait_ms: 1.0,
            budget: 10.0,
            windows_budget: 10.0,
            vram: 6.0,
            rays: true,
            dlss: Some("quality"),
            ..Sample::default()
        };
        let lines = advice(&base);
        assert!(lines[1].starts_with("LIMIT: YOUR GPU"), "{lines:?}");
        assert!(lines[2].contains("TURN OFF RAY TRACING"), "{lines:?}");
        let cpu = advice(&Sample { gpu_ms: 20.0, ..base });
        assert!(cpu[1].starts_with("LIMIT: YOUR CPU") && cpu[1].contains("WAITS 30"), "{cpu:?}");
        // Waiting on an idle card (copying back) is not a busy card.
        let copying = advice(&Sample { ms: 61.0, gpu_ms: 18.0, wait_ms: 16.0, ..base });
        assert!(copying[1].starts_with("LIMIT: YOUR CPU"), "{copying:?}");
        let waited = advice(&Sample { gpu_ms: 30.0, wait_ms: 15.0, ..base });
        assert!(waited[1].starts_with("LIMIT: YOUR GPU"), "{waited:?}");
        let slow = advice(&Sample { gpu_ms: 20.0, ram_slow: Some((4800, 6000)), ..base });
        assert!(slow[3].contains("RAM RUNS AT 4800 MT/S, ITS STICKS ARE MADE FOR 6000"), "{slow:?}");
        assert!(slow[4].contains("XMP OR EXPO"), "{slow:?}");
        // No longer than the box already shows (the frame generation help line).
        assert!(slow[3..5].iter().all(|l| l.len() <= slow[2].len()), "{slow:?}");
        let busy = advice(&Sample { making: 40, dropped: 12.0, vram: 10.0, ..base });
        assert!(busy[1].starts_with("LIMIT: 40 SHADERS") && busy[3].starts_with("ALSO: YOUR GPU") && busy[5].starts_with("ALSO: WINDOWS VRAM BUDGET"), "{busy:?}");
        assert_eq!(busy.len(), ADVICE_LINES);
        let limited = advice(&Sample { vram: 6.0, budget: 6.0, windows_budget: 31.0, ..base });
        assert!(limited[3].contains("DARNER'S VRAM LIMIT (6.0 OF 6.0 GB)"), "{limited:?}");
        assert!(limited[4].contains("VIDEO MEMORY LIMIT IN F1"), "{limited:?}");
        let pressed = advice(&Sample { vram: 7.9, budget: 6.0, windows_budget: 8.0, ..base });
        assert!(pressed[3].contains("WINDOWS VRAM BUDGET NEARLY FULL (7.9 OF 8.0 GB)"), "{pressed:?}");
        let unknown = advice(&Sample { vram: 6.0, budget: 6.0, windows_budget: 0.0, ..base });
        assert!(!unknown.iter().any(|line| line.contains("VRAM")), "{unknown:?}");
        let skipped = advice(&Sample { dropped: 47.0, ..base });
        assert!(skipped[3].starts_with("NOTE: 47 DRAWS SKIPPED"), "{skipped:?}");
        let capped = advice(&Sample { fps: 60.0, ms: 16.7, cap: 60.0, ..base });
        assert!(capped[1].contains("CAP"), "{capped:?}");
        let compiling = advice(&Sample { making: 247, gpu_ms: 39.0, ..base });
        assert!(compiling[1].starts_with("LIMIT: 247 SHADERS") && !compiling.iter().any(|l| l.contains("CPU")), "{compiling:?}");
        let commit = advice(&Sample { commit_left: Some(0.3), ..base });
        assert!(commit[1].starts_with("WARNING: WINDOWS IS OUT OF MEMORY") && commit[2].contains("PAGE FILE"), "{commit:?}");
        assert!(!advice(&Sample { commit_left: Some(12.0), ..base }).iter().any(|l| l.contains("PAGE FILE")));
        let shared = advice(&Sample { shared: 7.4, shared_budget: 7.9, ..base });
        assert!(shared[1].starts_with("WARNING: GPU SHARED MEMORY NEARLY FULL (7.4 OF 7.9 GB)"), "{shared:?}");
        assert!(!advice(&Sample { shared: 4.0, shared_budget: 7.9, ..base }).iter().any(|l| l.contains("SHARED MEMORY")));
        let first = FIRST_START.map(|line| tr(line).to_owned());
        // Every line fits the box across at every scale, in the weight it is drawn in.
        let mut measure = Canvas::new(8, 8).expect("a canvas");
        for pct in SCALES {
            let (w, _) = box_size(Kind::Advisor, pct);
            let (left, _, px, _) = advisor_measures(pct);
            for (i, line) in lines.iter().chain(&cpu).chain(&busy).chain(&limited).chain(&pressed).chain(&skipped).chain(&capped).chain(&compiling).chain(&commit).chain(&first).enumerate() {
                assert!(line.len() <= ADVICE_COLUMNS, "{line}");
                let (_, bold) = advice_look(i, line);
                let wide = measure.text_width(line, Face::mono(px, bold)) as u32;
                assert!(left + wide + left <= w, "{line}: {wide} of {w} pixels at {pct}%");
            }
            let widest = measure.text_width(&"W".repeat(ADVICE_COLUMNS), Face::mono(px, true)) as u32;
            assert!(left + widest + left <= w, "{ADVICE_COLUMNS} columns at {pct}%");
        }
        // What limits is drawn as a warning, what helps as advice.
        assert_eq!(advice_look(0, &lines[0]), (theme::CYAN, true));
        assert_eq!(advice_look(1, &lines[1]), (theme::CORAL, true));
        assert_eq!(advice_look(2, &lines[2]), (theme::MINT, false));
        assert_eq!(advice_look(3, &skipped[3]), (theme::AMBER, false));
        assert_eq!(advice_look(7, tr(FIRST_START[0])), (theme::MUTED, false));
    }

    /// The advisor's box is as high as its lines, and the fullest (the advice and the
    /// first start's two lines) fits its buffers at every scale.
    #[test]
    fn the_advisor_is_as_high_as_its_lines() {
        let lines: Vec<String> = (0..ADVICE_LINES + FIRST_START.len()).map(|i| format!("LINE {i}")).collect();
        for pct in SCALES {
            let (w, most) = box_size(Kind::Advisor, pct);
            let (_, top, _, step) = advisor_measures(pct);
            assert!(top + lines.len() as u32 * step + border(pct) <= most, "{} lines at {pct}%", lines.len());
            let (full, high) = render_advisor(&lines, pct).expect("a picture");
            let (_, low) = render_advisor(&lines[..3], pct).expect("a picture");
            assert_eq!((full.width, full.height), (w, most));
            assert!(low < high && high <= most);
            assert_eq!((low, high), (advisor_height(3, pct), advisor_height(lines.len(), pct)));
            assert_eq!(full.pixel(w / 2, high - 1), theme::BORDER);
        }
    }

    /// `DARNER_PANEL_SHOT=<folder>`: the panel's pictures as PPM files there (the fullest
    /// panel, a usual one, the notice, the advisor), at the scale of a picture
    /// `DARNER_PANEL_SHOT_HEIGHT` lines high (1080 without it).
    #[test]
    #[ignore = "writes pictures; run with DARNER_PANEL_SHOT"]
    fn panel_pictures() {
        let Some(dir) = std::env::var_os("DARNER_PANEL_SHOT") else { return };
        let dir = std::path::Path::new(&dir);
        let height = std::env::var("DARNER_PANEL_SHOT_HEIGHT").ok().and_then(|v| v.parse().ok()).unwrap_or(1080);
        let pct = ui_scale(height);
        let shot = |name: &str, canvas: &Canvas, h: u32| {
            let (w, pitch) = (canvas.width as usize, canvas.width as usize * 4);
            let picture = canvas.pack(DXGI_FORMAT_R8G8B8A8_UNORM, pitch).expect("packed");
            let mut ppm = format!("P6
{w} {h}
255
").into_bytes();
            for y in 0..h as usize {
                for x in 0..w {
                    ppm.extend_from_slice(&picture[y * pitch + x * 4..y * pitch + x * 4 + 3]);
                }
            }
            std::fs::write(dir.join(format!("{name}.ppm")), ppm).unwrap();
        };
        let history: Vec<Vec<f32>> = (0..GRAPHS).map(|g| (0..HISTORY).map(|i| 0.5 + 0.4 * ((i + g * 40) as f32 / 17.0).sin()).collect()).collect();
        let (canvas, drawn) = render_stats(&rows(&fullest(), ALL), Some(&history), &[], pct).expect("a picture");
        shot("panel-fullest", &canvas, drawn);
        let mut c = [0.0; COUNTERS];
        (c[1], c[3], c[10]) = (4000.0, 1200.0, 3120.0);
        let usual = Numbers {
            ms: 36.4,
            worst: 52.0,
            c,
            pc: Pc { cpu_game: 31.0, cpu_pc: 44.0, free: 14 << 30, total: 32 << 30, commit_left: 21 << 30 },
            working: 9 << 30,
            private: 11 << 30,
            budget: 11 << 30,
            windows_budget: 11 << 30,
            used: 6 << 30,
            shared: 1 << 30,
            build: "v2026.11.30.01-4".to_owned(),
            scene: Some([1707, 960]),
            output: [2560, 1440],
            upscaler: upscaler(Some(("quality", Some('K')))),
            framegen: generated(27.5, crate::streamline::FramegenReading::Dlss(Some(2))),
            reflex: reflex_row(crate::streamline::ReflexReading::Active { mode: crate::streamline::ReflexMode::On, latency_us: Some(14_200) }),
            hdr: None,
            rays: ("panel.ray_tracing.off", false),
            specs: ["CPU AMD RYZEN 7 7800X3D 8-CORE", "CPU 4.85 GHZ  16 THREADS", "RAM 32 GB  6000 MT/S  2 STICKS", "GPU GEFORCE RTX 5070  12 GB"].map(str::to_owned).to_vec(),
            ..fullest()
        };
        let (canvas, drawn) = render_stats(&rows(&usual, Parts { cost: false, ..ALL }), Some(&history), &[], pct).expect("a picture");
        shot("panel-usual", &canvas, drawn);
        let lines: Vec<String> = super::super::menu::warmup_notice(120);
        let kind = Kind::Notice(lines.iter().map(|l| l.len() as u32).max().unwrap().min(NOTICE_COLUMNS), lines.len() as u32);
        let canvas = render_notice(&lines, kind, pct).expect("a picture");
        shot("notice", &canvas, canvas.height);
        let sample = Sample { fps: 20.0, ms: 50.0, gpu_ms: 46.0, wait_ms: 1.0, budget: 10.0, windows_budget: 10.0, vram: 9.9, rays: true, dlss: Some("quality"), making: 40, dropped: 12.0, ..Sample::default() };
        let mut lines = advice(&sample);
        lines.extend(FIRST_START.map(|line| tr(line).to_owned()));
        let (canvas, drawn) = render_advisor(&lines, pct).expect("a picture");
        shot("advisor", &canvas, drawn);
    }

    /// A box in the corner keeps its margin, and stays in a picture smaller than it.
    #[test]
    fn a_corner_box_stays_in_the_picture() {
        assert_eq!(corner(100, (264, 400), (1920, 1080), (false, false)), (10, 10));
        assert_eq!(corner(275, (726, 1100), (3840, 2160), (false, false)), (28, 28));
        assert_eq!(corner(100, (264, 400), (268, 300), (false, false)), (4, 0));
        // The top right corner: the same margin from the right edge.
        assert_eq!(corner(100, (264, 400), (1920, 1080), (true, false)), (1920 - 264 - 10, 10));
        assert_eq!(corner(275, (726, 1100), (3840, 2160), (true, false)), (3840 - 726 - 28, 28));
        assert_eq!(corner(100, (264, 400), (268, 300), (true, false)), (0, 0));
        assert_eq!(corner(100, (264, 400), (200, 300), (true, false)), (0, 0));
        // The bottom corners: as far up from the bottom edge as the top ones are down.
        assert_eq!(corner(100, (264, 400), (1920, 1080), (false, true)), (10, 1080 - 400 - 10));
        assert_eq!(corner(100, (264, 400), (1920, 1080), (true, true)), (1920 - 264 - 10, 1080 - 400 - 10));
        assert_eq!(corner(100, (264, 400), (268, 300), (true, true)), (0, 0));
    }
}
