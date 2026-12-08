//! `DARNER_PORTED_CORE_TEX=1` (off by default): textures the title places in
//! memory and views with device method 0x230 are driven by the title's
//! events, as in the port source, and no longer by Darner's texture queue.
//!
//! What the port source does (`crate::texevents`, module comment): a
//! texture view of placed memory changes only at an event of the title's,
//! the view's write, its rewrite with another first level, and the release
//! of its memory. At the view's write the host texture that holds exactly
//! the levels the view shows is described, its bytes are read once from the
//! address the view names (by the texture thread, or by the drain that
//! reaches the upload first) and copied ahead of the next submission's
//! lists (`Host::texture_send`), and the slot is made of that texture after
//! the copy. No title memory is read at a use, nothing is compared, and no
//! texture waits for room: a texture the title shows is made, in a heap
//! there is or a new one (`crate::texheap`, `crate::cardmem`), and what
//! bounds the card's use is the title's own stream budget, the kept
//! textures dropped first and the copies of title buffers placed in the
//! PC's memory past four fifths of the budget.
//!
//! What Darner did: every such view became a resource of
//! `crate::resource::texture_at`, its slot an entry of the texture queue
//! (`crate::draw` `heap_textures`), looked at every pass: what of its memory
//! is mapped, whether the host copy holds what memory holds, whether the
//! card has room (`crate::resource::room`); with no room it waited.
//!
//! With the switch, and the mip streaming replacements placed
//! (`crate::mips::installed`, `DARNER_STREAM_ARENA=1` or
//! `DARNER_PORTED_HOOKS=1`: the registry's drain runs only then, and the
//! streamed levels are at handles as in the port source), a 0x230 texture
//! view the registry takes ([`takes`]) goes the port source's way:
//!
//! - `crate::descriptor` `create_placed_srv` hands it to
//!   `crate::texevents::placed` and writes its record as an event's
//!   (`descriptor::ported_core_tex`);
//! - the host slot is made from the registry
//!   (`crate::descriptor::host` `mirror_mip`, `make_mip`), as a mip
//!   handle's;
//! - `crate::resource::texture_at` makes no resource for it, so the texture
//!   queue, the room test, the staging and the write watch never see it;
//! - the release of its memory takes its entry out
//!   ([`memory_freed`], [`unmapped`], `crate::streamed::released`).
//!
//! Left to Darner's path, as the port source leaves them to the object
//! there ([`registry_words`]): a view of memory where a texture object of
//! the title's lies ([`object_created`]) or one the host writes, a view of
//! memory the host copied into (`crate::texture::host_written_like`), a
//! description with a target, depth or unordered flag, and address 0.
//!
//! Not here: the port source's events of texture objects (`texevents`
//! `object_made`, `object_unmapped`, `video_written`, sent by its
//! `Host::object_send`). They need the copy queue's small lists and the
//! title's barriers passed through, which are other parts of the port; the
//! place they plug in is `Host::texture_send`, after the registry's drain.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{OnceLock, RwLock};

use crate::descriptor::View;

const BUFFER: u32 = 1;
/// A resource description's flags word, and its target, depth and unordered
/// access flags.
const FLAGS: usize = 12;
const TARGET_DEPTH_UNORDERED: u32 = 0x7;

/// Whether the switch is set (`DARNER_PORTED_CORE_TEX=1`), read once.
pub fn asked() -> bool {
    static ASKED: OnceLock<bool> = OnceLock::new();
    *ASKED.get_or_init(|| std::env::var_os("DARNER_PORTED_CORE_TEX").is_some_and(|v| v == "1"))
}

/// Whether placed texture views are the registry's: the switch, and the
/// mip streaming replacements placed (module comment). Said once.
#[inline]
pub(crate) fn on() -> bool {
    if !asked() {
        return false;
    }
    if !crate::mips::installed() {
        return false;
    }
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        tracing::info!(
            "placed textures: driven by the title's events (uploaded once at the view's write, ahead of the next \
             submission; no texture queue, no room test, no look at title memory at a use) (DARNER_PORTED_CORE_TEX=1)"
        );
    });
    true
}

/// The switch is set and the replacements are not placed: said once, at
/// the first texture view it would have taken.
fn inert() {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        tracing::warn!(
            "placed textures: DARNER_PORTED_CORE_TEX=1 does nothing without the mip streaming replacements \
             (DARNER_STREAM_ARENA=1 or DARNER_PORTED_HOOKS=1): the texture queue stays"
        );
    });
}

