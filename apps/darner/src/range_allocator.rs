//! The title's 16-bit range allocator made safe between its workers (on by
//! default; `DARNER_RANGE_ALLOCATOR_FIX=0` leaves the title's code as it is).
//! Two defects of the title's: its slot ensure reads a slot's two sizes
//! outside the allocator's lock and only then runs helpers that each lock
//! around themselves, so two workers can both pass the size test on one slot
//! and overwrite a live node (the free lists take a cycle a walker spins on
//! for good, or a link becomes -1); and `is_free_node(-1)` is true, so the
//! "mint a node" path hands -1 to the merge, which scales it by the node's 20
//! bytes and writes far outside the array. With more recording threads than
//! the console build has (`crate::subrender`) the race is likelier.
//!
//! Ported from Victory-xmem's `crates/victory-loader/src/range_allocator.rs`
//! (upstream PR #466, by vMohammad24, GPL-3.0-or-later), as carried by
//! Gimzzy-Larp 2.0.0 (GPL-3.0-or-later, `apps/larp/src/hooks.rs`
//! `range_allocator`): the same two fixes at the same sites, with
//! `darner_loader::detour` building the relay, the copy of the displaced
//! prologue and the jump back. New here: the switch, and a count of the
//! wrapper's calls in a debug line every 65,536 of them, to see whether the
//! path is hot (the title's lock object's layout is not known, so whether a
//! call found it held by another thread is not counted).

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use darner_hle::heap_announce as log;

/// `slot_ensure(this, size, slot)` as it was.
static SLOT_ENSURE_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
/// The allocator's recursive critical section, as the image has it: the
/// object, the lock and the unlock.
static ALLOCATOR_LOCK_OBJECT: AtomicUsize = AtomicUsize::new(0);
static ALLOCATOR_LOCK: AtomicUsize = AtomicUsize::new(0);
static ALLOCATOR_UNLOCK: AtomicUsize = AtomicUsize::new(0);
/// The allocator's capacity, watermark and two list heads, and whether the
/// one-shot log of them has run.
static RANGE_GLOBALS: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];
static RANGE_LOGGED: AtomicBool = AtomicBool::new(false);
/// Calls of the wrapper.
static CALLS: AtomicU64 = AtomicU64::new(0);

/// The slot ensure's arguments and result, and the lock's one argument.
type SlotEnsureFn = unsafe extern "system" fn(usize, u32, usize) -> usize;
type LockFn = unsafe extern "system" fn(usize);

/// Says once what the allocator's globals hold: the node array's capacity,
/// the free-range watermark and the two reserved list heads, and whether the
/// heads are the init's adjacent top pair (values `capacity-2`/`capacity-1`,
/// one apart; the globals themselves sit two bytes apart). That is what makes
/// the free-node patch's `jbe` exactly the out-of-range half.
fn range_geometry_once() {
    if RANGE_LOGGED.swap(true, Ordering::Relaxed) {
        return;
    }
    // SAFETY: the title's four globals in its mapped image, read as the title
    // writes them (a u32 and three u16); this is a diagnostic of values the
    // allocator keeps for the run.
    let (capacity, watermark, head_a, head_b) = unsafe {
        (
            (RANGE_GLOBALS[0].load(Ordering::Relaxed) as *const u32).read_volatile(),
            (RANGE_GLOBALS[1].load(Ordering::Relaxed) as *const u16).read_volatile(),
            (RANGE_GLOBALS[2].load(Ordering::Relaxed) as *const u16).read_volatile(),
            (RANGE_GLOBALS[3].load(Ordering::Relaxed) as *const u16).read_volatile(),
        )
    };
    log::info(format_args!(
        "hook: range allocator's nodes {capacity}, watermark {watermark}, heads {head_a} {head_b} (adjacent, capacity-2/capacity-1: {})",
        head_a.wrapping_add(1) == head_b
    ));
}

/// In place of the title's slot ensure: the slot's A and B sizes are read,
/// the four free/alloc helpers are called and the tail call runs as one step
/// under the allocator's own lock, so two workers cannot both pass the size
/// test on one slot and overwrite a live node. The helpers take the same
/// object and it is recursive (its lock counts its owner's re-entries), so
/// their own lock/unlock nest. The original runs with its own arguments and
/// its result is returned unchanged; nothing between the lock and the unlock
/// can unwind (the original is the title's code).
unsafe extern "system" fn slot_ensure_locked(this: usize, size: u32, slot: usize) -> usize {
    // SAFETY: all three are stored before the detour is placed and never change.
    let (lock, unlock, original) = unsafe {
        (
            std::mem::transmute::<usize, LockFn>(ALLOCATOR_LOCK.load(Ordering::Relaxed)),
            std::mem::transmute::<usize, LockFn>(ALLOCATOR_UNLOCK.load(Ordering::Relaxed)),
            std::mem::transmute::<usize, SlotEnsureFn>(SLOT_ENSURE_ORIGINAL.load(Ordering::Acquire)),
        )
    };
    let object = ALLOCATOR_LOCK_OBJECT.load(Ordering::Relaxed);
    range_geometry_once();
    let calls = CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    if calls & 0xFFFF == 0 {
        log::say(false, format_args!("hook: range allocator's slot ensure: {calls} calls under the allocator's lock"));
    }
    // SAFETY: the allocator's own object and entry points, and the body as it
    // was with its own arguments.
    unsafe {
        lock(object);
        let out = original(this, size, slot);
        unlock(object);
        out
    }
}

