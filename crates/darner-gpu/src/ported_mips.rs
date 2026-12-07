//! Streamed mip levels held on the card only, and the kept side of them,
//! ported from the port source's `mips.rs` (its handles' "Kept textures"
//! and "The limit") and `streamed.rs` (`placed` / `give_up`).
//!
//! **Card only** (`DARNER_PORTED_CARD_ONLY_MIPS=1`, off by default). The
//! port source never keeps a streamed texture's bytes in the PC's memory:
//! they pass through a buffer of its own for the time of their read, are
//! detiled into upload memory, copied into the host texture, and the pages
//! of title memory that held them are given back at the place
//! (`DiscardVirtualMemory`, else `MEM_RESET`, the range left committed).
//! Darner's texture path makes host copies from title memory, so the
//! handles themselves are not ported (they need the port source's texture
//! events and registry, `lib.rs` "cut (merge): mod mips"). What is ported is
//! the behaviour: a streamed texture's title memory that DirectStorage
//! wrote from a file is given up as soon as its host copy holds it (its
//! first upload was submitted), not after Darner's 128 frames / 3 s wait,
//! and its staging buffer goes with it (`crate::texdiscard`, which this
//! switch turns on). A later read of such memory (a level added in place,
//! a host copy made again) runs the requests that wrote it again first: a
//! re-upload, counted.
//!
//! **Kept textures** (on with the above). In the port source a mip
//! texture whose users are all gone stays on the card, named by its
//! content, and a later load of the same levels takes it with no read, no
//! detiling and no upload. Here a title texture released while its host
//! copy holds its title memory's bytes (kept by `crate::texdiscard`, its
//! memory written wholly by DirectStorage requests that can be run again)
//! leaves its host copy in the store ([`released`]), named by what wrote
//! its bytes: each request's file path, offset, sizes and options, and
//! where in the texture its bytes lie (`darner-hle` `xmem::texgive`
//! `content_name`; the port source names a level set by its mip file's
//! path, texinfo and first level). A new host copy about to be filled from
//! title memory whose bytes carry the same name, with the same console
//! layout, host description, first level and base, is filled by a copy on
//! the card from the kept one instead ([`take`]): no staging buffer, no
//! detiling, no upload, and its title memory is given up at once.
//!
//! **The limit** (as the port source's `Store::trim`): the kept side is
//! dropped least recently kept first while it is over its ceiling,
//! `DARNER_PORTED_KEPT_MIPS_MB` if set (0: nothing kept), else a
//! twenty-fourth of the card's target clamped to 128..512 MB; and, looked
//! at once a frame, while the card's use is past its target less the
//! reserve, until the free space (the texture heaps' free bytes and the
//! bytes dropped in the last [`GOING_FRAMES`] frames) covers it. With no
//! budget reported nothing is kept.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use crate::resource::HostTexture;

/// Whether streamed textures are held on the card only
/// (`DARNER_PORTED_CARD_ONLY_MIPS=1`).
pub fn ported_card_only_mips_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        // The full mip streaming port (`DARNER_STREAM_ARENA=1` or `DARNER_PORTED_HOOKS=1`, which
        // install `crate::mips`) decides the same texture memory's fate: this fallback stays off.
        let full = ["DARNER_STREAM_ARENA", "DARNER_PORTED_HOOKS"]
            .iter()
            .any(|k| std::env::var_os(k).is_some_and(|v| v == "1"));
        let on = !full && std::env::var_os("DARNER_PORTED_CARD_ONLY_MIPS").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "streamed textures: title memory given up at the first upload, kept textures reused by content \
                 (DARNER_PORTED_CARD_ONLY_MIPS=1)"
            );
        }
        on
    })
}

/// Card only and the runtime's namer told: textures may be kept.
pub(crate) fn on() -> bool {
    ported_card_only_mips_on() && NAMER.get().is_some() && crate::texdiscard::on()
}

/// The name of what wrote title memory `[at, at + len)`, if every byte of
/// it was written by DirectStorage requests that can be run again.
pub type ContentName = fn(usize, usize) -> Option<u64>;

static NAMER: OnceLock<ContentName> = OnceLock::new();

/// The runtime's namer (`darner-hle` `xmem::texgive`), told once.
pub fn use_content_name(namer: ContentName) {
    let _ = NAMER.set(namer);
}

