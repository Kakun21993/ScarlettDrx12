//! The layer's heap by allocation site (with `DARNER_RAM_CENSUS=1` only): a
//! sampled profile of the blocks live in the global allocator.
//!
//! The global allocator is [`Heap`], which forwards every call to mimalloc
//! untouched. Until [`heap_profile_start`] (the launcher calls it with the
//! census switch) each call costs one relaxed load more. After it, each
//! thread counts the bytes it allocates down from [`INTERVAL`]; the block
//! that reaches zero is a sample, weighing the larger of its size and the
//! interval (so a block of 4 MiB weighs 4 MiB, a small one stands for the
//! 512 KiB allocated around it). A sample keeps its call's return addresses
//! as a site in [`SITES`] (by a hash of the addresses: two stacks with one
//! hash share a site) and itself in [`BLOCKS`], so that its free lowers its
//! site again. Both tables are fixed and static: the paths here never
//! allocate, lock or panic. A full table drops the sample and counts it.
//! Blocks made before the start are not seen; their frees find nothing.

use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};

/// Bytes allocated on a thread per sample.
const INTERVAL: usize = 512 << 10;
/// Return addresses kept per site.
pub(crate) const FRAMES: usize = 12;
const SITE_COUNT: usize = 8192;
const SITE_PROBES: usize = 16;
const BLOCK_COUNT: usize = 1 << 18;
const BLOCK_PROBES: usize = 8;
/// A block entry's `ptr` once its block was freed.
const TOMBSTONE: usize = 1;

static ON: AtomicBool = AtomicBool::new(false);
static SITES_FULL: AtomicU64 = AtomicU64::new(0);
static BLOCKS_FULL: AtomicU64 = AtomicU64::new(0);

struct Site {
    /// 0 while free.
    hash: AtomicU64,
    frames: [AtomicUsize; FRAMES],
    live_kib: AtomicI64,
    live_blocks: AtomicI64,
    made_kib: AtomicU64,
}

struct Block {
    /// 0 while never used, [`TOMBSTONE`] once freed.
    ptr: AtomicUsize,
    site: AtomicU32,
    kib: AtomicU32,
}

static SITES: [Site; SITE_COUNT] = [const {
    Site { hash: AtomicU64::new(0), frames: [const { AtomicUsize::new(0) }; FRAMES], live_kib: AtomicI64::new(0), live_blocks: AtomicI64::new(0), made_kib: AtomicU64::new(0) }
}; SITE_COUNT];
static BLOCKS: [Block; BLOCK_COUNT] = [const { Block { ptr: AtomicUsize::new(0), site: AtomicU32::new(0), kib: AtomicU32::new(0) } }; BLOCK_COUNT];

thread_local! {
    /// Bytes this thread may still allocate before its next sample.
    static LEFT: Cell<isize> = const { Cell::new(INTERVAL as isize) };
}

/// The global allocator: mimalloc, with the profile's bookkeeping while on.
pub struct Heap;

// SAFETY: every call goes to mimalloc with the caller's layout and pointer
// unchanged, and its answer is returned as it is; the bookkeeping only
// reads the pointer's value.
unsafe impl GlobalAlloc for Heap {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let p = unsafe { mimalloc::MiMalloc.alloc(layout) };
        if ON.load(Relaxed) && !p.is_null() {
            made(p as usize, layout.size());
        }
        p
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: as in `alloc`.
        let p = unsafe { mimalloc::MiMalloc.alloc_zeroed(layout) };
        if ON.load(Relaxed) && !p.is_null() {
            made(p as usize, layout.size());
        }
        p
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // Before the free: afterwards another thread may get this address.
        if ON.load(Relaxed) {
            gone(ptr as usize);
        }
        // SAFETY: as in `alloc`.
        unsafe { mimalloc::MiMalloc.dealloc(ptr, layout) }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if !ON.load(Relaxed) {
            // SAFETY: as in `alloc`.
            return unsafe { mimalloc::MiMalloc.realloc(ptr, layout, new_size) };
        }
        // The old entry is looked up before the call (as in `dealloc`) and
        // removed only once the call succeeded: on failure the old block
        // stays live.
        let slot = find(ptr as usize);
        // SAFETY: as in `alloc`.
        let q = unsafe { mimalloc::MiMalloc.realloc(ptr, layout, new_size) };
        if !q.is_null() {
            if let Some(slot) = slot {
                remove(slot, ptr as usize);
            }
            made(q as usize, new_size);
        }
        q
    }
}

