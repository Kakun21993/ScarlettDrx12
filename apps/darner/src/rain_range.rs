//! The rain collision volume's height range, taken with the view it belongs
//! to (on by default; `DARNER_RAIN_RANGE=0` leaves the title's code as it
//! is).
//!
//! In rain the title draws a top-down depth map of the scene around the
//! camera (the rain collision phase), and `pass_weathering_heightmap_build`
//! turns it into the map of world heights that the fog march and the
//! weathering read: height = top + depth * (bottom - top). The phase's
//! update, in the game tick, writes the view and the top and bottom
//! together. At the update/render sync the phase's prepare copies the view
//! for the depth draws, but not the top and bottom: the build reads those
//! from the phase when the render thread records it, and by then the next
//! frame's tick may have written the next frame's. A frame's depth is then
//! read with the next frame's range and every height of the map is wrong
//! for that frame: the ground fog jumps for a frame whenever the range
//! changes. Nothing in the title orders the two.
//!
//! So the pair is copied where the view is, right after the prepare
//! ([`prepared`]), and the build's two reads are pointed at the copy
//! ([`read`]). The places: `darner_game::hooks::RainHeightRange`.
//!
//! Ported from CNF-Larp / larp (larpcity), `crates/larp-hle/src/rainrange.rs`
//! and `apps/larp/src/hooks.rs` `rain_height_range` (GPL-3.0-or-later): the
//! same detour, call sites and copy. New here: the switch, every place
//! compared before anything goes in, and the diagnostics count as a line at
//! most every 30 s instead of the report's.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering, Ordering::Relaxed};

use darner_game::hooks::RainHeightRange;
use darner_hle::heap_announce as log;

static TABLE: OnceLock<RainHeightRange> = OnceLock::new();
/// The top and the bottom as the phase had them at its last prepare (the
/// floats' bits), laid out as the phase has them: the title's two loads
/// read them here.
static RANGE: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];
/// `pass_rain_collision_render_prepare_q` as it was.
static PREPARE_ORIGINAL: AtomicUsize = AtomicUsize::new(0);

/// The phase's prepare has copied its view for the draws: the range that
/// goes with that view is copied too.
///
/// # Safety
/// `phase` is the rain collision phase object, whose prepare just ran.
unsafe fn prepared(phase: usize) {
    let Some(table) = TABLE.get() else { return };
    // SAFETY: two floats of the phase object (the caller); read as bits.
    let pair = unsafe { ((phase + table.range_at) as *const [u32; 2]).read_unaligned() };
    RANGE[0].store(pair[0], Relaxed);
    RANGE[1].store(pair[1], Relaxed);
    #[cfg(feature = "diagnostics")]
    count::PHASE.store(phase, Relaxed);
}

/// What the build's two calls of the phase's getter get: an address whose
/// `range_at` is the copy, so the load after each call reads the top or
/// the bottom of the last prepare.
fn read() -> usize {
    let range_at = TABLE.get().map_or(0, |t| t.range_at);
    #[cfg(feature = "diagnostics")]
    count::read(range_at);
    (RANGE.as_ptr() as usize).wrapping_sub(range_at)
}

/// In place of `pass_rain_collision_render_prepare_q(phase)`: the function
/// copies the phase's view for its depth draws, then the range that goes
/// with that view is copied.
extern "system" fn prepare_hook(phase: usize) -> u64 {
    // SAFETY: the function as it was, with its own argument.
    let original: extern "system" fn(usize) -> u64 = unsafe { std::mem::transmute(PREPARE_ORIGINAL.load(Ordering::Acquire)) };
    let result = original(phase);
    // SAFETY: the rain collision phase object, whose prepare this is.
    unsafe { prepared(phase) };
    result
}

/// In place of `pass_rain_collision_phase_get()` at the height map build's
/// two calls: the load after each reads the copy's top or bottom.
extern "system" fn read_hook() -> usize {
    read()
}

/// Diagnostics: how often the copy differed from the phase's own range at
/// the build's reads, which is how often the title would have read a range
/// that was not its depth's.
#[cfg(feature = "diagnostics")]
mod count {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
    use std::time::Instant;

    use darner_hle::heap_announce as log;

    /// The least time between two lines of the count.
    const LINE_EVERY_MS: u64 = 30_000;

    /// The phase object, from its prepare.
    pub(super) static PHASE: AtomicUsize = AtomicUsize::new(0);
    /// The build's reads (two a frame), and those at which the phase's own
    /// range was not the copy's.
    static READS: AtomicU64 = AtomicU64::new(0);
    static MOVED: AtomicU64 = AtomicU64::new(0);
    /// When the last line was written (ms since [`START`] + 1; 0: none yet).
    static LAST_LINE: AtomicU64 = AtomicU64::new(0);
    static START: OnceLock<Instant> = OnceLock::new();

