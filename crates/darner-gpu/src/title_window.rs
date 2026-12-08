//! `DARNER_DLSS_WINDOW_HOLD=1` (on in play mode, old tracker #238, #291): the title's address window kept
//! whole while NVIDIA's libraries load.
//!
//! The title reserves its memory in [4 GiB, 128 GiB) (`darner_hle::modules::xmem`), the window
//! the card's by-address directory reaches. Loading DLSS (`slSetD3DDevice`: NGX and CUDA) made two
//! private reservations of 36,864 MB at 0xf00000000 and 20,480 MB at 0x1800000000 on an RTX 4080,
//! the same round addresses at every start and only with DLSS: 105.8 GB of the window reserved
//! against 57.8 GB without it, its largest free run 4.0 GB against 53 GB. The title's 6.5 GB heap
//! then found no room at first, and on smaller PCs a 2.2-2.5 GB request was refused and the title
//! ended.
//!
//! With the switch, every free run of the window is reserved (address space only) for the time
//! of the load, so the driver's reservations go elsewhere, and given back after it. The title's
//! own reservations that pick their place wait for that time ([`allocating`]).

use std::sync::{RwLock, RwLockReadGuard};

/// The window: [4 GiB, 2^37).
const LOWEST: usize = 4 << 30;
const HIGHEST: usize = 1 << 37;
/// Windows' allocation granularity.
const GRANULE: usize = 64 << 10;

static GATE: RwLock<()> = RwLock::new(());

/// Held by the title's reservations that pick their own place in the window, so none falls in
/// the time the window is held.
pub fn allocating() -> RwLockReadGuard<'static, ()> {
    GATE.read().unwrap_or_else(|e| e.into_inner())
}

fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("DARNER_DLSS_WINDOW_HOLD"))
}

/// The window's free runs reserved, given back when dropped.
pub(crate) struct Hold {
    runs: Vec<usize>,
    bytes: usize,
    _gate: std::sync::RwLockWriteGuard<'static, ()>,
}

/// Holds the window when the switch is on.
pub(crate) fn hold() -> Option<Hold> {
    if !on() {
        return None;
    }
    let gate = GATE.write().unwrap_or_else(|e| e.into_inner());
    let (runs, bytes) = reserve_free_runs();
    tracing::info!(runs = runs.len(), mb = bytes >> 20, "title window held while NVIDIA's libraries load (DARNER_DLSS_WINDOW_HOLD=1)");
    Some(Hold { runs, bytes, _gate: gate })
}

impl Drop for Hold {
    fn drop(&mut self) {
        release(&self.runs);
        tracing::info!(runs = self.runs.len(), mb = self.bytes >> 20, "title window given back");
    }
}

/// The free runs of the window as granule-aligned (start, length).
fn free_runs(query: impl Fn(usize) -> Option<(usize, usize, bool)>) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut at = LOWEST;
    while at < HIGHEST {
        let Some((base, size, free)) = query(at) else { break };
        let end = base.saturating_add(size).min(HIGHEST);
        if free {
            let start = at.max(base).next_multiple_of(GRANULE);
            let stop = end / GRANULE * GRANULE;
            if stop > start {
                out.push((start, stop - start));
            }
        }
        if end <= at {
            break;
        }
        at = end;
    }
    out
}

#[cfg(windows)]
fn reserve_free_runs() -> (Vec<usize>, usize) {
    use std::ffi::c_void;
    use windows_sys::Win32::System::Memory::{MEM_FREE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_NOACCESS, VirtualAlloc, VirtualQuery};
    let query = |at: usize| {
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a query of our own address space into a structure of ours.
        let n = unsafe { VirtualQuery(at as *const c_void, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
        (n != 0).then_some((info.BaseAddress as usize, info.RegionSize, info.State == MEM_FREE))
    };
    let (mut runs, mut bytes) = (Vec::new(), 0);
    for (start, len) in free_runs(query) {
        // SAFETY: address space only, in a run that was free.
        let got = unsafe { VirtualAlloc(start as *const c_void, len, MEM_RESERVE, PAGE_NOACCESS) };
        if !got.is_null() {
            runs.push(got as usize);
            bytes += len;
        }
    }
    (runs, bytes)
}

#[cfg(not(windows))]
fn reserve_free_runs() -> (Vec<usize>, usize) {
    (Vec::new(), 0)
}

#[cfg(windows)]
fn release(runs: &[usize]) {
    use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
    for &at in runs {
        // SAFETY: a reservation of ours, released whole.
        unsafe { VirtualFree(at as *mut std::ffi::c_void, 0, MEM_RELEASE) };
    }
}

#[cfg(not(windows))]
fn release(_: &[usize]) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_runs_are_cut_to_granules_inside_the_window() {
        const G: usize = GRANULE;
        // A taken run, a free one off the granule, a taken one, a free one past the top.
        let regions = [
            (LOWEST, 10 * G, false),
            (LOWEST + 10 * G, 5 * G + 4096, true),
            (LOWEST + 15 * G + 4096, 3 * G - 4096, false),
            (LOWEST + 18 * G, HIGHEST, true),
        ];
        let query = |at: usize| regions.iter().find(|(b, s, _)| at >= *b && at < b + s).copied();
        let runs = free_runs(query);
        assert_eq!(runs, [(LOWEST + 10 * G, 5 * G), (LOWEST + 18 * G, HIGHEST - LOWEST - 18 * G)]);
    }

    #[cfg(windows)]
    #[test]
    fn a_hold_leaves_no_free_run_and_gives_all_back() {
        let (runs, bytes) = reserve_free_runs();
        assert!(bytes > 0);
        let free_now: usize = free_runs(|at| {
            use windows_sys::Win32::System::Memory::{MEM_FREE, MEMORY_BASIC_INFORMATION, VirtualQuery};
            let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
            (n != 0).then_some((info.BaseAddress as usize, info.RegionSize, info.State == MEM_FREE))
        })
        .iter()
        .map(|r| r.1)
        .sum();
        // (Other test threads may free a little meanwhile.)
        assert!(free_now < bytes / 100, "{free_now} of {bytes} still free");
        release(&runs);
    }
}