/// What a host copy holds: the content of its title memory from `first`
/// on (`len` bytes), its first level `first` and its base level `base`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Name {
    content: u64,
    len: usize,
    first: u32,
    base: u32,
}

/// The name of title memory `[at, at + len)` for a host copy from level
/// `first` with base `base`; none if some byte of it has no request.
pub(crate) fn name_of(at: usize, len: usize, first: u32, base: u32) -> Option<Name> {
    let content = (NAMER.get()?)(at, len)?;
    Some(Name { content, len, first, base })
}

/// A host copy whose title memory is given up, by resource: its name, for
/// [`released`].
struct Named {
    serial: u64,
    name: Name,
    layout: darner_formats::texture::Layout,
}

static NAMED: Mutex<Option<HashMap<usize, Named>>> = Mutex::new(None);

/// `resource`'s host copy `serial` holds what `name` names, in console
/// layout `layout`; its title memory was given up.
pub(crate) fn named(resource: usize, serial: u64, name: Name, layout: darner_formats::texture::Layout) {
    NAMED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(resource, Named { serial, name, layout });
}

/// After a host copy of `resource` was given up (`crate::texture`'s
/// `give_up_staging`): its name noted, if its memory has one.
pub(crate) fn given(resource: usize, serial: u64, layout: &darner_formats::texture::Layout, start: usize, len: usize, first: u32, base: u32) {
    if !on() {
        return;
    }
    match name_of(start, len, first, base) {
        Some(name) => named(resource, serial, name, layout.clone()),
        None => add(UNNAMED, 1),
    }
}

/// Frames a dropped texture's bytes count as free (the port source's).
const GOING_FRAMES: u64 = 3;

/// An explicit launch limit takes precedence over the target-based ceiling.
fn kept_limit(target: u64, cap: Option<u64>) -> u64 {
    cap.unwrap_or_else(|| (target / 24).clamp(128 << 20, 512 << 20))
}

/// `DARNER_PORTED_KEPT_MIPS_MB=<n>`: an optional override of [`kept_limit`], in MiB.
fn kept_cap() -> Option<u64> {
    static CAP: OnceLock<Option<u64>> = OnceLock::new();
    *CAP.get_or_init(|| {
        let cap = parse_kept_cap(std::env::var("DARNER_PORTED_KEPT_MIPS_MB").ok().as_deref());
        if let Some(bytes) = cap {
            tracing::info!(mb = bytes >> 20, "kept mip levels: no more than this kept (DARNER_PORTED_KEPT_MIPS_MB)");
        }
        cap
    })
}

fn parse_kept_cap(value: Option<&str>) -> Option<u64> {
    let mb: u64 = value?.trim().parse().ok()?;
    Some(mb.min(1 << 20) << 20)
}

/// A texture of the kept side.
struct Stored {
    host: Arc<HostTexture>,
    layout: darner_formats::texture::Layout,
    since: u64,
    bytes: u64,
}

#[derive(Default)]
struct Store {
    by_name: HashMap<Name, Stored>,
    /// Least recently kept first: by when, the name.
    kept: BTreeMap<u64, Name>,
    tick: u64,
    kept_bytes: u64,
    /// Bytes dropped that the system may count still: submissions started
    /// and the frame at the drop, the bytes.
    going: VecDeque<(u64, u64, u64)>,
    looked: Option<u64>,
    limit: u64,
}

impl Store {
    fn enter(&mut self, name: Name, host: Arc<HostTexture>, layout: darner_formats::texture::Layout) {
        let bytes = host.host_bytes();
        if let Some(old) = self.by_name.remove(&name) {
            self.kept.remove(&old.since);
            self.kept_bytes = self.kept_bytes.saturating_sub(old.bytes);
            add(SUPERSEDED, 1);
        }
        self.tick += 1;
        self.kept.insert(self.tick, name);
        self.kept_bytes += bytes;
        self.by_name.insert(name, Stored { host, layout, since: self.tick, bytes });
        add(KEPT_ENTERED, 1);
        self.trim();
    }