    pub(super) fn read(range_at: usize) {
        READS.fetch_add(1, Relaxed);
        let phase = PHASE.load(Relaxed);
        if phase == 0 {
            return;
        }
        // SAFETY: two floats of the phase object, which lives as long as
        // the title's render phases; the tick may be writing them, and
        // either value is a range it had.
        let live = unsafe { ((phase + range_at) as *const [u32; 2]).read_volatile() };
        let copy = [super::RANGE[0].load(Relaxed), super::RANGE[1].load(Relaxed)];
        MOVED.fetch_add(u64::from(live != copy), Relaxed);
        let now = START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1;
        let last = LAST_LINE.load(Relaxed);
        if now >= last + LINE_EVERY_MS && LAST_LINE.compare_exchange(last, now, Relaxed, Relaxed).is_ok() {
            let reads = READS.swap(0, Relaxed);
            let moved = MOVED.swap(0, Relaxed);
            log::info(format_args!(
                "rain height range since the last line: read {reads} times by the height map's build from the copy \
                 taken at the phase's prepare, {moved} of them after the phase's own range had moved on"
            ));
        }
    }
}

/// Whether `DARNER_RAIN_RANGE=0` asks to leave the title's code as it is.
fn off() -> bool {
    std::env::var("DARNER_RAIN_RANGE").is_ok_and(|v| v.trim() == "0")
}

/// The places of `r` whose bytes in the image at `base` differ, as text.
fn differences(r: &RainHeightRange, base: usize) -> Vec<String> {
    let mut places = vec![("prepare", r.prepare.rva, r.prepare.entry)];
    for site in &r.reads {
        places.push(("height map build's call", site.rva, &site.bytes[..]));
    }
    let mut bad = Vec::new();
    for (what, rva, want) in places {
        // SAFETY: the table is for this exact image (its hash), mapped at
        // `base`; a read of its code.
        let got = unsafe { std::slice::from_raw_parts((base + rva) as *const u8, want.len()) };
        if got != want {
            bad.push(format!("{what} at title+{rva:#x}: {got:02x?}, expected {want:02x?}"));
        }
    }
    bad
}

/// Detours the rain collision phase's prepare and points the height map
/// build's two reads of the phase's height range at the copy, in the image
/// at `base`, if it is a build we have them for and the switch does not say
/// 0: the build then turns a frame's depth into heights with the range that
/// depth was drawn with, not with what the next tick has made of it. Every
/// place is compared first, and nothing is placed, with one warning, when
/// one differs. Call once, before the title runs.
pub fn install(blake3_hex: &str, base: usize) {
    const WITHOUT: &str = "the height map's build reads the range as the tick leaves it (ground fog and rain heights off for a frame when it changes)";
    if off() {
        log::info(format_args!("hook: rain height range left as the title has it (DARNER_RAIN_RANGE=0)"));
        return;
    }
    let Some(r) = darner_game::hooks::hooks(blake3_hex).and_then(|h| h.rain_height_range) else {
        log::say(true, format_args!("hook: none for this build (rain height range): {WITHOUT}"));
        return;
    };
    let bad = differences(&r, base);
    if !bad.is_empty() {
        log::say(true, format_args!("hook: rain height range not placed, the image differs: {}; {WITHOUT}", bad.join("; ")));
        return;
    }
    let _ = TABLE.set(r);
    let f = &r.prepare;
    // SAFETY: the table is for this exact image (its hash), mapped at `base`
    // (its bytes compared above), and no title code runs yet; the hook has
    // the function's signature.
    if let Err(e) = unsafe { darner_loader::detour(base + f.rva, f.entry, f.rip_relative, prepare_hook as *const () as usize, &PREPARE_ORIGINAL) } {
        log::say(true, format_args!("hook: rain height range: pass_rain_collision_render_prepare_q at title+{:#x} not placed: {e}; {WITHOUT}", f.rva));
        return;
    }
    for site in &r.reads {
        // SAFETY: a direct call of this exact image, compared above; the hook
        // has the called function's signature; no title code runs yet.
        if let Err(e) = unsafe { darner_loader::call_site(base + site.rva, &site.bytes, read_hook as *const () as usize) } {
            panic!(
                "the height map build's call at title+{:#x} not changed after it was compared: {e}; its two reads would be of different ranges",
                site.rva
            );
        }
    }
    log::info(format_args!(
        "hook: rain height range on (DARNER_RAIN_RANGE=0 turns it off): pass_rain_collision_render_prepare_q at title+{:#x} copies the range (phase+{:#x}) with the view; the height map build's calls at title+{:#x} and title+{:#x} read the copy",
        f.rva, r.range_at, r.reads[0].rva, r.reads[1].rva
    ));
}
