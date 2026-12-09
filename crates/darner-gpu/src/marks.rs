//! Named GPU events around the copies we record (`DARNER_COPY_MARKS=1`, a
//! diagnostic, off by default), and around the parts of a frame
//! (`DARNER_MARKS=1`, off by default).
//!
//! A GPU trace (Nsight Graphics, PIX) lists every copy of a frame but not who
//! asked for it: the title's own copies and the ones we make to keep memory
//! in step look alike there. With the switch on, each copy we record sits in
//! an event named after its source, so a trace's markers sum the copies' card
//! time by source. The names are plain PIX events (metadata 0, UTF-16 text).
//! Off, [`copy`] returns at its first line and records nothing.
//!
//! At a low resolution the card still needed about 16 ms for 7,700 draws,
//! and a trace counted 3,536 times a frame it went idle without saying what
//! came before each: a barrier of the title's, a clamp pass of ours, a copy,
//! the edge of a list. `DARNER_MARKS=1` names those: an event around each
//! host list by kind and number in the frame (its first pipeline as a
//! marker inside), around each clamp pass, each piece of a list's closing
//! bookkeeping, each set of our copies and each card step, and a marker
//! before each barrier that stands for a wait of the title's. Same encoding
//! as the copies'. Off, every function here returns at its first test, and
//! no text is made.

use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList;
use windows::core::Interface;

/// `DARNER_COPY_MARKS=1`, read once.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_COPY_MARKS").is_some_and(|v| v == "1"))
}

/// `DARNER_MARKS=1`, read once: the frame's parts are named.
pub(crate) fn frame() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_MARKS").is_some_and(|v| v == "1"))
}

/// An open event on a command list, ended when dropped.
pub(crate) struct Mark(Option<ID3D12GraphicsCommandList>);

/// Opens an event named `what` on `list` (nothing with the switch off) until
/// the result is dropped: hold it over the copy it names, on the same list.
pub(crate) fn copy(list: &impl Interface, what: &'static str) -> Mark {
    // Every copy of ours comes here just before it is recorded: the barriers before it are settled
    // (`crate::barstat`).
    crate::barstat::work(list, crate::barstat::Work::Other);
    if !on() {
        return Mark(None);
    }
    let Ok(list) = list.cast::<ID3D12GraphicsCommandList>() else {
        return Mark(None);
    };
    begin_text(&list, what);
    Mark(Some(list))
}

/// With `DARNER_MARKS=1`: an event named `what` on `list` until the result
/// is dropped (on the same list, before it closes).
pub(crate) fn event(list: &ID3D12GraphicsCommandList, what: &'static str) -> Mark {
    if !frame() {
        return Mark(None);
    }
    begin_text(list, what);
    Mark(Some(list.clone()))
}

/// [`event`], its name followed by a number (a count of what is inside).
pub(crate) fn event_n(list: &ID3D12GraphicsCommandList, what: &'static str, n: u64) -> Mark {
    if !frame() {
        return Mark(None);
    }
    begin_text(list, &format!("{what} {n}"));
    Mark(Some(list.clone()))
}

/// With `DARNER_MARKS=1`: a single marker named `what` on `list`, here.
pub(crate) fn marker(list: &ID3D12GraphicsCommandList, what: &str) {
    if !frame() {
        return;
    }
    let text = event_text(what);
    // SAFETY: an open list; the text is copied when recorded.
    unsafe { list.SetMarker(0, Some(text.as_ptr().cast()), 2 * text.len() as u32) };
}

/// [`marker`] with a text made only when the switch is on.
pub(crate) fn marker_with(list: &ID3D12GraphicsCommandList, what: impl FnOnce() -> String) {
    if frame() {
        marker(list, &what());
    }
}

/// The text of the marker before the host barriers that stand for a wait
/// of the title's: its kind, how many host barriers, and whether they hold
/// the global UAV barrier (a wait for every shader write before it).
pub(crate) fn wait_text(kind: &str, n: usize, global: bool) -> String {
    format!("title wait: {kind}, {n} barriers{}", if global { ", global UAV" } else { "" })
}

