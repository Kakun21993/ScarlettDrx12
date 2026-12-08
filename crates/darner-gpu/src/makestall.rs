//! `DARNER_MAKE_STALLS=report`: the card and PC resources the layer makes or lets go of on the
//! title's threads, the list threads and the submitting threads, timed one by one (a
//! measurement; it changes nothing; off by default, read once).
//!
//! Why: a title buffer's copy is made the first time a view names it (`crate::shadow`
//! `lookup_buffer`), on the thread that asked, with the copy table's write lock held; its card
//! side is a committed buffer made there and then unless it is exactly 64 KiB and one is in the
//! store made ahead (`crate::ahead`), and its PC side may grow a 64 MiB block of the pool first
//! (`crate::pool::cpu_buffer`). Each can take milliseconds, and the frame waits for the thread.
//! Nothing said how often, how long, of what size, or for whom the table's lock was held
//! meanwhile. The idea is Gimzzy-Larp 3.0.0's `LARP_HOST_STALL=report` (`hoststall.rs`,
//! GPL-3.0-or-later); this is written anew for our functions.
//!
//! Timed ([`Kind`]): a title buffer's copy as `lookup_buffer` makes it (both sides, under the
//! lock), `Host::uav_buffer_now` (a card buffer made on the spot), `Host::shared_buffer_now` (a
//! PC buffer, cut from a block or made whole), `Host::shared_buffer_own` (a PC buffer of its
//! own), a block of the pool made (`crate::pool::cpu_buffer`), `crate::sparse`'s reserved buffers
//! and heaps, the host copies of textures (`crate::resource`'s `host_texture_as`), and a title
//! buffer let go (`crate::shadow::unregister`: the entry, and the copy if nothing else holds it,
//! dropped under the table's lock). A make inside another (a card buffer inside a title buffer's
//! copy) is counted by its kind but not again in the frame's figures or the count of makes in
//! flight. Threads the layer named for itself (`darner-*`, but the list threads and the
//! submitting ones) are left out: their makes are what keeps the others from making.
//!
//! Thread classes, from the thread's name (`std::thread::current`): `darner-list-*` a list
//! thread; `darner-submit`, `darner-send`, `darner-relay` a submitting thread; no name a title
//! thread (the title's threads have none we can read; a nameless thread of ours would count
//! too).
//!
//! Lines: one for each make of 5 ms or more, at once, at most [`LINES_MOST`] in a 5 s window
//! (`a make took 37.0 ms: card buffer 192 KiB on a list thread, frame N (others in flight 2; PC
//! free 3.1 GB, card 9.8/14.9 GB)`); every 5 s (at the next make or lock taken after the window
//! ends) a summary by kind (count, ms, how many over 5 / 20 / 100 ms), the copy table lock's
//! longest hold and wait, and the card copies that got a buffer from the store made ahead
//! against those made on the spot, by size class. The benchmark record (`crate::bench`) has four
//! columns: `make_frame_n`, `make_frame_ms`, `make_long_ms`, `copytable_lock_wait_ms`.
//!
//! Cost: with the switch off a relaxed load of a `OnceLock` and a branch at each site. On, two
//! clock reads per make and per write lock of the copy table, a thread-local, and a short lock
//! per make (makes take tens of microseconds at the least).

use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Whether makes are timed (`DARNER_MAKE_STALLS=report`).
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("DARNER_MAKE_STALLS").is_ok_and(|v| v.trim() == "report");
        if on {
            tracing::info!("makes on the title's, list and submitting threads are timed (DARNER_MAKE_STALLS=report)");
        }
        on
    })
}

/// What is made or let go.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(usize)]
pub(crate) enum Kind {
    /// A title buffer's copy, both sides, as `crate::shadow` makes it at first use.
    TitleCopy,
    /// `Host::uav_buffer_now`: a committed buffer in the card's memory.
    CardBuffer,
    /// `Host::shared_buffer_now`: a PC buffer, cut from a block or made whole.
    PcBuffer,
    /// `Host::shared_buffer_own`: a committed PC buffer of its own.
    PcBufferOwn,
    /// A block of buffers made for `crate::pool::cpu_buffer`.
    PoolBlock,
    /// `crate::sparse`: a reserved buffer.
    SparseBuffer,
    /// `crate::sparse`: a heap for its chunks.
    SparseHeap,
    /// A host copy of a title texture (`size`: texels).
    TexHostCopy,
    /// A title buffer let go (`crate::shadow::unregister`).
    CopyLetGo,
}

