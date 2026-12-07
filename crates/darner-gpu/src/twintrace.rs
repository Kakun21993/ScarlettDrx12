//! Copies between depth textures and their colour twins
//! ([`crate::resource::Twin`]), counted by direction and by what asked for
//! them (`DARNER_TWIN_TRACE=1`, a diagnostic, off by default).
//!
//! Every caller of `HostList::twin_use` names its use ([`Trigger`]); the
//! value goes down to `record_twin_copy`, where the copy is counted with its
//! texels. A line every 5 s beside the twin copies of the frame-rate line
//! ([`line`]); for the first 3 frames from frame 600 on in which copies
//! happen, one line per copy ([`copied`]). Off, nothing is counted and
//! nothing recorded on the card changes.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::{ID3D12GraphicsCommandList, ID3D12Resource};

/// `DARNER_TWIN_TRACE=1`.
pub(crate) fn on() -> bool {
    crate::asked_for!("DARNER_TWIN_TRACE")
}

/// What a twin copy was recorded for: the use of the texture that found the
/// side it needs behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Trigger {
    /// Bound as a draw's depth target that may write.
    DepthBind,
    /// Bound as a draw's depth target with a read-only depth state.
    DepthBindTestOnly,
    /// A depth clear.
    Clear,
    /// The destination of a title copy.
    CopyDest,
    /// The source of a title copy or read-back.
    CopySource,
    /// The destination or source of a resolve.
    Resolve,
    /// A texture a shader reads.
    ShaderRead,
    /// An input of a library's compute pass (`crate::external`).
    External,
    /// An unordered view a shader names (the twin side).
    UnorderedView,
    /// After a draw that wrote a twin of a depth plane or of an aliased
    /// depth texture (`HostList::twins_written`).
    AfterShaderWrite,
    /// The list closes with the twin ahead.
    ListClose,
    /// The list's prelude at submission: the list uses a side as it finds
    /// it, and that side was behind then.
    Prelude,
    /// Anything else.
    Other,
}

const TRIGGERS: usize = 13;

impl Trigger {
    const ALL: [Trigger; TRIGGERS] = [
        Trigger::DepthBind,
        Trigger::DepthBindTestOnly,
        Trigger::Clear,
        Trigger::CopyDest,
        Trigger::CopySource,
        Trigger::Resolve,
        Trigger::ShaderRead,
        Trigger::External,
        Trigger::UnorderedView,
        Trigger::AfterShaderWrite,
        Trigger::ListClose,
        Trigger::Prelude,
        Trigger::Other,
    ];

    fn name(self) -> &'static str {
        match self {
            Trigger::DepthBind => "depth bind",
            Trigger::DepthBindTestOnly => "depth bind (test only)",
            Trigger::Clear => "clear",
            Trigger::CopyDest => "copy destination",
            Trigger::CopySource => "copy source",
            Trigger::Resolve => "resolve",
            Trigger::ShaderRead => "shader read",
            Trigger::External => "library input",
            Trigger::UnorderedView => "unordered view",
            Trigger::AfterShaderWrite => "after a shader write",
            Trigger::ListClose => "list close",
            Trigger::Prelude => "prelude",
            Trigger::Other => "other",
        }
    }

    /// A use that reads what the depth texture holds (a bind tests against
    /// it); a clear or a copy over it does not.
    fn reads_depth(self) -> bool {
        !matches!(self, Trigger::Clear | Trigger::CopyDest | Trigger::UnorderedView | Trigger::ListClose)
    }
}

/// Copies and texels (width x height x array size) by direction (into the
/// depth texture, into the twin) and trigger, since the last [`line`].
static COPIES: [[AtomicU64; TRIGGERS]; 2] = [const { [const { AtomicU64::new(0) }; TRIGGERS] }; 2];
static TEXELS: [[AtomicU64; TRIGGERS]; 2] = [const { [const { AtomicU64::new(0) }; TRIGGERS] }; 2];
/// Frames presented with the switch on, since the start and since the last [`line`].
static FRAMES: AtomicU64 = AtomicU64::new(0);
static LINE_FRAMES: AtomicU64 = AtomicU64::new(0);
/// List-close copies into a depth texture that nothing read on the depth
/// side before the next such copy, a clear or a copy over it, or the end of
/// the frame, since the last [`line`].
static UNREAD: AtomicU64 = AtomicU64::new(0);
/// Twins (by address) copied into their depth texture at a list's close,
/// not read on the depth side since: the frame of the copy.
static PENDING: Mutex<Option<std::collections::HashMap<usize, u64>>> = Mutex::new(None);

/// The frame dump: the frame being listed, frames listed, lines in it.
struct Dump {
    frame: u64,
    frames: u32,
    lines: u32,
}
const DUMP_FROM: u64 = 600;
const DUMP_FRAMES: u32 = 3;
const DUMP_LINES: u32 = 100;
static DUMP: Mutex<Dump> = Mutex::new(Dump { frame: u64::MAX, frames: 0, lines: 0 });
static DUMPED: AtomicBool = AtomicBool::new(false);

/// A frame presented (on every present; returns at once with the switch
/// off). List-close copies still unread from earlier frames are counted.
pub(crate) fn frame() {
    if !on() {
        return;
    }
    let now = FRAMES.fetch_add(1, Relaxed) + 1;
    LINE_FRAMES.fetch_add(1, Relaxed);
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pending) = pending.as_mut() {
        let before = pending.len();
        pending.retain(|_, frame| *frame >= now);
        UNREAD.fetch_add((before - pending.len()) as u64, Relaxed);
    }
}