/// Whether `DARNER_RANGE_ALLOCATOR_FIX=0` asks to leave the title's code as it is.
fn off() -> bool {
    std::env::var("DARNER_RANGE_ALLOCATOR_FIX").is_ok_and(|v| v.trim() == "0")
}

/// Wraps the title's range allocator's slot ensure in the allocator's own
/// lock and makes its free-node check reject the -1 link, in the image at
/// `base`, if it is a build we have them for
/// (`darner_game::hooks::RangeAllocator`) and the switch does not say 0.
/// Each part compares the bytes it replaces first and is left out alone, with
/// a warning, when they differ. Call once, before the title runs.
pub fn install(blake3_hex: &str, base: usize) {
    const WITHOUT: &str = "the allocator's hang and its -1 write are not fixed";
    if off() {
        log::info(format_args!("hook: range allocator left as the title has it (DARNER_RANGE_ALLOCATOR_FIX=0)"));
        return;
    }
    let Some(r) = darner_game::hooks::hooks(blake3_hex).and_then(|h| h.range_allocator.as_ref()) else {
        log::say(true, format_args!("hook: none for this build (range allocator): {WITHOUT}"));
        return;
    };
    for (slot, rva) in RANGE_GLOBALS.iter().zip([r.capacity, r.watermark, r.head_a, r.head_b]) {
        slot.store(base + rva, Ordering::Relaxed);
    }
    ALLOCATOR_LOCK_OBJECT.store(base + r.lock_object, Ordering::Relaxed);
    ALLOCATOR_LOCK.store(base + r.lock, Ordering::Relaxed);
    ALLOCATOR_UNLOCK.store(base + r.unlock, Ordering::Relaxed);
    let f = &r.slot_ensure;
    // SAFETY: the table is for this exact image (its hash), mapped at `base`;
    // the entry bytes are whole instructions with no RIP-relative operand and
    // no branch into them, and no title code runs yet.
    let placed = match unsafe {
        darner_loader::detour(base + f.rva, f.entry, f.rip_relative, slot_ensure_locked as *const () as usize, &SLOT_ENSURE_ORIGINAL)
    } {
        Ok(()) => true,
        Err(e) => {
            log::say(true, format_args!("hook: range allocator's slot ensure at title+{:#x} not placed: {e}; {WITHOUT}", f.rva));
            false
        }
    };
    let p = &r.is_free_node_head;
    // SAFETY: as above; the patch replaces bytes it compares first with as many.
    let patched = match unsafe { darner_loader::patch(base + p.rva, p.old, p.new) } {
        Ok(()) => true,
        Err(e) => {
            log::say(true, format_args!("hook: range allocator's free-node check at title+{:#x} not patched: {e}; {WITHOUT}", p.rva));
            false
        }
    };
    log::info(format_args!(
        "hook: range allocator fix on (DARNER_RANGE_ALLOCATOR_FIX=0 turns it off): slot ensure under the allocator's lock {}, free-node check rejects -1 {}",
        if placed { "placed" } else { "NOT placed" },
        if patched { "patched" } else { "NOT patched" }
    ));
}

#[cfg(test)]
mod tests {
    const RETAIL_BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

    fn range_allocator() -> darner_game::hooks::RangeAllocator {
        darner_game::hooks::hooks(RETAIL_BUILD).and_then(|h| h.range_allocator).expect("the build's entry")
    }

    /// The free-node patch changes one byte of the check, `je` to `jbe`: same
    /// length, same target, so the free set only ever narrows.
    #[test]
    fn the_free_node_check_rejects_the_negative_index() {
        let p = range_allocator().is_free_node_head;
        assert_eq!(p.old.len(), p.new.len());
        assert_eq!(p.old[7], 0x74, "je short");
        assert_eq!(p.new[7], 0x76, "jbe short");
        assert_eq!(&p.old[..7], &p.new[..7], "the compare is as it was");
        assert_eq!(p.old[8], p.new[8], "the same target");
        assert_eq!(p.old.iter().zip(p.new).filter(|(old, new)| old != new).count(), 1);
    }

    /// The slot ensure's prologue is whole instructions that fit a detour's
    /// displacement (5 to 19 bytes) and hold no RIP-relative operand, so the
    /// detour can move it to its copy (`darner_loader::detour`).
    #[test]
    fn the_slot_ensure_prologue_fits_a_detour() {
        let f = range_allocator().slot_ensure;
        assert_eq!(f.entry.len(), 15);
        assert!((5..=19).contains(&f.entry.len()));
        assert!(f.rip_relative.is_empty());
    }

    /// The allocator's globals sit where the init reads and writes them: the
    /// capacity's dword, then the watermark and the two heads as u16s, the
    /// heads two bytes apart.
    #[test]
    fn the_allocator_geometry_is_the_one_the_init_sets() {
        let r = range_allocator();
        assert_eq!(r.watermark, r.capacity + 0x12);
        assert_eq!(r.head_a, r.capacity + 0x14);
        assert_eq!(r.head_b, r.capacity + 0x16);
        assert_eq!(r.head_b - r.head_a, 2);
    }

    /// The lock and unlock entries are the ones the stream pager's table
    /// already names for the title's recursive lock.
    #[test]
    fn the_lock_entries_are_the_stream_pagers() {
        let r = range_allocator();
        let pager = darner_game::hooks::hooks(RETAIL_BUILD).and_then(|h| h.stream_pager).expect("the pager's entry");
        assert_eq!((r.lock, r.unlock), (pager.lock_fn, pager.unlock_fn));
    }
}
