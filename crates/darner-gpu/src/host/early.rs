//! Host copies of buffers brought up to date ahead of their submission
//! (`DARNER_REFRESH_EARLY=1`; off by default).
//!
//! A submission's refreshes are copied as it is prepared, on the thread the
//! card waits for and the helpers it waits for: 3 to 4 ms a frame in the
//! standstill scene, 1,100 copies with something new of some 10,000 looked
//! at. The title's lists stand some ten submissions in the line by then,
//! translated. Here a thread of its own takes each submission's refreshes as
//! the title submits it, asks about them, and copies what is new. The
//! submission's own refreshes stay as they are, and find what is left: what
//! was written since.
//!
//! Why nothing is stale. An early copy is an ordinary one: asked about,
//! copied under the copy's lock and noted as taken under its asking's
//! number, the notes put after the bytes ([`crate::shadow::Shadow`],
//! `copy_stale`). What the title writes after that asking is found by the
//! submission's own, under a higher number, and copied again. So the result
//! is not used for anything: it only makes the submission's look find less.
//!
//! Why nothing is seen too early. The bytes go into the copy's CPU side (and
//! up with the next submission's sends) while submissions ahead are prepared
//! or on the card. What the title's processor writes, it writes to memory no
//! submission ahead reads any more (it has no other way on the console, and
//! the refresh at the preparing, some ten submissions after the title made
//! it, stands on the same). Not so what is written in the order of the
//! submissions: by shaders, and by steps of lists (title buffer copies).
//! Copies that shaders were ever declared to write are left out
//! ([`crate::shadow::Shadow::early_ok`]; declared as a list is translated,
//! which is before any later submission's turn here), and memory a step was
//! ever recorded to write ([`crate::watch::step_writes`], likewise).
//!
//! What is sent: a copy's bytes are taken for the sends by the thread that
//! prepares. A refresh here may write some of them meanwhile: bytes of a page
//! the title wrote after the submission being prepared was made, which it
//! does not read; they are noted to go up after they are in, so with the next
//! one's.

use super::*;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Condvar};

/// `DARNER_REFRESH_EARLY=1`, where the submission's one asking and the light
/// refreshes are on (what the early copies' notes are for), and the sends are
/// taken after the refreshes, not by them.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let asked = std::env::var_os("DARNER_REFRESH_EARLY").is_some_and(|v| v == "1" || v == "2");
        let on = asked
            && crate::watch::once()
            && crate::watch::light()
            && !crate::shadow::new_batch()
            && !crate::shadow::onepass::on()
            && !upcheck::on()
            && crate::list::thin::on();
        if asked {
            tracing::info!(on, "copies of buffers are brought up to date as the title submits, ahead of the preparing (DARNER_REFRESH_EARLY)");
        }
        on
    })
}

/// `DARNER_REFRESH_EARLY=2`: copies shaders were once declared to write too,
/// while no write of theirs is pending. What keeps it right: the early copy
/// looks at that under the copy's lock and copies under it, and a write is
/// declared under it ([`crate::shadow::Shadow::writing`]). So of the two, either
/// the declaration is seen and nothing is copied, or the bytes are in, and
/// noted to go up, before it: the sends of the submission that declares it
/// are taken after its steps, and bring them up ahead of its lists, as they
/// do for bytes the title wrote just before the preparing. What the shaders
/// write comes after, and stays. Copies whose shader writes are left on the
/// card (`left`) stay out, as their CPU side does not hold those.
pub(crate) fn exact() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| on() && std::env::var_os("DARNER_REFRESH_EARLY").is_some_and(|v| v == "2"))
}

/// Whether what lists refresh is gathered as they are translated: for the
/// early copies, or for the askings made ahead in the line.
#[cfg_attr(test, allow(dead_code))]
pub(crate) fn wanted() -> bool {
    on() || crate::askline::wide()
}

/// A copy and what a list refreshes of it (title addresses, from, to).
type Item = (Arc<crate::shadow::Shadow>, usize, usize);

/// A write a list makes when it is done: address, the value (`None`: not a
/// value known now), bytes.
pub(crate) type EndWrite = (usize, Option<u64>, usize);