/// Turns the profile on (with `DARNER_RAM_CENSUS=1`, from the launcher).
/// Diagnostics builds count blocks with `copystat`'s allocator instead: no
/// profile there.
pub fn heap_profile_start() {
    #[cfg(not(feature = "diagnostics"))]
    ON.store(true, Relaxed);
}

pub(crate) fn started() -> bool {
    ON.load(Relaxed)
}

/// A sample's weight in KiB.
fn weight_kib(size: usize) -> u32 {
    (size.max(INTERVAL).div_ceil(1 << 10)).min(u32::MAX as usize) as u32
}

/// A new block: counted down, and kept with its site if it is a sample.
/// Never inlined: the walk skips its frame and the allocator's.
#[cold]
#[inline(never)]
fn made(ptr: usize, size: usize) {
    let sample = LEFT
        .try_with(|left| {
            let mut l = left.get() - size.min(isize::MAX as usize) as isize;
            let hit = l <= 0;
            if hit {
                l += INTERVAL as isize;
                if l <= 0 {
                    l = INTERVAL as isize;
                }
            }
            left.set(l);
            hit
        })
        .unwrap_or(false);
    if !sample {
        return;
    }
    use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
    let mut raw = [std::ptr::null_mut::<std::ffi::c_void>(); FRAMES];
    // SAFETY: a writable array of that many pointers.
    let n = unsafe { RtlCaptureStackBackTrace(2, FRAMES as u32, raw.as_mut_ptr(), std::ptr::null_mut()) } as usize;
    let frames: [usize; FRAMES] = std::array::from_fn(|i| if i < n { raw[i] as usize } else { 0 });
    if let Some(site) = claim_site(&frames) {
        add(ptr, site, weight_kib(size));
    }
}

/// A freed block: its entry removed and its site lowered, if it was kept.
#[cold]
#[inline(never)]
fn gone(ptr: usize) {
    if let Some(slot) = find(ptr) {
        remove(slot, ptr);
    }
}

fn mix(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^ (x >> 33)
}

/// The site of these return addresses, claimed if new; `None` when its
/// probes found neither it nor a free entry.
fn claim_site(frames: &[usize; FRAMES]) -> Option<u32> {
    let mut h = 0x9e37_79b9_7f4a_7c15u64;
    for &f in frames {
        h = mix(h ^ f as u64);
    }
    let h = h.max(1);
    for k in 0..SITE_PROBES {
        let i = (h as usize).wrapping_add(k) % SITE_COUNT;
        let s = &SITES[i];
        match s.hash.compare_exchange(0, h, Relaxed, Relaxed) {
            Ok(_) => {
                for (to, &f) in s.frames.iter().zip(frames) {
                    to.store(f, Relaxed);
                }
                return Some(i as u32);
            }
            Err(had) if had == h => return Some(i as u32),
            Err(_) => {}
        }
    }
    SITES_FULL.fetch_add(1, Relaxed);
    None
}

fn block_start(ptr: usize) -> usize {
    (mix(ptr as u64) as usize) % BLOCK_COUNT
}

/// Keeps a block of `kib` for `site`, and raises the site once kept.
fn add(ptr: usize, site: u32, kib: u32) -> bool {
    let start = block_start(ptr);
    for k in 0..BLOCK_PROBES {
        let b = &BLOCKS[(start + k) % BLOCK_COUNT];
        let had = b.ptr.load(Relaxed);
        if (had == 0 || had == TOMBSTONE) && b.ptr.compare_exchange(had, ptr, Relaxed, Relaxed).is_ok() {
            b.site.store(site, Relaxed);
            b.kib.store(kib, Relaxed);
            let s = &SITES[site as usize];
            s.live_kib.fetch_add(i64::from(kib), Relaxed);
            s.live_blocks.fetch_add(1, Relaxed);
            s.made_kib.fetch_add(u64::from(kib), Relaxed);
            return true;
        }
    }
    BLOCKS_FULL.fetch_add(1, Relaxed);
    false
}