/// Texture objects the title created at an address of its own (device
/// `create_at_address`, not those `crate::resource::texture_at` makes), by
/// address while they live (the port source's `ADDRESSED`): a placed view
/// of such memory is the object's, not the registry's.
#[derive(Default)]
struct Addressed(BTreeMap<u64, Vec<usize>>);

impl Addressed {
    fn created(&mut self, address: u64, object: usize) {
        let objects = self.0.entry(address).or_default();
        if !objects.contains(&object) {
            objects.push(object);
        }
    }

    /// Whether the last object at the address left.
    fn released(&mut self, address: u64, object: usize) -> bool {
        let Some(objects) = self.0.get_mut(&address) else { return false };
        objects.retain(|&o| o != object);
        if objects.is_empty() {
            self.0.remove(&address);
            return true;
        }
        false
    }

    fn at(&self, address: u64) -> bool {
        self.0.contains_key(&address)
    }
}

static ADDRESSED: RwLock<Addressed> = RwLock::new(Addressed(BTreeMap::new()));
/// Objects in [`ADDRESSED`]: none, and no lock is taken to ask.
static ADDRESSED_COUNT: AtomicU64 = AtomicU64::new(0);

/// The title created texture object `object` at `address`
/// (`crate::resource::create_at_address`, with a device).
pub(crate) fn object_created(address: u64, object: usize) {
    if !asked() || address == 0 {
        return;
    }
    let mut addressed = ADDRESSED.write().unwrap_or_else(|e| e.into_inner());
    addressed.created(address, object);
    ADDRESSED_COUNT.store(addressed.0.len() as u64, Relaxed);
    drop(addressed);
    // (The answer for the address is another from now on.)
    crate::descriptor::stage::changed(address, address + 1);
}

/// Texture object `object` at `address` is being freed.
pub(crate) fn object_released(address: u64, object: usize) {
    if !asked() || ADDRESSED_COUNT.load(Relaxed) == 0 {
        return;
    }
    let mut addressed = ADDRESSED.write().unwrap_or_else(|e| e.into_inner());
    let last = addressed.released(address, object);
    ADDRESSED_COUNT.store(addressed.0.len() as u64, Relaxed);
    drop(addressed);
    if last {
        crate::descriptor::stage::changed(address, address + 1);
    }
}

/// Whether a texture object the title created lies at `address`
/// (`crate::resource::object_at`).
pub(crate) fn created_at(address: u64) -> bool {
    ADDRESSED_COUNT.load(Relaxed) != 0 && ADDRESSED.read().unwrap_or_else(|e| e.into_inner()).at(address)
}

/// Whether a resource description (as words) is one the registry may
/// take, by the description alone: a texture, with no target, depth or
/// unordered access flag (one the title fills from its memory).
fn fills(resource: &[u32; 14]) -> bool {
    resource[0] != BUFFER && resource[FLAGS] & TARGET_DEPTH_UNORDERED == 0
}

/// Whether a shader view of a texture of description `resource` placed at
/// `address` is the registry's (module comment). The one answer for the
/// view's write, its slot's making and `crate::resource::texture_at`.
pub(crate) fn registry_words(address: u64, resource: &[u32; 14]) -> bool {
    if !asked() || address == 0 || !fills(resource) {
        return false;
    }
    if !crate::mips::installed() {
        inert();
        return false;
    }
    if !on() || crate::mips::is_handle(address) {
        return false;
    }
    // Memory the host copied into: the view reads what the copy wrote,
    // which is on the card in the other texture (Darner's own link).
    if crate::texture::has_host_written_ranges()
        && (crate::texture::host_written_like(address, resource).is_some()
            || crate::texture::host_written_block_like(address, resource).is_some())
    {
        return false;
    }
    crate::resource::object_at(address).is_none()
}

/// Whether `view` is a placed texture view the registry takes
/// ([`registry_words`]; a mip handle's is `crate::descriptor::host`
/// `is_mip_view`'s).
pub(crate) fn takes(view: &View) -> bool {
    matches!(view, View::Placed(false, r, d) if registry_words(u64::from(d[10]) | u64::from(d[11]) << 32, r))
}

