//! Texture copies we record on host lists, counted by site and cause (`DARNER_TEXCOPY_STATS=1`,
//! a diagnostic, off by default).
//!
//! A GPU trace sums the card time of `CopyTextureRegion` and `CopyResource` but cannot say whose
//! copies they are: the title's own passed through, or ours (uploads, read-backs, twins, present,
//! the upscaler). Each recording site calls [`region`] or [`resource`] beside the copy; with the
//! switch on the copy is counted with its texels under the caller's source line and its cause.
//! A line once a second ([`tick`]); every 10 s the largest single copies seen.
//! Off, both return after one cached check. Nothing recorded on the card changes.

use std::panic::Location;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_BOX, D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_DIMENSION_TEXTURE3D, D3D12_TEXTURE_COPY_LOCATION,
    D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, ID3D12Resource,
};

/// `DARNER_TEXCOPY_STATS=1`, read once.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_TEXCOPY_STATS").is_some_and(|v| v == "1"))
}

/// Why a copy is recorded. [`Cause::Title`] is told apart by its ends when counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cause {
    /// The title's own copy call.
    Title,
    /// A texture's bytes uploaded from a buffer of ours.
    Upload,
    /// A texture the card wrote, read back for title memory.
    ReadBack,
    /// Between host copies of one texture: twins, placed views of it.
    Twin,
    /// Between host copies of one texture: an alias seeded from another.
    Alias,
    /// Present and the planes shown.
    Present,
    /// The upscaler's and frame generation's inputs, sharpening.
    Upscaler,
    /// Textures moved in card memory.
    Defrag,
    /// Our overlays and menus.
    Overlay,
    /// Diagnostics and captures.
    Tools,
    /// Anything else of ours.
    Other,
}

const CAUSES: [&str; 13] = [
    "game: texture to texture",
    "game: buffer to texture",
    "game: texture to buffer",
    "upload",
    "read-back",
    "twin or placed view",
    "alias",
    "present",
    "upscaler",
    "defrag",
    "overlay",
    "tools",
    "other",
];

impl Cause {
    /// The row in [`CAUSES`]; a title copy by whether either end is a buffer.
    fn row(self, from_buffer: bool, to_buffer: bool) -> usize {
        match self {
            Cause::Title if from_buffer => 1,
            Cause::Title if to_buffer => 2,
            Cause::Title => 0,
            Cause::Upload => 3,
            Cause::ReadBack => 4,
            Cause::Twin => 5,
            Cause::Alias => 6,
            Cause::Present => 7,
            Cause::Upscaler => 8,
            Cause::Defrag => 9,
            Cause::Overlay => 10,
            Cause::Tools => 11,
            Cause::Other => 12,
        }
    }
}

const SITES: usize = 128;

/// Copies and texels in all, by cause and by site: site slots claimed by a compare-exchange on
/// the location's address, never freed (as `crate::poolheap`'s).
struct Table {
    all: [AtomicU64; 2],
    causes: [[AtomicU64; 2]; CAUSES.len()],
    key: [AtomicUsize; SITES],
    sites: [[AtomicU64; 2]; SITES],
}

/// What [`Table::take`] gives: copies and texels in all, by cause (row, copies, texels) and by
/// site (site, copies, texels), the sites with the most texels first.
struct Taken {
    all: (u64, u64),
    causes: Vec<(usize, u64, u64)>,
    sites: Vec<(&'static Location<'static>, u64, u64)>,
}

impl Table {
    const fn new() -> Self {
        Self {
            all: [const { AtomicU64::new(0) }; 2],
            causes: [const { [const { AtomicU64::new(0) }; 2] }; CAUSES.len()],
            key: [const { AtomicUsize::new(0) }; SITES],
            sites: [const { [const { AtomicU64::new(0) }; 2] }; SITES],
        }
    }

