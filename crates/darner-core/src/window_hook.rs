//! In-process window hook registry replacing Windows `SetPropW`/`GetPropW`
//! string properties (which allocate from the shared Global Atom Table).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};

use crate::FastHashMap;

const SLOTS: usize = 32;

struct Slot {
    hwnd: AtomicUsize,
    proc: AtomicUsize,
    backdrop: AtomicUsize,
}

impl Slot {
    const fn new() -> Self {
        Self {
            hwnd: AtomicUsize::new(0),
            proc: AtomicUsize::new(0),
            backdrop: AtomicUsize::new(0),
        }
    }
}

static SLOTS_TABLE: [Slot; SLOTS] = [const { Slot::new() }; SLOTS];
static OVERFLOW_COUNT: AtomicUsize = AtomicUsize::new(0);
static OVERFLOW: RwLock<Option<FastHashMap<usize, (usize, usize)>>> = RwLock::new(None);
static WRITE_LOCK: Mutex<()> = Mutex::new(());

fn read_slot(hwnd: usize) -> Option<(usize, usize)> {
    if hwnd == 0 {
        return None;
    }
    for slot in &SLOTS_TABLE {
        if slot.hwnd.load(Ordering::Acquire) == hwnd {
            let proc = slot.proc.load(Ordering::Acquire);
            let backdrop = slot.backdrop.load(Ordering::Acquire);
            if slot.hwnd.load(Ordering::Acquire) == hwnd {
                return Some((proc, backdrop));
            }
        }
    }
    if OVERFLOW_COUNT.load(Ordering::Acquire) != 0 {
        let guard = OVERFLOW.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(map) = guard.as_ref()
            && let Some(&pair) = map.get(&hwnd)
        {
            return Some(pair);
        }
    }
    None
}

fn upsert(hwnd: usize, update: impl FnOnce(&mut (usize, usize))) {
    if hwnd == 0 {
        return;
    }
    let _write = WRITE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for slot in &SLOTS_TABLE {
        if slot.hwnd.load(Ordering::Acquire) == hwnd {
            let mut pair = (slot.proc.load(Ordering::Relaxed), slot.backdrop.load(Ordering::Relaxed));
            update(&mut pair);
            slot.proc.store(pair.0, Ordering::Release);
            slot.backdrop.store(pair.1, Ordering::Release);
            return;
        }
    }
    if OVERFLOW_COUNT.load(Ordering::Relaxed) != 0 {
        let mut guard = OVERFLOW.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(map) = guard.as_mut()
            && let Some(entry) = map.get_mut(&hwnd)
        {
            update(entry);
            return;
        }
    }
    let mut pair = (0, 0);
    update(&mut pair);
    for slot in &SLOTS_TABLE {
        if slot.hwnd.load(Ordering::Acquire) == 0 {
            slot.proc.store(pair.0, Ordering::Release);
            slot.backdrop.store(pair.1, Ordering::Release);
            slot.hwnd.store(hwnd, Ordering::Release);
            return;
        }
    }
    let mut guard = OVERFLOW.write().unwrap_or_else(std::sync::PoisonError::into_inner);
    let map = guard.get_or_insert_with(FastHashMap::default);
    map.insert(hwnd, pair);
    OVERFLOW_COUNT.store(map.len(), Ordering::Release);
}

/// Associates the title's original window procedure with `hwnd`.
pub fn set_title_proc(hwnd: usize, proc: usize) {
    upsert(hwnd, |pair| pair.0 = proc);
}

/// Returns the title's original window procedure pointer stored for `hwnd` (0 if absent).
#[must_use]
pub fn title_proc(hwnd: usize) -> usize {
    read_slot(hwnd).map_or(0, |pair| pair.0)
}

/// Returns whether `hwnd` has been hooked with a non-zero title procedure.
#[must_use]
pub fn is_hooked(hwnd: usize) -> bool {
    title_proc(hwnd) != 0
}

/// Associates a fullscreen black backdrop window handle with `hwnd`.
pub fn set_backdrop(hwnd: usize, backdrop: usize) {
    upsert(hwnd, |pair| pair.1 = backdrop);
}

/// Returns the fullscreen backdrop window handle stored for `hwnd` (0 if absent).
#[must_use]
pub fn backdrop(hwnd: usize) -> usize {
    read_slot(hwnd).map_or(0, |pair| pair.1)
}

