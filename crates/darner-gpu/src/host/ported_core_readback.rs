//! Readback objects copied back behind their writers
//! (`DARNER_PORTED_CORE_READBACK=1`, off by default; from the port source).
//!
//! The port source brings back what shaders wrote only where the title's
//! CPU reads it: the readback objects (`crate::copyback::readbacks`), which
//! are the GPU's from their creation (`crate::wcheap::registering`, with
//! `DARNER_PORTED_OWNED=1` and the title hooks of `DARNER_PORTED_HOOKS=1`).
//! Nothing of them is snapshotted, hashed, compared or fetched:
//!
//! - a list notes the ranges it declares written in one
//!   ([`HostList::note_readback`], from `Shadow::owned_writes`);
//! - at the submission one list of ours goes to the card right behind the
//!   submission's lists, in the same call (`crate::copyback::behind`): it
//!   copies each noted range from the object's card buffer into a read-back
//!   buffer of the object's size;
//! - once the submission has run the ranges are written at the title's
//!   address ([`land`], from `read_backs`), as the layer's own write, before
//!   the title is told anything of the flight;
//! - the title's read lock waits for nothing: it finds the newest copy
//!   landed (`crate::copyback::readbacks::locked`).
//!
//! So the thread that lands flights has no list, no signal and no wait of
//! its own for these, and the card runs no pass over them.
//!
//! What this file holds is the part the port source keeps in its host list:
//! the notes, the copies in the air, and the lists of ours they were
//! recorded on, which may be recorded again only once the submission has
//! run (they go back to [`SPARE`] at the list's reset).
//!
//! Without the switch nothing here is reached: no range is noted, so no
//! list is recorded and nothing lands.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use super::*;
use crate::copyback::readbacks::{Back, Writes};

/// See the file. Read once; said once when on.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("DARNER_PORTED_CORE_READBACK").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                owned = crate::shadow::ported_owned(),
                "DARNER_PORTED_CORE_READBACK=1: the ranges lists declare written in readback objects are copied behind \
                 their submission and land once it has run; no compare, no fetch, no wait (readback objects exist only \
                 with DARNER_PORTED_OWNED=1 and DARNER_PORTED_HOOKS=1)"
            );
        }
        on
    })
}

/// What a host list holds for the copies back (`Deferred::ported_readback`).
#[derive(Default)]
pub(super) struct Noted {
    /// The readback objects' ranges the list declared written since its
    /// reset.
    writes: Vec<Writes>,
    /// Copies recorded behind a submission this list ended, landed once it
    /// has run.
    backs: Vec<Back>,
    /// The lists of ours those copies were recorded on, kept until the
    /// list's reset: its submissions have run by then.
    lists: Vec<Prelude>,
}

impl Noted {
    /// At the list's reset (its last submission has run): the notes go, the
    /// lists of ours may be recorded again. Copies never landed (a list
    /// reset without `read_backs`) are let go unwritten.
    pub(super) fn clear(&mut self) {
        self.writes.clear();
        self.backs.clear();
        if !self.lists.is_empty() {
            SPARE.lock().unwrap_or_else(|e| e.into_inner()).append(&mut self.lists);
        }
    }
}

impl Drop for Noted {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Lists of ours no submission in the air uses.
static SPARE: Mutex<Vec<Prelude>> = Mutex::new(Vec::new());

/// Since the start: lists recorded behind a submission, and those that
/// could not be (no list, or the recording failed).
static RECORDED: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);

/// Lists recorded behind submissions and refused, since the start.
#[allow(dead_code)]
pub(crate) fn counts() -> [u64; 2] {
    [RECORDED.load(Relaxed), REFUSED.load(Relaxed)]
}

impl HostList {
    /// For `crate::copyback`: the list declares `[address, address + len)`
    /// of the readback object whose copy is `shadow` written (shader
    /// writes, a copy into it): copied back behind its submission.
    pub(crate) fn note_readback(&self, shadow: &std::sync::Arc<crate::shadow::Shadow>, address: usize, len: usize) {
        let end = address.saturating_add(len);
        if address == end {
            return;
        }
        let mut d = self.deferred();
        let writes = &mut d.ported_readback.writes;
        match writes.iter_mut().find(|w| std::sync::Arc::ptr_eq(&w.shadow, shadow)) {
            Some(w) => w.insert(address, end),
            None => writes.push(Writes { shadow: shadow.clone(), ranges: vec![(address, end)] }),
        }
    }