/// What a host list is, for the event around its content.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ListKind {
    /// One of the title's lists, translated.
    Title,
    /// A prelude ahead of a title's list (`HostList::record_prelude`).
    Prelude,
    /// Ours: changed bytes up to the card's copies (`Host::card_before`).
    Sync,
    /// Ours: the compare of pieces after a submission.
    Compare,
    /// Ours: steps done on the card (`host::card_steps`).
    CardSteps,
    /// Ours: present copies and the compose.
    Present,
    /// Any other list of ours.
    Other,
}

impl ListKind {
    fn name(self) -> &'static str {
        match self {
            Self::Title => "list: title",
            Self::Prelude => "list: prelude",
            Self::Sync => "list: card copies up",
            Self::Compare => "list: compare",
            Self::CardSteps => "list: card steps",
            Self::Present => "list: present",
            Self::Other => "list: ours",
        }
    }
}

/// The text of a list's event: its kind and its number among the lists
/// opened since the frame's present count last moved.
fn list_text(kind: ListKind, frame: u64, number: u32) -> String {
    format!("{} f{frame} #{number}", kind.name())
}

/// The present count now and the number of the next list opened in it.
fn next_list() -> (u64, u32) {
    static AT: std::sync::Mutex<(u64, u32)> = std::sync::Mutex::new((0, 0));
    let frame = crate::queue::presented();
    let mut at = AT.lock().unwrap_or_else(|e| e.into_inner());
    if at.0 != frame {
        *at = (frame, 0);
    }
    at.1 += 1;
    (frame, at.1 - 1)
}

/// With `DARNER_MARKS=1`: begins the event around a list's whole content,
/// for [`end_list`] just before the list closes. Whether one was begun.
pub(crate) fn begin_list(list: &ID3D12GraphicsCommandList, kind: ListKind) -> bool {
    if !frame() {
        return false;
    }
    let (f, n) = next_list();
    begin_text(list, &list_text(kind, f, n));
    true
}

/// Ends the event [`begin_list`] began on `list`.
pub(crate) fn end_list(list: &ID3D12GraphicsCommandList) {
    // SAFETY: an open list, with the event begun on it still open.
    unsafe { list.EndEvent() };
}

/// [`begin_list`] for a list whose recording is in one place: the event
/// ends when the result is dropped (before the list closes).
pub(crate) fn list(list: &ID3D12GraphicsCommandList, kind: ListKind) -> Mark {
    if begin_list(list, kind) { Mark(Some(list.clone())) } else { Mark(None) }
}

fn begin_text(list: &ID3D12GraphicsCommandList, what: &str) {
    let text = event_text(what);
    // SAFETY: an open list; the text is copied when recorded.
    unsafe { list.BeginEvent(0, Some(text.as_ptr().cast()), 2 * text.len() as u32) };
}

/// An event's name as PIX takes it: UTF-16 with its terminating zero.
fn event_text(what: &str) -> Vec<u16> {
    what.encode_utf16().chain([0]).collect()
}

impl Drop for Mark {
    fn drop(&mut self) {
        if let Some(list) = &self.0 {
            // SAFETY: the list the event was opened on, still open.
            unsafe { list.EndEvent() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ListKind;

    #[test]
    fn names_end_in_a_zero() {
        assert_eq!(super::event_text("ab"), vec![u16::from(b'a'), u16::from(b'b'), 0]);
        assert_eq!(super::event_text(""), vec![0]);
    }

    #[test]
    fn list_names_say_kind_frame_and_number() {
        assert_eq!(super::list_text(ListKind::Title, 12, 3), "list: title f12 #3");
        assert_eq!(super::list_text(ListKind::CardSteps, 0, 0), "list: card steps f0 #0");
    }

    #[test]
    fn wait_names_say_kind_count_and_global() {
        assert_eq!(super::wait_text("barrier", 3, false), "title wait: barrier, 3 barriers");
        assert_eq!(super::wait_text("sync", 1, true), "title wait: sync, 1 barriers, global UAV");
    }
}