/// Clears and returns the fullscreen backdrop window handle stored for `hwnd` (0 if absent).
pub fn take_backdrop(hwnd: usize) -> usize {
    if hwnd == 0 {
        return 0;
    }
    let _write = WRITE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for slot in &SLOTS_TABLE {
        if slot.hwnd.load(Ordering::Acquire) == hwnd {
            let prev = slot.backdrop.swap(0, Ordering::AcqRel);
            return prev;
        }
    }
    if OVERFLOW_COUNT.load(Ordering::Acquire) != 0 {
        let mut guard = OVERFLOW.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(map) = guard.as_mut()
            && let Some(entry) = map.get_mut(&hwnd)
        {
            return std::mem::replace(&mut entry.1, 0);
        }
    }
    0
}

/// Removes `hwnd` from the registry and returns `(title_proc, backdrop)`.
pub fn remove(hwnd: usize) -> (usize, usize) {
    if hwnd == 0 {
        return (0, 0);
    }
    let _write = WRITE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for slot in &SLOTS_TABLE {
        if slot.hwnd.load(Ordering::Acquire) == hwnd {
            let proc = slot.proc.load(Ordering::Relaxed);
            let backdrop = slot.backdrop.load(Ordering::Relaxed);
            slot.hwnd.store(0, Ordering::Release);
            slot.proc.store(0, Ordering::Release);
            slot.backdrop.store(0, Ordering::Release);
            return (proc, backdrop);
        }
    }
    if OVERFLOW_COUNT.load(Ordering::Acquire) != 0 {
        let mut guard = OVERFLOW.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(map) = guard.as_mut()
            && let Some(pair) = map.remove(&hwnd)
        {
            OVERFLOW_COUNT.store(map.len(), Ordering::Release);
            return pair;
        }
    }
    (0, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_lifecycle_and_backdrop() {
        let hwnd = 0xDEAD_0001usize;
        assert!(!is_hooked(hwnd));
        assert_eq!(title_proc(hwnd), 0);
        assert_eq!(backdrop(hwnd), 0);

        set_title_proc(hwnd, 0x1234_5678);
        assert!(is_hooked(hwnd));
        assert_eq!(title_proc(hwnd), 0x1234_5678);

        set_backdrop(hwnd, 0x9999_0000);
        assert_eq!(backdrop(hwnd), 0x9999_0000);
        assert_eq!(take_backdrop(hwnd), 0x9999_0000);
        assert_eq!(backdrop(hwnd), 0);

        set_backdrop(hwnd, 0x7777_0000);
        assert_eq!(remove(hwnd), (0x1234_5678, 0x7777_0000));
        assert!(!is_hooked(hwnd));
        assert_eq!(backdrop(hwnd), 0);
        assert_eq!(remove(hwnd), (0, 0));
    }

    #[test]
    fn overflow_beyond_fixed_slots_works_cleanly() {
        let base = 0xBEEF_0000usize;
        let count = SLOTS + 12;
        for i in 0..count {
            let hwnd = base + i;
            set_title_proc(hwnd, 0x1000 + i);
            set_backdrop(hwnd, 0x2000 + i);
        }
        for i in 0..count {
            let hwnd = base + i;
            assert!(is_hooked(hwnd));
            assert_eq!(title_proc(hwnd), 0x1000 + i);
            assert_eq!(backdrop(hwnd), 0x2000 + i);
        }
        for i in 0..count {
            let hwnd = base + i;
            assert_eq!(remove(hwnd), (0x1000 + i, 0x2000 + i));
            assert!(!is_hooked(hwnd));
        }
    }

    #[test]
    fn concurrent_readers_and_writers_never_observe_torn_state() {
        let hwnd = 0xCAFE_1000usize;
        set_title_proc(hwnd, 0xAAAA_0001);
        std::thread::scope(|s| {
            let reader = s.spawn(|| {
                for _ in 0..10_000 {
                    let p = title_proc(hwnd);
                    assert!(p == 0 || p == 0xAAAA_0001 || p == 0xAAAA_0002);
                }
            });
            for i in 0..500 {
                set_title_proc(hwnd, if i % 2 == 0 { 0xAAAA_0001 } else { 0xAAAA_0002 });
                set_backdrop(hwnd, 0xBBBB_0000 + i);
                if i % 5 == 0 {
                    let _ = take_backdrop(hwnd);
                }
            }
            reader.join().unwrap();
        });
        let _ = remove(hwnd);
    }
}