/// What a translated list does that is looked at before its turn.
#[derive(Default)]
pub(crate) struct Gathered {
    /// Its refreshes that may be done early (taken by the thread that does).
    items: Vec<Item>,
    /// The ranges its submission's asking asks about (title addresses).
    pub(crate) ranges: Vec<(usize, usize)>,
    /// Its parts: the memory values the queue stands at before each, and the
    /// values each writes when it is done (address, value, bytes).
    pub(crate) parts: Vec<(Vec<crate::list::ValueWait>, Vec<EndWrite>)>,
    /// Whether all of that is known (it was not held by another thread).
    pub(crate) known: bool,
}

/// What a translated list does ([`Gathered`]): `None` until the list is
/// translated.
#[derive(Default)]
pub(crate) struct Cell {
    items: Mutex<Option<Gathered>>,
    moved: Condvar,
}

impl Cell {
    /// The list is translated (or never will be): its refreshes.
    pub(crate) fn fill(&self, items: Gathered) {
        let mut held = self.items.lock().unwrap_or_else(|e| e.into_inner());
        if held.is_none() {
            *held = Some(items);
            drop(held);
            self.moved.notify_all();
        }
    }

    /// Waits for it. (Left empty: a list submitted again has its copies
    /// looked at by its submission.)
    fn take(&self) -> Vec<Item> {
        let mut held = self.items.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match held.as_mut() {
                Some(gathered) => return std::mem::take(&mut gathered.items),
                None => held = self.moved.wait(held).unwrap_or_else(|e| e.into_inner()),
            }
        }
    }

    /// Looks at what was gathered, if it was.
    pub(crate) fn look<T>(&self, f: impl FnOnce(&Gathered) -> T) -> Option<T> {
        self.items.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(f)
    }

    fn ready(&self) -> bool {
        self.items.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }
}

/// What the list `this`, just translated, does: per copy, from its first
/// refreshed byte to its last (as the submission does it, `front_spans`,
/// `Batch::copy_spans`), what it waits for and writes.
#[cfg_attr(test, allow(dead_code))]
pub(crate) fn gather(this: crate::object::This) -> Gathered {
    let mut gathered = Gathered { known: true, ..Default::default() };
    let mut at: ByCopy<usize> = ByCopy::default();
    let mut all: Vec<Item> = Vec::new();
    let mut last = (0, 0);
    crate::list::each_part(this, |waits, list| {
        let Ok(deferred) = list.deferred.try_lock() else {
            gathered.known = false;
            return;
        };
        for step in &deferred.copies {
            let Step::Refresh(shadow, address, len) = step else {
                continue;
            };
            let key = Arc::as_ptr(shadow) as usize;
            let (from, to) = (*address, *address + *len);
            let i = if last.0 == key {
                last.1
            } else {
                *at.entry(key).or_insert_with(|| {
                    all.push((shadow.clone(), from, to));
                    all.len() - 1
                })
            };
            last = (key, i);
            let item = &mut all[i];
            (item.1, item.2) = (item.1.min(from), item.2.max(to));
        }
        gathered.parts.push((waits.to_vec(), end_writes(&deferred)));
    });
    if crate::askline::wide() {
        gathered.ranges = all.iter().filter(|i| i.0.asked_ahead()).map(|i| (i.1, i.2)).collect();
    }
    if on() {
        all.retain(|i| i.0.early_ok());
        gathered.items = all;
    }
    gathered
}

/// What `deferred`'s list writes when it is done: what the waits of
/// submissions behind it can be told by ([`will_meet`]).
fn end_writes(deferred: &Deferred) -> Vec<EndWrite> {
    let value = |what: &crate::queue::Written| match what {
        crate::queue::Written::Value(v) => Some(*v),
        _ => None,
    };
    deferred.writes.iter().map(|(at, what, bytes)| (*at, value(what), *bytes)).collect()
}

/// [`end_writes`] of a list in the line, added to `out`; `false` if another
/// thread holds its steps now.
pub(crate) fn writes_at_end(list: &HostList, out: &mut Vec<EndWrite>) -> bool {
    let Ok(deferred) = list.deferred.try_lock() else {
        return false;
    };
    out.extend(end_writes(&deferred));
    true
}

/// The title submitted the lists whose cells these are.
pub(crate) fn submitted(cells: Vec<Arc<Cell>>) {
    if cells.is_empty() || !on() {
        return;
    }
    static LINE: OnceLock<Option<std::sync::mpsc::Sender<Vec<Arc<Cell>>>>> = OnceLock::new();
    let line = LINE.get_or_init(|| {
        let (give, line) = std::sync::mpsc::channel::<Vec<Arc<Cell>>>();
        std::thread::Builder::new().name("darner-early".into()).spawn(move || serve(&line)).ok().map(|_| give)
    });
    if let Some(line) = line {
        let _ = line.send(cells);
    }
}