// Since the last line: 0x230 texture views handed to the registry, and
// those left to the texture queue with the switch on.
static TAKEN: AtomicU64 = AtomicU64::new(0);
static LEFT: AtomicU64 = AtomicU64::new(0);
/// Since the start: releases of memory told to the registry.
static RELEASES: AtomicU64 = AtomicU64::new(0);

/// A 0x230 texture view went to the registry.
pub(crate) fn taken() {
    TAKEN.fetch_add(1, Relaxed);
}

/// A 0x230 view was not the registry's: counted there if it is a texture
/// view at an object's memory (`crate::texevents::left`).
pub(crate) fn left(view: &View) {
    if !on() {
        return;
    }
    if matches!(view, View::Placed(false, r, _) if r[0] != BUFFER) {
        LEFT.fetch_add(1, Relaxed);
        crate::texevents::left(view);
    }
}

/// The title is freeing or decommitting memory `[at, at + len)`
/// (`crate::watch::title_memory_freed`; `len` 0: not known, nothing is
/// told): the registry's entries that start there leave, and the slots
/// showing them show released textures (`crate::texevents::unmapped`).
pub(crate) fn memory_freed(at: usize, len: usize) {
    if len == 0 || !on() {
        return;
    }
    RELEASES.fetch_add(1, Relaxed);
    crate::texevents::unmapped(at, len);
}

/// The stream arena gave GPU memory `[at, at + len)` back (`crate::pager`,
/// where the port source tells its registry).
pub(crate) fn unmapped(at: usize, len: usize) {
    memory_freed(at, len);
}

/// One line with the 5-second report, while the switch is on.
pub(crate) fn line(frames: f64) {
    if !on() {
        return;
    }
    let (taken, left) = (TAKEN.swap(0, Relaxed), LEFT.swap(0, Relaxed));
    tracing::info!(
        "placed textures by the title's events (DARNER_PORTED_CORE_TEX=1): {:.1} views a frame handed to the registry, \
         {:.1} left to the texture queue (at an object's memory, the host's, or one the host copied into); {} texture \
         objects the title created at addresses now; {} releases of memory told since the start",
        taken as f64 / frames.max(1.0),
        left as f64 / frames.max(1.0),
        ADDRESSED_COUNT.load(Relaxed),
        RELEASES.load(Relaxed),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_holds_objects_until_the_last_leaves() {
        let mut a = Addressed::default();
        assert!(!a.at(0x1000));
        a.created(0x1000, 1);
        a.created(0x1000, 2);
        a.created(0x1000, 2);
        a.created(0x2000, 3);
        assert!(a.at(0x1000) && a.at(0x2000));
        assert!(!a.released(0x1000, 1), "another object is still there");
        assert!(a.at(0x1000));
        assert!(a.released(0x1000, 2), "the last one left");
        assert!(!a.at(0x1000));
        assert!(a.at(0x2000));
        assert!(!a.released(0x1000, 2), "nothing there any more");
        assert!(!a.released(0x3000, 9), "never there");
    }

    #[test]
    fn only_textures_the_title_fills_are_taken_by_description() {
        let mut d = [0u32; 14];
        d[0] = 3;
        assert!(fills(&d), "a 2D texture with no flags");
        d[FLAGS] = 0x1;
        assert!(!fills(&d), "a render target");
        d[FLAGS] = 0x2;
        assert!(!fills(&d), "a depth texture");
        d[FLAGS] = 0x4;
        assert!(!fills(&d), "unordered access");
        d[FLAGS] = 0x8;
        assert!(fills(&d), "a flag that is none of the three");
        d[0] = BUFFER;
        d[FLAGS] = 0;
        assert!(!fills(&d), "a buffer");
    }

    #[test]
    fn nothing_is_taken_with_the_switch_off_or_at_address_zero() {
        // (Read once for the process: only the default can be checked here.)
        let mut d = [0u32; 14];
        d[0] = 3;
        if std::env::var_os("DARNER_PORTED_CORE_TEX").is_none() {
            assert!(!asked());
            assert!(!registry_words(0x1_0000, &d));
            let mut v = [0u32; 16];
            v[10] = 0x1_0000;
            assert!(!takes(&View::Placed(false, d, v)));
        }
        assert!(!registry_words(0, &d));
    }
}