const KINDS: usize = Kind::CopyLetGo as usize + 1;

const NAMES: [&str; KINDS] = [
    "title buffer copy",
    "card buffer",
    "PC buffer",
    "PC buffer of its own",
    "PC buffer block",
    "sparse buffer",
    "sparse heap",
    "host texture copy",
    "title buffer let go",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Class {
    Title,
    List,
    Submit,
    Ours,
}

fn class_of(name: Option<&str>) -> Class {
    match name {
        None => Class::Title,
        Some(n) if n.starts_with("darner-list") => Class::List,
        Some("darner-submit" | "darner-send" | "darner-relay") => Class::Submit,
        Some(_) => Class::Ours,
    }
}

fn class() -> Class {
    thread_local! {
        static CLASS: Cell<Option<Class>> = const { Cell::new(None) };
    }
    CLASS.with(|c| {
        c.get().unwrap_or_else(|| {
            let class = class_of(std::thread::current().name());
            c.set(Some(class));
            class
        })
    })
}

fn class_name(class: Class) -> &'static str {
    match class {
        Class::Title => "a title thread",
        Class::List => "a list thread",
        Class::Submit => "a submitting thread",
        Class::Ours => "a thread of ours",
    }
}

thread_local! {
    /// Makes this thread is inside.
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// Outermost makes going on now, on every thread.
static IN_FLIGHT: AtomicU64 = AtomicU64::new(0);
/// Outermost makes, and their µs, since the start (the record's Δ columns).
static FRAME: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// The longest outermost make, µs, since the record's last row.
static LONG_US: AtomicU64 = AtomicU64::new(0);
/// µs waited for the copy table's write lock since the start.
static LOCK_WAIT_US: AtomicU64 = AtomicU64::new(0);
/// The window's longest hold and longest wait of the copy table's write lock, µs.
static LOCK_MOST: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Lines of single makes in a window, at most.
pub(crate) const LINES_MOST: u32 = 20;
/// The window of the summary.
const WINDOW: Duration = Duration::from_secs(5);
/// A make this long gets a line of its own.
const LONG: Duration = Duration::from_millis(5);

/// Card copy sizes, as the store's classes go (KiB; the last: more).
pub(crate) const SIZE_CLASSES_KIB: [u64; 5] = [64, 128, 256, 512, 960];

/// The size class of a card copy of `size` bytes: the first of [`SIZE_CLASSES_KIB`] it fits in,
/// or 5 (more).
pub(crate) fn size_class(size: u64) -> usize {
    SIZE_CLASSES_KIB.iter().position(|&kib| size <= kib << 10).unwrap_or(SIZE_CLASSES_KIB.len())
}

/// Card copies by size class: given a buffer from the store, made on the spot (the window's).
static STOCK: [[AtomicU64; 6]; 2] = [const { [const { AtomicU64::new(0) }; 6] }; 2];

#[derive(Default)]
struct ByKind {
    n: u64,
    us: u64,
    over: [u64; 3],
}

struct Window {
    began: Option<Instant>,
    kinds: [ByKind; KINDS],
    lines: u32,
    unsaid: u32,
}

static WINDOW_NOW: Mutex<Window> = Mutex::new(Window {
    began: None,
    kinds: [const { ByKind { n: 0, us: 0, over: [0; 3] } }; KINDS],
    lines: 0,
    unsaid: 0,
});

/// A make being timed: the figures go in when it is dropped.
pub(crate) struct Making {
    kind: Kind,
    size: u64,
    began: Instant,
    class: Class,
    outermost: bool,
    others: u64,
}

/// Times a make of `kind` and `size` bytes from now until the answer is dropped; `None` with
/// the switch off or on a thread of ours.
#[inline]
pub(crate) fn begin(kind: Kind, size: u64) -> Option<Making> {
    if !on() {
        return None;
    }
    begin_on(kind, size)
}

#[cold]
fn begin_on(kind: Kind, size: u64) -> Option<Making> {
    let class = class();
    if class == Class::Ours {
        return None;
    }
    let outermost = DEPTH.with(|d| {
        let was = d.get();
        d.set(was + 1);
        was == 0
    });
    let others = if outermost { IN_FLIGHT.fetch_add(1, Ordering::Relaxed) } else { IN_FLIGHT.load(Ordering::Relaxed).saturating_sub(1) };
    Some(Making { kind, size, began: Instant::now(), class, outermost, others })
}

impl Drop for Making {
    fn drop(&mut self) {
        let took = self.began.elapsed();
        DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        if self.outermost {
            IN_FLIGHT.fetch_sub(1, Ordering::Relaxed);
            let us = took.as_micros() as u64;
            FRAME[0].fetch_add(1, Ordering::Relaxed);
            FRAME[1].fetch_add(us, Ordering::Relaxed);
            LONG_US.fetch_max(us, Ordering::Relaxed);
        }
        let say = {
            let mut w = WINDOW_NOW.lock().unwrap_or_else(|e| e.into_inner());
            let k = &mut w.kinds[self.kind as usize];
            k.n += 1;
            k.us += took.as_micros() as u64;
            for (i, ms) in [5, 20, 100].into_iter().enumerate() {
                if took >= Duration::from_millis(ms) {
                    k.over[i] += 1;
                }
            }
            if took < LONG {
                false
            } else if w.lines < LINES_MOST {
                w.lines += 1;
                true
            } else {
                w.unsaid += 1;
                false
            }
        };
        if say {
            let said = Said { kind: self.kind, size: self.size, class: self.class, others: self.others, took, frame: crate::frame::current() };
            if TABLE_HELD.with(Cell::get) {
                PENDING.with(|p| p.borrow_mut().push(said));
            } else {
                say_one(&said);
            }
        }
        maybe_summary();
    }
}

/// A long make, to be said.
struct Said {
    kind: Kind,
    size: u64,
    class: Class,
    others: u64,
    took: Duration,
    frame: u64,
}

thread_local! {
    /// Whether this thread holds the copy table's write lock: lines wait until it is let go.
    static TABLE_HELD: Cell<bool> = const { Cell::new(false) };
    /// Lines of long makes made while it was held.
    static PENDING: std::cell::RefCell<Vec<Said>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn say_one(m: &Said) {
    let took = m.took;
    let size = match m.kind {
        Kind::TexHostCopy => format!(" of {} K texels", m.size >> 10),
        _ if m.size == 0 => String::new(),
        _ if m.size < 1 << 20 => format!(" {} KiB", m.size >> 10),
        _ => format!(" {:.1} MiB", m.size as f64 / (1u64 << 20) as f64),
    };
    let free = crate::residency::physical_free() as f64 / 1e9;
    let card = crate::host::host()
        .and_then(|h| h.video_memory())
        .map_or_else(|| "?".to_string(), |[budget, used, ..]| format!("{:.1}/{:.1} GB", used as f64 / 1e9, budget as f64 / 1e9));
    tracing::info!(
        "a make took {:.1} ms: {}{} on {}, frame {} (others in flight {}; PC free {:.1} GB, card {})",
        took.as_secs_f64() * 1e3,
        NAMES[m.kind as usize],
        size,
        class_name(m.class),
        m.frame,
        m.others,
        free,
        card
    );
}

/// The copy table's write lock was taken after waiting `waited` for it. Lines of makes wait
/// until [`table_let_go`].
pub(crate) fn table_taken(waited: Duration) {
    TABLE_HELD.with(|h| h.set(true));
    if class() == Class::Ours {
        return;
    }
    let us = waited.as_micros() as u64;
    LOCK_WAIT_US.fetch_add(us, Ordering::Relaxed);
    LOCK_MOST[1].fetch_max(us, Ordering::Relaxed);
}

/// The copy table's write lock, held `held`, was let go: the lines that waited are said.
pub(crate) fn table_let_go(held: Duration) {
    TABLE_HELD.with(|h| h.set(false));
    if class() == Class::Ours {
        return;
    }
    LOCK_MOST[0].fetch_max(held.as_micros() as u64, Ordering::Relaxed);
    for said in PENDING.with(|p| std::mem::take(&mut *p.borrow_mut())) {
        say_one(&said);
    }
    maybe_summary();
}

/// A card copy of `size` bytes got a buffer from the store made ahead (`taken`) or one made on
/// the spot.
pub(crate) fn stock(size: u64, taken: bool) {
    if on() {
        STOCK[usize::from(!taken)][size_class(size)].fetch_add(1, Ordering::Relaxed);
    }
}

fn maybe_summary() {
    if TABLE_HELD.with(Cell::get) {
        return;
    }
    let kinds = {
        let mut w = WINDOW_NOW.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        match w.began {
            None => {
                w.began = Some(now);
                return;
            }
            Some(began) if now.duration_since(began) < WINDOW => return,
            Some(_) => {}
        }
        w.began = Some(now);
        let unsaid = std::mem::take(&mut w.unsaid);
        w.lines = 0;
        (std::mem::take(&mut w.kinds), unsaid)
    };
    let (kinds, unsaid) = kinds;
    let mut by_kind = String::new();
    for (name, k) in NAMES.iter().zip(&kinds) {
        if k.n == 0 {
            continue;
        }
        if !by_kind.is_empty() {
            by_kind.push_str("; ");
        }
        by_kind.push_str(&format!(
            "{name} {} ({:.1} ms, over 5/20/100 ms: {}/{}/{})",
            k.n,
            k.us as f64 / 1e3,
            k.over[0],
            k.over[1],
            k.over[2]
        ));
    }
    if by_kind.is_empty() {
        by_kind.push_str("none");
    }
    let mut stock = String::new();
    for (i, label) in ["64", "128", "256", "512", "960", "more"].into_iter().enumerate() {
        let taken = STOCK[0][i].swap(0, Ordering::Relaxed);
        let made = STOCK[1][i].swap(0, Ordering::Relaxed);
        if !stock.is_empty() {
            stock.push_str(", ");
        }
        stock.push_str(&format!("{label} {taken}/{made}"));
    }
    tracing::info!(
        "makes in 5 s (DARNER_MAKE_STALLS): {}; {} more lines not said; copy table lock: longest hold {:.1} ms, longest wait {:.1} ms; \
         card copies from the store/made on the spot by KiB: {}{}",
        by_kind,
        unsaid,
        LOCK_MOST[0].swap(0, Ordering::Relaxed) as f64 / 1e3,
        LOCK_MOST[1].swap(0, Ordering::Relaxed) as f64 / 1e3,
        stock,
        crate::ahead::classes_said()
    );
}

/// The record's figures: outermost makes and their µs since the start, the longest since the
/// last row (µs; swapped to 0), µs waited for the copy table's lock since the start. `None`
/// with the switch off.
pub(crate) fn row() -> Option<[u64; 4]> {
    on().then(|| {
        [
            FRAME[0].load(Ordering::Relaxed),
            FRAME[1].load(Ordering::Relaxed),
            LONG_US.swap(0, Ordering::Relaxed),
            LOCK_WAIT_US.load(Ordering::Relaxed),
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threads_are_classed_by_name() {
        assert_eq!(class_of(None), Class::Title);
        assert_eq!(class_of(Some("darner-list-3")), Class::List);
        assert_eq!(class_of(Some("darner-submit")), Class::Submit);
        assert_eq!(class_of(Some("darner-send")), Class::Submit);
        assert_eq!(class_of(Some("darner-ahead")), Class::Ours);
    }

    #[test]
    fn sizes_fall_in_the_first_class_they_fit() {
        assert_eq!(size_class(1), 0);
        assert_eq!(size_class(64 << 10), 0);
        assert_eq!(size_class((64 << 10) + 1), 1);
        assert_eq!(size_class(192 << 10), 2);
        assert_eq!(size_class(960 << 10), 4);
        assert_eq!(size_class(1 << 20), 5);
    }
}