    fn add(&self, site: &'static Location<'static>, row: usize, texels: u64) {
        self.all[0].fetch_add(1, Relaxed);
        self.all[1].fetch_add(texels, Relaxed);
        if let Some(c) = self.causes.get(row) {
            c[0].fetch_add(1, Relaxed);
            c[1].fetch_add(texels, Relaxed);
        }
        let key = std::ptr::from_ref(site) as usize;
        let first = (key >> 3) % SITES;
        for k in 0..SITES {
            let i = (first + k) % SITES;
            let now = self.key[i].load(Relaxed);
            if now == key || now == 0 && self.key[i].compare_exchange(0, key, Relaxed, Relaxed).map_or_else(|v| v == key, |_| true) {
                self.sites[i][0].fetch_add(1, Relaxed);
                self.sites[i][1].fetch_add(texels, Relaxed);
                return;
            }
        }
    }

    fn take(&self) -> Taken {
        let all = (self.all[0].swap(0, Relaxed), self.all[1].swap(0, Relaxed));
        let causes = (0..CAUSES.len())
            .filter_map(|r| {
                let n = self.causes[r][0].swap(0, Relaxed);
                let t = self.causes[r][1].swap(0, Relaxed);
                (n != 0).then_some((r, n, t))
            })
            .collect();
        let mut sites: Vec<_> = (0..SITES)
            .filter_map(|i| {
                let key = self.key[i].load(Relaxed);
                let n = self.sites[i][0].swap(0, Relaxed);
                let t = self.sites[i][1].swap(0, Relaxed);
                // SAFETY: keys are addresses of `&'static Location`s stored by `add`.
                (key != 0 && n != 0).then(|| (unsafe { &*(key as *const Location<'static>) }, n, t))
            })
            .collect();
        sites.sort_by(|a, b| b.2.cmp(&a.2).then(b.1.cmp(&a.1)));
        Taken { all, causes, sites }
    }
}

static TABLE: Table = Table::new();

/// One copy among the largest seen since the last 10 s line.
struct Big {
    texels: u64,
    site: &'static Location<'static>,
    row: usize,
    extent: [u32; 3],
    formats: [i32; 2],
    ends: [String; 2],
}

const BIGGEST: usize = 6;
static BIG: Mutex<Vec<Big>> = Mutex::new(Vec::new());
/// The least texels a copy needs to enter [`BIG`] (0 while it is not full).
static BIG_FLOOR: AtomicU64 = AtomicU64::new(0);

fn is_buffer(loc: &D3D12_TEXTURE_COPY_LOCATION) -> bool {
    loc.Type == D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT
}

/// A location's format: its footprint's, or its texture's.
fn format(loc: &D3D12_TEXTURE_COPY_LOCATION) -> i32 {
    if is_buffer(loc) {
        // SAFETY: a footprint location's union holds a footprint.
        return unsafe { loc.Anonymous.PlacedFootprint.Footprint.Format.0 };
    }
    // SAFETY: a plain query on the caller's live resource.
    loc.pResource.as_ref().map_or(0, |r| unsafe { r.GetDesc() }.Format.0)
}

/// The texels a region copy moves: its box, else the source's footprint or subresource.
fn extent(from: &D3D12_TEXTURE_COPY_LOCATION, area: Option<&D3D12_BOX>) -> [u32; 3] {
    if let Some(b) = area {
        return [b.right.saturating_sub(b.left), b.bottom.saturating_sub(b.top), b.back.saturating_sub(b.front)];
    }
    if is_buffer(from) {
        // SAFETY: a footprint location's union holds a footprint.
        let f = unsafe { from.Anonymous.PlacedFootprint.Footprint };
        return [f.Width, f.Height, f.Depth];
    }
    let Some(r) = from.pResource.as_ref() else { return [0; 3] };
    // SAFETY: a plain query on the caller's live resource; the union holds an index.
    let (d, index) = unsafe { (r.GetDesc(), from.Anonymous.SubresourceIndex) };
    let level = index % u32::from(d.MipLevels.max(1));
    let depth = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D { (u32::from(d.DepthOrArraySize) >> level).max(1) } else { 1 };
    [((d.Width >> level).max(1)) as u32, (d.Height >> level).max(1), depth]
}

/// The debug name of a resource, if it has one, with its size and format.
fn describe(r: Option<&ID3D12Resource>) -> String {
    let Some(r) = r else { return "-".into() };
    // SAFETY: plain queries on a live resource; the buffer holds `size` bytes.
    let (d, name) = unsafe {
        let d = r.GetDesc();
        let mut words = [0u16; 128];
        let mut size = (words.len() * 2) as u32;
        let name = r
            .GetPrivateData(&windows::Win32::Graphics::Direct3D::WKPDID_D3DDebugObjectNameW, &mut size, Some(words.as_mut_ptr().cast()))
            .ok()
            .map(|()| String::from_utf16_lossy(&words[..(size as usize / 2).min(words.len())]).trim_end_matches('\0').to_owned())
            .filter(|n| !n.is_empty());
        (d, name)
    };
    format!("{}x{}x{} f{} '{}'", d.Width, d.Height, d.DepthOrArraySize, d.Format.0, name.as_deref().unwrap_or("unnamed"))
}

fn count(site: &'static Location<'static>, row: usize, extent: [u32; 3], formats: [i32; 2], ends: impl FnOnce() -> [String; 2]) {
    let texels = extent.iter().map(|&e| u64::from(e)).product::<u64>();
    TABLE.add(site, row, texels);
    if texels <= BIG_FLOOR.load(Relaxed) {
        return;
    }
    let ends = ends();
    let mut big = BIG.lock().unwrap_or_else(|e| e.into_inner());
    big.push(Big { texels, site, row, extent, formats, ends });
    big.sort_by(|a, b| b.texels.cmp(&a.texels));
    big.truncate(BIGGEST);
    if big.len() == BIGGEST {
        BIG_FLOOR.store(big[BIGGEST - 1].texels, Relaxed);
    }
}

/// A `CopyTextureRegion` from `from` (`area` of it, or all) into `to`, recorded beside this call.
#[track_caller]
#[inline]
pub(crate) fn region(cause: Cause, to: *const D3D12_TEXTURE_COPY_LOCATION, from: *const D3D12_TEXTURE_COPY_LOCATION, area: Option<*const D3D12_BOX>) {
    if !on() {
        return;
    }
    let site = Location::caller();
    // SAFETY: the caller passes the copy's own locations and box, live for the call.
    let (Some(to), Some(from)) = (unsafe { to.as_ref() }, unsafe { from.as_ref() }) else { return };
    // SAFETY: as above.
    let area = area.and_then(|b| unsafe { b.as_ref() });
    let row = cause.row(is_buffer(from), is_buffer(to));
    count(site, row, extent(from, area), [format(from), format(to)], || {
        [describe(from.pResource.as_ref()), describe(to.pResource.as_ref())]
    });
}

/// A `CopyResource` of texture `from` into `to`, recorded beside this call (buffers are not counted).
#[track_caller]
#[inline]
pub(crate) fn resource(cause: Cause, to: &ID3D12Resource, from: &ID3D12Resource) {
    if !on() {
        return;
    }
    let site = Location::caller();
    // SAFETY: plain queries on live resources.
    let (d, f) = unsafe { (from.GetDesc(), to.GetDesc().Format.0) };
    if d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        return;
    }
    let deep = d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
    let layers = if deep { 1 } else { u64::from(d.DepthOrArraySize.max(1)) };
    let texels: u64 = (0..u32::from(d.MipLevels.max(1)))
        .map(|l| {
            let depth = if deep { (u64::from(d.DepthOrArraySize) >> l).max(1) } else { 1 };
            (d.Width >> l).max(1) * u64::from((d.Height >> l).max(1)) * depth * layers
        })
        .sum();
    // All of it as one row of texels: the size line gives the shape.
    let extent = [u32::try_from(texels).unwrap_or(u32::MAX), 1, 1];
    count(site, cause.row(false, false), extent, [d.Format.0, f], || [describe(Some(from)), describe(Some(to))]);
}

fn short(site: &Location<'_>) -> String {
    format!("{}:{}", site.file().rsplit(['\\', '/']).next().unwrap_or(""), site.line())
}

/// The frame line, once a second, and the largest copies every 10 s (called before submissions,
/// beside `crate::page_backing::tick`).
pub(crate) fn tick() {
    static LAST: Mutex<Option<(u64, Instant, Instant)>> = Mutex::new(None);
    if !on() {
        return;
    }
    let frame = crate::frame::current();
    let now = Instant::now();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let (since, at, big_at) = last.get_or_insert((frame, now, now));
    if now.duration_since(*at) < Duration::from_secs(1) {
        return;
    }
    let frames = frame.saturating_sub(*since).max(1) as f64;
    *since = frame;
    *at = now;
    let big_due = now.duration_since(*big_at) >= Duration::from_secs(10);
    if big_due {
        *big_at = now;
    }
    drop(last);
    let t = TABLE.take();
    let mt = |texels: u64| texels as f64 / frames / 1e6;
    let causes: Vec<String> =
        t.causes.iter().map(|&(r, n, x)| format!("{} {:.1} {:.2} mt", CAUSES[r], n as f64 / frames, mt(x))).collect();
    let sites: Vec<String> =
        t.sites.iter().take(8).map(|&(s, n, x)| format!("{} {:.1} {:.2} mt", short(s), n as f64 / frames, mt(x))).collect();
    tracing::info!(
        "texture copies on the card (DARNER_TEXCOPY_STATS=1), per frame: {:.1} copies, {:.2} megatexels; by cause [{}]; \
         by site, the 8 with the most megatexels: {}",
        t.all.0 as f64 / frames,
        mt(t.all.1),
        causes.join(", "),
        sites.join(", "),
    );
    if !big_due {
        return;
    }
    let big = std::mem::take(&mut *BIG.lock().unwrap_or_else(|e| e.into_inner()));
    BIG_FLOOR.store(0, Relaxed);
    let rows: Vec<String> = big
        .iter()
        .map(|b| {
            format!(
                "{} {} {} texels ({}x{}x{}) f{} to f{} from {} to {}",
                short(b.site),
                CAUSES[b.row],
                b.texels,
                b.extent[0],
                b.extent[1],
                b.extent[2],
                b.formats[0],
                b.formats[1],
                b.ends[0],
                b.ends[1]
            )
        })
        .collect();
    tracing::info!("texture copies on the card (DARNER_TEXCOPY_STATS=1), the {} largest in 10 s: {}", rows.len(), rows.join("; "));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texcopy_table_counts_by_site_and_cause() {
        let table = Table::new();
        let a = Location::caller();
        let b = Location::caller();
        table.add(a, Cause::Upload.row(true, false), 100);
        table.add(a, Cause::Upload.row(true, false), 50);
        table.add(b, Cause::Title.row(true, false), 1000);
        table.add(b, Cause::Title.row(false, true), 1);
        let t = table.take();
        assert_eq!(t.all, (4, 1151));
        assert_eq!(t.causes, vec![(1, 1, 1000), (2, 1, 1), (3, 2, 150)]);
        assert_eq!(t.sites.len(), 2);
        assert!(std::ptr::eq(t.sites[0].0, b), "most texels first");
        assert_eq!((t.sites[0].1, t.sites[0].2), (2, 1001));
        assert_eq!((t.sites[1].1, t.sites[1].2), (2, 150));
        let again = table.take();
        assert_eq!(again.all, (0, 0));
        assert!(again.causes.is_empty() && again.sites.is_empty(), "taking clears");
    }

    #[test]
    fn texcopy_title_copies_are_told_apart_by_their_ends() {
        assert_eq!(CAUSES[Cause::Title.row(false, false)], "game: texture to texture");
        assert_eq!(CAUSES[Cause::Title.row(true, false)], "game: buffer to texture");
        assert_eq!(CAUSES[Cause::Title.row(false, true)], "game: texture to buffer");
        assert_eq!(CAUSES[Cause::Other.row(true, true)], "other");
    }
}