fn serve(line: &std::sync::mpsc::Receiver<Vec<Arc<Cell>>>) {
    crate::cores::keep_many_on_fast_cores("darner-early");
    while let Ok(first) = line.recv() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut items: Vec<Item> = first.iter().flat_map(|cell| cell.take()).collect();
            // What is there already goes with it: one asking for all.
            let mut more = 1u64;
            while more < 4
                && let Ok(next) = line.try_recv()
            {
                // (In order: waited for if its lists are not translated yet,
                // after what is there is done.)
                if !next.iter().all(|cell| cell.ready()) {
                    work(&mut items);
                }
                items.extend(next.iter().flat_map(|cell| cell.take()));
                more += 1;
            }
            STATS[0].fetch_add(more, Relaxed);
            work(&mut items);
        }));
    }
}

/// Copies what is new of `items`.
fn work(items: &mut Vec<Item>) {
    if items.is_empty() {
        return;
    }
    let began = Instant::now();
    items.sort_unstable_by_key(|i| Arc::as_ptr(&i.0) as usize);
    items.dedup_by(|b, a| {
        let same = Arc::ptr_eq(&a.0, &b.0);
        if same {
            (a.1, a.2) = (a.1.min(b.1), a.2.max(b.2));
        }
        same
    });
    items.retain(|(shadow, from, to)| shadow.early_ok() && !crate::watch::step_written(*from, *to));
    STATS[2].fetch_add(items.len() as u64, Relaxed);
    let ranges: Vec<(usize, usize)> = items.iter().filter(|i| i.0.asked_ahead()).map(|i| (i.1, i.2)).collect();
    let (asked, now) = crate::watch::early_ask(&ranges);
    let asked_at = began.elapsed();
    items.retain(|(shadow, from, to)| !shadow.nothing_new_with(&asked, *from, to - from));
    STATS[1].fetch_add(1, Relaxed);
    STATS[3].fetch_add(items.len() as u64, Relaxed);
    // The long ones first.
    items.sort_unstable_by_key(|i| std::cmp::Reverse(i.2 - i.1));
    let copied = AtomicU64::new(0);
    let due = &*items;
    const AT_A_TIME: usize = 4;
    crate::land::each_early(due.len().div_ceil(AT_A_TIME), &|n| {
        for (shadow, from, to) in &due[n * AT_A_TIME..((n + 1) * AT_A_TIME).min(due.len())] {
            copied.fetch_add(shadow.update_early(*from, to - from, &asked, now) as u64, Relaxed);
        }
    });
    STATS[4].fetch_add(copied.into_inner(), Relaxed);
    STATS[5].fetch_add(asked_at.as_nanos() as u64, Relaxed);
    STATS[6].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
    items.clear();
}

/// Since the last line: submissions, batches, copies asked about, copies with
/// something new, bytes copied, nanoseconds until asked, nanoseconds in all.
static STATS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

pub(super) fn line(frames: f64) {
    if !on() {
        return;
    }
    let s: [f64; 7] = std::array::from_fn(|i| STATS[i].swap(0, Relaxed) as f64 / frames);
    tracing::info!(
        "refreshes ahead of the preparing per frame (DARNER_REFRESH_EARLY=1): {:.1} submissions in {:.1} batches, {:.0} copies asked about, \
         {:.0} with something new, {:.1} MB; {:.2} ms gathering and asking, {:.2} ms in all (on a thread of its own)",
        s[0],
        s[1],
        s[2],
        s[3],
        s[4] / (1 << 20) as f64,
        s[5] / 1e6,
        s[6] / 1e6
    );
}

#[cfg(test)]
mod tests {
    use super::Cell;

    #[test]
    fn a_cell_gives_its_items_once_and_keeps_the_first_filling() {
        let cell = Cell::default();
        assert!(!cell.ready());
        cell.fill(Default::default());
        assert!(cell.ready());
        assert!(cell.take().is_empty());
        // (Filled again as its recording goes: nothing waits for ever.)
        cell.fill(Default::default());
        assert!(cell.take().is_empty());
    }
}