/// The entry holding `ptr`: probes stop at a never-used entry and pass
/// freed ones.
fn find(ptr: usize) -> Option<usize> {
    let start = block_start(ptr);
    for k in 0..BLOCK_PROBES {
        let i = (start + k) % BLOCK_COUNT;
        match BLOCKS[i].ptr.load(Relaxed) {
            0 => return None,
            p if p == ptr => return Some(i),
            _ => {}
        }
    }
    None
}

/// Frees entry `slot` if it still holds `ptr`, and lowers its site.
fn remove(slot: usize, ptr: usize) {
    let b = &BLOCKS[slot];
    let site = b.site.load(Relaxed);
    let kib = b.kib.load(Relaxed);
    if b.ptr.compare_exchange(ptr, TOMBSTONE, Relaxed, Relaxed).is_ok() {
        let s = &SITES[site as usize % SITE_COUNT];
        s.live_kib.fetch_sub(i64::from(kib), Relaxed);
        s.live_blocks.fetch_sub(1, Relaxed);
    }
}

/// One site as read for the census.
pub(crate) struct SiteNow {
    pub frames: [usize; FRAMES],
    pub live_kib: i64,
    pub live_blocks: i64,
}

/// The profile now: every claimed site, the KiB made since the start, and
/// how often the blocks and sites tables were full.
pub(crate) fn sites() -> (Vec<SiteNow>, u64, u64, u64) {
    let mut out = Vec::new();
    let mut made = 0u64;
    for s in &SITES {
        if s.hash.load(Relaxed) == 0 {
            continue;
        }
        made += s.made_kib.load(Relaxed);
        out.push(SiteNow { frames: std::array::from_fn(|i| s.frames[i].load(Relaxed)), live_kib: s.live_kib.load(Relaxed), live_blocks: s.live_blocks.load(Relaxed) });
    }
    (out, made, BLOCKS_FULL.load(Relaxed), SITES_FULL.load(Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(n: usize) -> u32 {
        let frames: [usize; FRAMES] = std::array::from_fn(|i| 0x7ff0_0000_0000 + n * 0x100 + i);
        claim_site(&frames).expect("a free site")
    }

    /// A block goes in, is found, comes out, and its entry is a tombstone
    /// that a later block can take.
    #[test]
    fn ram_census_heap_block_round_trip() {
        let s = site(1);
        let p = 0x5000_1230_0000;
        assert!(add(p, s, 512));
        let slot = find(p).expect("kept");
        assert_eq!(BLOCKS[slot].kib.load(Relaxed), 512);
        remove(slot, p);
        assert_eq!(find(p), None);
        assert_eq!(BLOCKS[slot].ptr.load(Relaxed), TOMBSTONE);
        // Same start, so the same first entry: the tombstone is reused.
        assert!(add(p, s, 512));
        assert_eq!(find(p), Some(slot));
        remove(slot, p);
        // The same return addresses give the same site.
        assert_eq!(site(1), s);
    }

    /// A large block weighs its size, a small sample the interval.
    #[test]
    fn ram_census_heap_weights() {
        assert_eq!(weight_kib(4 << 20), 4096);
        assert_eq!(weight_kib(100), 512);
        assert_eq!(weight_kib(INTERVAL + 1), 513);
    }

    /// Two blocks of one site add up; a removal lowers the site again.
    #[test]
    fn ram_census_heap_site_sums() {
        let s = site(2);
        let at = &SITES[s as usize];
        let (a, b) = (0x5000_2000_0040, 0x5000_2000_0080);
        assert!(add(a, s, 512));
        assert!(add(b, s, 4096));
        assert_eq!((at.live_kib.load(Relaxed), at.live_blocks.load(Relaxed), at.made_kib.load(Relaxed)), (4608, 2, 4608));
        remove(find(a).expect("kept"), a);
        assert_eq!((at.live_kib.load(Relaxed), at.live_blocks.load(Relaxed), at.made_kib.load(Relaxed)), (4096, 1, 4608));
        remove(find(b).expect("kept"), b);
        assert_eq!((at.live_kib.load(Relaxed), at.live_blocks.load(Relaxed)), (0, 0));
    }
}