    /// The port source's `Store::trim`; Darner's committed host copies give
    /// their bytes back when dropped, so without the texture heaps the free
    /// space is the bytes dropped lately.
    fn trim(&mut self) {
        if self.kept.is_empty() {
            return;
        }
        let frame = crate::frame::current();
        if self.looked == Some(frame) {
            self.trim_to_limit(frame);
            return;
        }
        self.looked = Some(frame);
        let finished = crate::host::finished();
        self.going.retain(|&(started, at, _)| finished < started || frame < at + GOING_FRAMES);
        let Some(f) = crate::cardmem::figures() else {
            self.limit = 0;
            self.trim_to_limit(frame);
            return;
        };
        self.limit = kept_limit(f.target(), kept_cap());
        self.trim_to_limit(frame);
        let going: u64 = self.going.iter().map(|g| g.2).sum();
        let asked = f.used.saturating_add(f.reserve()).saturating_sub(f.target());
        if asked == 0 {
            return;
        }
        let heaps_free = crate::texheap::bytes().map_or(0, |[heaps, taken]| heaps.saturating_sub(taken));
        let mut free = heaps_free + going;
        while free < asked {
            let Some(bytes) = self.drop_oldest(frame, DROPPED_PRESSURE) else { break };
            free += bytes;
        }
    }

    fn trim_to_limit(&mut self, frame: u64) {
        while self.limit == 0 || self.kept_bytes > self.limit {
            if self.drop_oldest(frame, DROPPED_CAP).is_none() {
                break;
            }
        }
    }

    fn drop_oldest(&mut self, frame: u64, why: usize) -> Option<u64> {
        let (_, name) = self.kept.pop_first()?;
        let s = self.by_name.remove(&name)?;
        self.kept_bytes = self.kept_bytes.saturating_sub(s.bytes);
        self.going.push_back((crate::host::started(), frame, s.bytes));
        add(why, 1);
        add(why + 1, s.bytes);
        crate::cardmem::add(crate::cardmem::KEPT_DROPPED, 1);
        crate::cardmem::add(crate::cardmem::KEPT_DROPPED_BYTES, s.bytes);
        crate::host::retire(s.host);
        Some(s.bytes)
    }
}

static STORE: Mutex<Option<Store>> = Mutex::new(None);
static KEPT_N: AtomicU64 = AtomicU64::new(0);

fn with_store<R>(f: impl FnOnce(&mut Store) -> R) -> R {
    let mut s = STORE.lock().unwrap_or_else(|e| e.into_inner());
    let s = s.get_or_insert_with(Store::default);
    let r = f(s);
    KEPT_N.store(s.by_name.len() as u64, Relaxed);
    r
}

/// Whether anything is kept.
pub(crate) fn any_kept() -> bool {
    KEPT_N.load(Relaxed) != 0
}

/// The title released `resource`, whose host side was `made`: a host copy
/// still holding the bytes its given-up memory was named by goes to the
/// kept side instead of being retired. What the caller retires is given back.
pub(crate) fn released(resource: usize, made: Option<crate::resource::Made>) -> Option<crate::resource::Made> {
    let named = NAMED.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|m| m.remove(&resource));
    let (named, (host, twin)) = match (named, made) {
        (Some(n), Some(made)) => (n, made),
        (_, made) => return made,
    };
    if !on()
        || twin.is_some()
        || host.serial != named.serial
        || host.tiled.is_some()
        || host.aliased_rt.is_some()
        || host.host_bytes() == 0
        || !crate::texdiscard::kept_now(resource, named.serial)
    {
        return Some((host, twin));
    }
    with_store(|s| s.enter(named.name, host, named.layout));
    line();
    None
}

/// The kept texture of `name`, in console layout `layout` and of host
/// description `desc`, taken out of the store for a copy on the card into
/// another host copy; none: not kept (counted).
pub(crate) fn take(
    name: Name,
    layout: &darner_formats::texture::Layout,
    desc: &windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC,
) -> Option<Arc<HostTexture>> {
    let found = with_store(|s| {
        let st = s.by_name.get(&name)?;
        // SAFETY: a live texture.
        let d = unsafe { st.host.texture.GetDesc() };
        if st.layout != *layout || d != *desc {
            add(OTHER_DESC, 1);
            return None;
        }
        let st = s.by_name.remove(&name)?;
        s.kept.remove(&st.since);
        s.kept_bytes = s.kept_bytes.saturating_sub(st.bytes);
        add(FROM_KEPT, 1);
        add(FROM_KEPT_BYTES, st.bytes);
        Some(st.host)
    });
    if found.is_none() {
        add(NOT_FOUND, 1);
    }
    line();
    found
}