    /// For `crate::copyback`: the readback objects' ranges the list
    /// declared written since its reset ([`HostList::note_readback`]).
    pub(crate) fn readback_writes(&self) -> Vec<Writes> {
        self.deferred().ported_readback.writes.clone()
    }

    /// For `crate::copyback`: copies of readback objects recorded behind
    /// this submission of the list, landed once it has run ([`land`]).
    pub(crate) fn defer_readback_backs(&self, backs: Vec<Back>) {
        self.deferred().ported_readback.backs.extend(backs);
    }

    /// For `crate::copyback`: records the list that runs behind the
    /// submission this list ends (`record` fills it) and returns it closed.
    /// The list of ours is one no submission in the air uses, and is this
    /// list's until its reset.
    pub(crate) fn record_behind(
        &self,
        host: &Host,
        record: impl FnOnce(&ID3D12GraphicsCommandList),
    ) -> Option<ID3D12CommandList> {
        let spare = SPARE.lock().unwrap_or_else(|e| e.into_inner()).pop();
        let Some((allocator, list)) = spare.or_else(|| host.make_prelude()) else {
            REFUSED.fetch_add(1, Relaxed);
            return None;
        };
        // SAFETY: the list's last run has finished (it was spare, or is
        // new); the caller records commands on live objects.
        let recorded = unsafe {
            (|| -> windows::core::Result<ID3D12CommandList> {
                allocator.Reset()?;
                list.Reset(&allocator, None)?;
                {
                    let _m = crate::marks::copy(&list, "ours: readback objects copied back behind the lists");
                    record(&list);
                }
                list.Close()?;
                list.cast()
            })()
        };
        match recorded {
            Ok(behind) => {
                // Held whatever comes of the submission: it is on the queue.
                self.deferred().ported_readback.lists.push((allocator, list));
                RECORDED.fetch_add(1, Relaxed);
                Some(behind)
            }
            Err(e) => {
                // Not sent: nothing runs on it, and it may be tried again.
                REFUSED.fetch_add(1, Relaxed);
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| tracing::warn!(error = %e, "a list of copies back behind a submission did not record"));
                SPARE.lock().unwrap_or_else(|e| e.into_inner()).push((allocator, list));
                None
            }
        }
    }
}

/// At a submission of `runs` numbered `number`, with its lists gathered:
/// the list of ours that goes behind them, if any of them wrote a readback
/// object (`crate::copyback::behind`).
pub(super) fn behind(host: &Host, runs: &[&HostList], number: u64) -> Option<ID3D12CommandList> {
    if !on() {
        return None;
    }
    crate::copyback::behind(host, runs, number)
}

/// After `list` has run: the copies recorded behind its submission are
/// written at the title's addresses (`crate::copyback::readbacks::land`).
pub(super) fn land(list: &HostList) {
    if !on() {
        return;
    }
    let backs = std::mem::take(&mut list.deferred().ported_readback.backs);
    if !backs.is_empty() {
        crate::copyback::readbacks::land(backs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noted_ranges_join_per_object_and_go_at_the_reset() {
        // The joining of what one list declares (`Writes::insert`): touching
        // and overlapping ranges are one, others stay apart, in order.
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        let mut insert = |from: usize, to: usize| {
            let first = ranges.partition_point(|&(_, end)| end < from);
            let after = ranges.partition_point(|&(start, _)| start <= to);
            if first == after {
                ranges.insert(first, (from, to));
            } else {
                ranges[first] = (from.min(ranges[first].0), to.max(ranges[after - 1].1));
                ranges.drain(first + 1..after);
            }
        };
        insert(0x100, 0x200);
        insert(0x400, 0x500);
        insert(0x200, 0x300);
        insert(0x80, 0x90);
        insert(0x2f0, 0x410);
        assert_eq!(ranges, vec![(0x80, 0x90), (0x100, 0x500)]);
        // A list's notes: nothing held, nothing to give back.
        let mut noted = Noted::default();
        noted.clear();
        assert!(noted.writes.is_empty() && noted.backs.is_empty() && noted.lists.is_empty());
    }

    #[test]
    fn off_by_default() {
        if std::env::var_os("DARNER_PORTED_CORE_READBACK").is_none() {
            assert!(!on());
        }
    }
}