/// A use of the depth side of `twin` (its address) by `trigger`, with the
/// switch on: a list-close copy into it is read, or overwritten unread.
pub(crate) fn used(twin: usize, trigger: Trigger) {
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    if pending.as_mut().and_then(|p| p.remove(&twin)).is_some() && !trigger.reads_depth() {
        UNREAD.fetch_add(1, Relaxed);
    }
}

/// A twin copy recorded into `list`, with the switch on: into the twin
/// (`colour`) or into `depth`; `behind` the twin's [`crate::resource::Twin::behind`]
/// before the copy.
pub(crate) fn copied(
    list: &ID3D12GraphicsCommandList,
    depth: &ID3D12Resource,
    twin: &crate::resource::Twin,
    colour: bool,
    trigger: Trigger,
) {
    // SAFETY: a live texture.
    let desc = unsafe { depth.GetDesc() };
    let texels = desc.Width * u64::from(desc.Height) * u64::from(desc.DepthOrArraySize);
    let row = Trigger::ALL.iter().position(|t| *t == trigger).unwrap_or(TRIGGERS - 1);
    COPIES[usize::from(colour)][row].fetch_add(1, Relaxed);
    TEXELS[usize::from(colour)][row].fetch_add(texels, Relaxed);
    let key = std::ptr::from_ref(twin) as usize;
    let frame = FRAMES.load(Relaxed);
    if !colour && trigger == Trigger::ListClose {
        let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        if pending.get_or_insert_with(Default::default).insert(key, frame).is_some() {
            UNREAD.fetch_add(1, Relaxed);
        }
    }
    if frame < DUMP_FROM || DUMPED.load(Relaxed) {
        return;
    }
    let mut dump = DUMP.lock().unwrap_or_else(|e| e.into_inner());
    if dump.frame != frame {
        if dump.frames == DUMP_FRAMES {
            DUMPED.store(true, Relaxed);
            return;
        }
        *dump = Dump { frame, frames: dump.frames + 1, lines: 0 };
    }
    if dump.lines == DUMP_LINES {
        return;
    }
    dump.lines += 1;
    // SAFETY: a live texture.
    let twin_format = unsafe { twin.colour.texture.GetDesc() }.Format;
    let behind = twin.behind.load(Relaxed);
    tracing::info!(
        "twin copy (DARNER_TWIN_TRACE), frame {frame}, list {:p}: {}, {}, {}x{}x{} depth format {} twin format {}{}, \
         behind before: depth {} twin {}",
        windows::core::Interface::as_raw(list),
        if colour { "into the twin" } else { "into the depth texture" },
        trigger.name(),
        desc.Width,
        desc.Height,
        desc.DepthOrArraySize,
        desc.Format.0,
        twin_format.0,
        if twin.through.is_some() { " (one plane, through a buffer)" } else { "" },
        behind & 1 != 0,
        behind & 2 != 0,
    );
}

/// The line every 5 s ([`format_line`]); nothing with the switch off.
pub(crate) fn line() {
    if !on() {
        return;
    }
    let take = |a: &[[AtomicU64; TRIGGERS]; 2]| a.each_ref().map(|row| row.each_ref().map(|c| c.swap(0, Relaxed)));
    let (copies, texels) = (take(&COPIES), take(&TEXELS));
    let frames = LINE_FRAMES.swap(0, Relaxed);
    let unread = UNREAD.swap(0, Relaxed);
    tracing::info!("{}", format_line(&copies, &texels, frames, unread));
}

/// Per frame, for each direction, the copies and megatexels by trigger
/// (those with none left out), and the list-close copies not read.
fn format_line(copies: &[[u64; TRIGGERS]; 2], texels: &[[u64; TRIGGERS]; 2], frames: u64, unread: u64) -> String {
    let frames = frames.max(1) as f64;
    let side = |s: usize| {
        let parts: Vec<String> = Trigger::ALL
            .iter()
            .enumerate()
            .filter(|(i, _)| copies[s][*i] > 0)
            .map(|(i, t)| {
                format!("{} {:.1} ({:.2} Mtexels)", t.name(), copies[s][i] as f64 / frames, texels[s][i] as f64 / frames / 1e6)
            })
            .collect();
        if parts.is_empty() { "none".to_owned() } else { parts.join(", ") }
    };
    format!(
        "twin copies per frame by cause (DARNER_TWIN_TRACE): into depth textures: {}; into twins: {}; list-close copies \
         into depth textures not read on the depth side before the next such copy, a clear or copy over it, or the \
         frame's end (in recording order): {:.1}",
        side(0),
        side(1),
        unread as f64 / frames
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twin_trace_line_per_frame_by_cause() {
        let mut copies = [[0; TRIGGERS]; 2];
        let mut texels = [[0; TRIGGERS]; 2];
        copies[0][10] = 20;
        texels[0][10] = 20 * 2_000_000;
        copies[1][8] = 5;
        texels[1][8] = 5_000_000;
        let line = format_line(&copies, &texels, 10, 4);
        assert!(line.contains("into depth textures: list close 2.0 (4.00 Mtexels);"), "{line}");
        assert!(line.contains("into twins: unordered view 0.5 (0.50 Mtexels);"), "{line}");
        assert!(line.ends_with("(in recording order): 0.4"), "{line}");
        assert!(format_line(&[[0; TRIGGERS]; 2], &texels, 0, 0).contains("into twins: none"));
    }
}