/// The frame of the last [`submission`] look.
static LOOKED: AtomicU64 = AtomicU64::new(u64::MAX);

/// Once a frame from the uploads' path (the port source looks once a
/// submission): the look at the card, and the line.
pub(crate) fn submission() {
    let frame = crate::frame::current();
    if LOOKED.swap(frame, Relaxed) == frame {
        return;
    }
    if any_kept() {
        with_store(Store::trim);
    }
    line();
}

const KEPT_ENTERED: usize = 0;
const FROM_KEPT: usize = 1;
const FROM_KEPT_BYTES: usize = 2;
const NOT_FOUND: usize = 3;
const OTHER_DESC: usize = 4;
const SUPERSEDED: usize = 5;
const DROPPED_CAP: usize = 6;
// DROPPED_CAP + 1: its bytes.
const DROPPED_PRESSURE: usize = 8;
// DROPPED_PRESSURE + 1: its bytes.
const UNNAMED: usize = 10;
const COUNTS: usize = 11;

static COUNT: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];
static LOGGED: AtomicU64 = AtomicU64::new(0);

fn add(i: usize, n: u64) {
    COUNT[i].fetch_add(n, Relaxed);
}

/// The line: MB on the card only (title memory given up), the kept side,
/// textures taken from it, mips dropped by the cap and by the card's
/// pressure, re-uploads (given-up memory made again for a read). At most
/// every 10 s.
pub(crate) fn line() {
    let now = crate::host::now_ms();
    let last = LOGGED.load(Relaxed);
    if now < last + 10_000 || LOGGED.compare_exchange(last, now, Relaxed, Relaxed).is_err() {
        return;
    }
    let c = |i: usize| COUNT[i].load(Relaxed);
    let (kept_n, kept_mb, limit_mb) = STORE
        .try_lock()
        .ok()
        .and_then(|s| s.as_ref().map(|s| (s.by_name.len() as u64, s.kept_bytes >> 20, s.limit >> 20)))
        .unwrap_or_default();
    let d = &crate::texdiscard::STATS;
    tracing::info!(
        card_only_mb = d[1].load(Relaxed) >> 20,
        card_only_textures = d[0].load(Relaxed),
        kept = kept_n,
        kept_mb,
        kept_limit_mb = limit_mb,
        kept_entered = c(KEPT_ENTERED),
        from_kept = c(FROM_KEPT),
        from_kept_mb = c(FROM_KEPT_BYTES) >> 20,
        not_found = c(NOT_FOUND),
        other_desc = c(OTHER_DESC),
        superseded = c(SUPERSEDED),
        dropped_by_cap = c(DROPPED_CAP),
        dropped_by_cap_mb = c(DROPPED_CAP + 1) >> 20,
        dropped_by_pressure = c(DROPPED_PRESSURE),
        dropped_by_pressure_mb = c(DROPPED_PRESSURE + 1) >> 20,
        unnamed = c(UNNAMED),
        reuploads = d[5].load(Relaxed),
        reuploaded_mb = d[6].load(Relaxed) >> 20,
        "card-only mips (DARNER_PORTED_CARD_ONLY_MIPS)"
    );
}

#[cfg(test)]
mod tests {
    use super::{kept_limit, parse_kept_cap};

    #[test]
    fn the_mip_ceiling_scales_with_the_target_and_honours_explicit_limits() {
        assert_eq!(kept_limit(0, None), 128 << 20);
        assert_eq!(kept_limit(7680 << 20, None), 320 << 20);
        assert_eq!(kept_limit(u64::MAX, None), 512 << 20);
        assert_eq!(kept_limit(7680 << 20, Some(0)), 0);
        assert_eq!(kept_limit(7680 << 20, Some(1024 << 20)), 1024 << 20);
    }

    #[test]
    fn the_cap_is_megabytes_and_unset_or_unreadable_is_no_cap() {
        assert_eq!(parse_kept_cap(None), None);
        assert_eq!(parse_kept_cap(Some("")), None);
        assert_eq!(parse_kept_cap(Some("lots")), None);
        assert_eq!(parse_kept_cap(Some("-1")), None);
        assert_eq!(parse_kept_cap(Some(" 512 ")), Some(512 << 20));
        assert_eq!(parse_kept_cap(Some("0")), Some(0));
        assert_eq!(parse_kept_cap(Some("18446744073709551615")), Some(1 << 40));
    }
}
