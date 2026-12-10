//! GDeflate side stores: the files `darner-repack` writes per archive
//! (`index.tsv`, `streams.bin`; the format is described in that crate's
//! documentation), and Darner's reader of them.
//!
//! `DARNER_GDEFLATE=count` (unset: nothing is looked for or loaded): the
//! stores of the archives the game opens are found and loaded, and each
//! request from a file is looked up in its archive's store and counted by
//! outcome; no request's bytes or timing change and nothing is written to
//! a store. The stores' folder is `DARNER_GDEFLATE_DIR`, else the sibling
//! `<game folder>-GDeflate`, used only if it holds `stats.tsv`.
//!
//! An archive's index is loaded on a thread of its own into an immutable
//! slice sorted by source offset; `open_file` never waits for it, and the
//! requests that arrive meanwhile count as loading. A store whose header
//! does not match the opened archive (size, modification time, format
//! version, path), or one of whose lines does not read or names bytes past
//! the end of `streams.bin`, is stale: it is never consulted, and one
//! warning says why. A torn last line (a stop while the tool wrote it) is
//! dropped.
//!
//! A request matches an entry with equal source offset, source size,
//! destination size and decoding options, and an intermediate size of at
//! least the entry's. A request cut differently is never stitched from
//! several entries: it is a miss, counted by how it lies.

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::{BCPACK, Request, ZLIB};

/// The format of `index.tsv` and `streams.bin`.
pub const VERSION: u32 = 1;
const MAGIC: &str = "darner-gdeflate";

/// A request's bytes as a store keys them.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Range {
    pub offset: u64,
    pub source: u32,
    pub destination: u32,
    pub options: u64,
}

impl std::fmt::Display for Range {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "offset {} source {} destination {} options {:#x}",
            self.offset, self.source, self.destination, self.options
        )
    }
}

/// One line of `index.tsv`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Entry {
    pub range: Range,
    pub intermediate: u32,
    pub decoded: u32,
    pub at: u64,
    pub len: u32,
    pub sum: u64,
}

impl Entry {
    pub fn line(&self) -> String {
        let r = &self.range;
        format!(
            "{}\t{}\t{}\t{}\t{}\t{:x}\t{}\t{}\t{:016x}\n",
            r.offset, r.source, self.intermediate, r.destination, self.decoded, r.options, self.at, self.len, self.sum
        )
    }

    pub fn parse(line: &str) -> Option<Entry> {
        let f: Vec<&str> = line.split('\t').collect();
        let [offset, source, intermediate, destination, decoded, options, at, len, sum] = f.as_slice() else {
            return None;
        };
        Some(Entry {
            range: Range {
                offset: offset.parse().ok()?,
                source: source.parse().ok()?,
                destination: destination.parse().ok()?,
                options: u64::from_str_radix(options, 16).ok()?,
            },
            intermediate: intermediate.parse().ok()?,
            decoded: decoded.parse().ok()?,
            at: at.parse().ok()?,
            len: len.parse().ok()?,
            sum: u64::from_str_radix(sum, 16).ok()?,
        })
    }

    pub fn end(&self) -> u64 {
        self.at + u64::from(self.len)
    }
}

/// The archive a store belongs to.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Header {
    pub size: u64,
    pub time: u64,
    pub path: String,
}

impl Header {
    pub fn line(&self) -> String {
        format!("{MAGIC}\t{VERSION}\t{}\t{}\t{}\n", self.size, self.time, self.path)
    }

    pub fn parse(line: &str) -> Option<Header> {
        Header::read(line).ok()
    }

    /// The header line read, or why it does not belong to this format.
    fn read(line: &str) -> Result<Header, String> {
        let mut f = line.splitn(5, '\t');
        if f.next() != Some(MAGIC) {
            return Err("its index has no header line".into());
        }
        let version = f.next().and_then(|v| v.parse::<u32>().ok());
        if version != Some(VERSION) {
            return Err(format!("its format version is {version:?}, this Darner reads {VERSION}"));
        }
        let header = (|| {
            Some(Header {
                size: f.next()?.parse().ok()?,
                time: f.next()?.parse().ok()?,
                path: f.next()?.to_string(),
            })
        })();
        header.ok_or_else(|| "its header line does not read".into())
    }
}

/// The store folder of the archive `rel` under `output`.
pub fn dir(output: &Path, rel: &Path) -> PathBuf {
    let name = rel.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    output.join(rel.parent().unwrap_or(Path::new(""))).join(format!("{name}.gdeflate"))
}

/// The lines of a store's index that are whole, belong to `header` and name
/// bytes inside a `streams.bin` of `streams_len`; `None` when the header
/// differs (or there is none): the store starts over. The tool's reading,
/// to resume a store; Darner's own is stricter ([`load`]).
pub fn read_index(text: &str, header: &Header, streams_len: u64) -> Option<Vec<Entry>> {
    let mut lines = text.split_inclusive('\n');
    let first = lines.next()?;
    let first = first.strip_suffix('\n')?;
    if Header::parse(first.trim_end_matches('\r'))? != *header {
        return None;
    }
    let mut kept = Vec::new();
    for line in lines {
        // A line without its end was torn by a stop while writing.
        let Some(line) = line.strip_suffix('\n') else { break };
        match Entry::parse(line.trim_end_matches('\r')) {
            Some(e) if e.end() <= streams_len => kept.push(e),
            _ => break,
        }
    }
    Some(kept)
}

// Darner's reader.

/// One entry as a loaded store keeps it, 40 bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Slot {
    offset: u64,
    /// The stream's offset in `streams.bin` (low 56 bits) and the entry's
    /// options (high 8).
    at_options: u64,
    source: u32,
    destination: u32,
    intermediate: u32,
    /// What the CPU decode wrote (zlib alone may end short of the
    /// destination).
    decoded: u32,
    /// The stream's length.
    len: u32,
    /// The low half of the checksum of the decoded bytes.
    sum: u32,
}

const AT_BITS: u32 = 56;

impl Slot {
    /// `None` when the entry's stream offset or options do not fit.
    fn of(e: &Entry) -> Option<Slot> {
        if e.at >> AT_BITS != 0 || e.range.options > 0xff {
            return None;
        }
        Some(Slot {
            offset: e.range.offset,
            at_options: e.at | e.range.options << AT_BITS,
            source: e.range.source,
            destination: e.range.destination,
            intermediate: e.intermediate,
            decoded: e.decoded,
            len: e.len,
            sum: e.sum as u32,
        })
    }

    fn options(&self) -> u64 {
        self.at_options >> AT_BITS
    }

    /// The end of its source range in the archive.
    fn end(&self) -> u64 {
        self.offset + u64::from(self.source)
    }
}

/// A loaded store, or why there is none.
#[derive(Debug)]
pub(crate) enum State {
    /// No store for the archive: it lies outside the game's folder, or its
    /// store folder holds no index.
    NoStore,
    /// Not used, for the reason given once in a warning.
    Stale,
    /// The entries by source offset.
    Ready(Box<[Slot]>),
}

/// An archive's store as its file object holds it: unset while it loads.
pub(crate) type Side = Arc<OnceLock<State>>;

/// What [`load`] found.
#[derive(Debug)]
pub(crate) enum Loaded {
    /// No `index.tsv` in the store folder.
    Absent,
    Stale(String),
    /// The entries, and the stream bytes they name.
    Ready(Box<[Slot]>, u64),
}

/// Same path text, case and separators aside.
fn same_path(a: &str, b: &str) -> bool {
    let plain = |s: &str| s.trim_start_matches(['\\', '/']).replace('/', "\\").to_lowercase();
    plain(a) == plain(b)
}

/// The store in `dir` for the archive `rel` (under the game's folder) of
/// `size` bytes and modification time `time` (FILETIME).
pub(crate) fn load(dir: &Path, rel: &Path, size: u64, time: u64) -> Loaded {
    use std::io::BufRead;
    let index = match std::fs::File::open(dir.join("index.tsv")) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Loaded::Absent,
        Err(e) => return Loaded::Stale(format!("its index does not open: {e}")),
    };
    let streams_len = match std::fs::metadata(dir.join("streams.bin")) {
        Ok(m) => m.len(),
        Err(e) => return Loaded::Stale(format!("its streams.bin does not open: {e}")),
    };
    let mut index = std::io::BufReader::with_capacity(256 << 10, index);
    let mut line = String::new();
    let whole = |line: &str| line.strip_suffix('\n').map(|l| l.trim_end_matches('\r').to_owned());
    let header = match index.read_line(&mut line) {
        Ok(_) => whole(&line),
        Err(e) => return Loaded::Stale(format!("its index does not read: {e}")),
    };
    let Some(header) = header else { return Loaded::Stale("its index has no whole header line".into()) };
    let header = match Header::read(&header) {
        Ok(h) => h,
        Err(why) => return Loaded::Stale(why),
    };
    if header.size != size {
        return Loaded::Stale(format!("the archive's size is {size}, the store was made for {}", header.size));
    }
    if header.time != time {
        return Loaded::Stale(format!("the archive's modification time is {time}, the store was made for {}", header.time));
    }
    let rel_text = rel.to_string_lossy();
    if !same_path(&header.path, &rel_text) {
        return Loaded::Stale(format!("the store was made for the archive {}", header.path));
    }
    let mut slots = Vec::new();
    let mut streams = 0u64;
    for number in 2.. {
        line.clear();
        match index.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => return Loaded::Stale(format!("its index does not read: {e}")),
        }
        // A line without its end was torn by a stop while writing.
        let Some(text) = whole(&line) else { break };
        let Some(entry) = Entry::parse(&text) else {
            return Loaded::Stale(format!("line {number} of its index does not read"));
        };
        if entry.end() > streams_len {
            return Loaded::Stale(format!("line {number} names bytes past the end of streams.bin ({streams_len} bytes)"));
        }
        let Some(slot) = Slot::of(&entry) else {
            return Loaded::Stale(format!("line {number} has a stream offset or options out of range"));
        };
        streams += u64::from(entry.len);
        slots.push(slot);
    }
    slots.sort_by_key(|s| s.offset);
    Loaded::Ready(slots.into_boxed_slice(), streams)
}

/// How a request lies against its archive's store.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Outcome {
    /// An entry the request is: the store would serve it.
    Hit,
    /// No entry touches its bytes.
    Absent,
    /// An entry starts where it does, but its sizes, options or
    /// intermediate size differ.
    Different,
    /// It starts inside an entry, or spans entries without starting at one.
    Inside,
    /// Its store is still loading.
    Loading,
    Stale,
    /// No store for the archive.
    NoStore,
}

const OUTCOMES: [(Outcome, &str); 7] = [
    (Outcome::Hit, "hit"),
    (Outcome::Absent, "absent"),
    (Outcome::Different, "cut_differently"),
    (Outcome::Inside, "inside_or_spanning"),
    (Outcome::Loading, "loading"),
    (Outcome::Stale, "stale"),
    (Outcome::NoStore, "no_store"),
];

/// The outcome of `request` (from a file) in the entries `slots`.
pub(super) fn find(slots: &[Slot], request: &Request) -> Outcome {
    let start = request.offset;
    let end = start + u64::from(request.source_size);
    let decoding = request.options & (ZLIB | BCPACK);
    let first = slots.partition_point(|s| s.offset < start);
    let at_start = slots[first..].iter().take_while(|s| s.offset == start);
    let mut started = false;
    for s in at_start {
        started = true;
        if s.source == request.source_size
            && s.destination == request.destination_size
            && s.options() == decoding
            && request.intermediate_size >= s.intermediate
        {
            return Outcome::Hit;
        }
    }
    if started {
        return Outcome::Different;
    }
    let inside = first > 0 && slots[first - 1].end() > start;
    let spans = slots.get(first).is_some_and(|s| s.offset < end);
    if inside || spans { Outcome::Inside } else { Outcome::Absent }
}

/// The outcome of a request whose file holds `side`.
fn outcome(side: &Side, request: &Request) -> Outcome {
    match side.get() {
        None => Outcome::Loading,
        Some(State::NoStore) => Outcome::NoStore,
        Some(State::Stale) => Outcome::Stale,
        Some(State::Ready(slots)) => find(slots, request),
    }
}

/// Requests and destination bytes by outcome, since the start.
static REQUESTS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
static BYTES: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

fn index_of(o: Outcome) -> usize {
    OUTCOMES.iter().position(|(x, _)| *x == o).unwrap_or(0)
}

/// Counts a request about to be read and decoded; `side` is its file's
/// store (`None`: the switch is off, or a memory source). Only counts.
pub(super) fn count(request: &Request, side: Option<&Side>) {
    let Some(side) = side else { return };
    let i = index_of(outcome(side, request));
    REQUESTS[i].fetch_add(1, Ordering::Relaxed);
    BYTES[i].fetch_add(u64::from(request.destination_size), Ordering::Relaxed);
}

#[cfg(test)]
pub(crate) fn hits() -> u64 {
    REQUESTS[0].load(Ordering::Relaxed)
}

/// The info line of the outcomes since the last one, every 5 s with the
/// requests' own line; nothing with the switch off.
pub(crate) fn report(seconds: f64) {
    if config().is_none() {
        return;
    }
    static LAST: Mutex<[u64; 14]> = Mutex::new([0; 14]);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let mut now = [0u64; 14];
    for i in 0..7 {
        now[i] = REQUESTS[i].load(Ordering::Relaxed);
        now[7 + i] = BYTES[i].load(Ordering::Relaxed);
    }
    let d: Vec<u64> = now.iter().zip(last.iter()).map(|(n, l)| n - l).collect();
    *last = now;
    let mb = |i: usize| (d[7 + i] as f64 / 1e5).round() / 10.0;
    tracing::info!(
        hit = d[0],
        hit_mb = mb(0),
        absent = d[1],
        absent_mb = mb(1),
        cut_differently = d[2],
        cut_differently_mb = mb(2),
        inside_or_spanning = d[3],
        inside_or_spanning_mb = mb(3),
        loading = d[4],
        loading_mb = mb(4),
        stale = d[5],
        stale_mb = mb(5),
        no_store = d[6],
        no_store_mb = mb(6),
        "dstorage: GDeflate side stores (DARNER_GDEFLATE=count), last {seconds:.1} s"
    );
}

// Where the stores are.

struct Config {
    /// The game's folder, absolute.
    game: PathBuf,
    /// The stores' folder.
    stores: PathBuf,
}

static CONFIG: Mutex<Option<Arc<Config>>> = Mutex::new(None);

fn config() -> Option<Arc<Config>> {
    CONFIG.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn install(game: PathBuf, stores: PathBuf) {
    *CONFIG.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(Config { game, stores }));
}

/// With `DARNER_GDEFLATE=count`, the side stores of the game in `game` are
/// looked for: in `DARNER_GDEFLATE_DIR`, else the sibling
/// `<game folder>-GDeflate`, if it holds `stats.tsv`.
pub(crate) fn use_stores(game: &Path) {
    match std::env::var("DARNER_GDEFLATE").as_deref().map(str::trim) {
        Ok("count") => {}
        Err(_) | Ok("" | "0") => return,
        Ok(other) => {
            tracing::warn!(value = other, "dstorage: DARNER_GDEFLATE takes only `count`: side stores off");
            return;
        }
    }
    let game = std::path::absolute(game).unwrap_or_else(|_| game.to_owned());
    let stores = match std::env::var_os("DARNER_GDEFLATE_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => {
            let Some(name) = game.file_name() else {
                tracing::warn!(game = %game.display(), "dstorage: GDeflate side stores off: the game's folder has no name");
                return;
            };
            let mut sibling = name.to_owned();
            sibling.push("-GDeflate");
            game.with_file_name(sibling)
        }
    };
    if !stores.join("stats.tsv").is_file() {
        tracing::warn!(stores = %stores.display(), "dstorage: GDeflate side stores off: no stats.tsv in their folder");
        return;
    }
    tracing::info!(game = %game.display(), stores = %stores.display(), "dstorage: GDeflate side stores counted (DARNER_GDEFLATE=count)");
    install(game, stores);
}

/// `path` without a `\\?\` prefix (`\\?\UNC\` back to `\\`).
fn plain(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_owned()
    }
}

/// `host` relative to `game`, letter case ignored; `None` when it lies
/// outside it.
pub(crate) fn relative(game: &Path, host: &Path) -> Option<PathBuf> {
    let (game, host) = (plain(game), plain(host));
    let same = |a: Component, b: Component| a.as_os_str().to_string_lossy().to_lowercase() == b.as_os_str().to_string_lossy().to_lowercase();
    let mut rest = host.components().filter(|c| *c != Component::CurDir);
    for g in game.components().filter(|c| *c != Component::CurDir) {
        if !same(g, rest.next()?) {
            return None;
        }
    }
    let rel: PathBuf = rest.collect();
    (!rel.as_os_str().is_empty()).then_some(rel)
}

/// The store of a file the game opened by `name`, its load started on a
/// thread of its own; `None` with the switch off. Never waits for a load.
pub(crate) fn opened(name: &str, file: &std::fs::File) -> Option<Side> {
    let config = config()?;
    let wide: Vec<u16> = name.encode_utf16().collect();
    let host = match crate::modules::files::translate(&wide) {
        Some(mut host) => {
            host.pop();
            PathBuf::from(String::from_utf16_lossy(&host))
        }
        None => PathBuf::from(name),
    };
    let side: Side = Arc::new(OnceLock::new());
    let Some(rel) = relative(&config.game, &host) else {
        let _ = side.set(State::NoStore);
        return Some(side);
    };
    let meta = {
        use std::os::windows::fs::MetadataExt;
        file.metadata().map(|m| (m.file_size(), m.last_write_time()))
    };
    let Ok((size, time)) = meta else {
        let _ = side.set(State::NoStore);
        return Some(side);
    };
    let filled = side.clone();
    let dir = dir(&config.stores, &rel);
    let spawned = std::thread::Builder::new().name("darner-gdeflate-index".into()).spawn(move || {
        let started = std::time::Instant::now();
        let state = match load(&dir, &rel, size, time) {
            Loaded::Absent => State::NoStore,
            Loaded::Stale(why) => {
                tracing::warn!(archive = %rel.display(), "dstorage: a GDeflate side store is stale and not used: {why}");
                State::Stale
            }
            Loaded::Ready(slots, streams) => {
                tracing::info!(
                    archive = %rel.display(),
                    entries = slots.len(),
                    streams_mb = format_args!("{:.1}", streams as f64 / 1e6),
                    load_ms = started.elapsed().as_millis() as u64,
                    "dstorage: GDeflate side store loaded"
                );
                State::Ready(slots)
            }
        };
        let _ = filled.set(state);
    });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "dstorage: a GDeflate side store's loading thread did not start");
        let _ = side.set(State::NoStore);
    }
    Some(side)
}

#[cfg(test)]
pub(crate) fn install_for_test(game: PathBuf, stores: PathBuf) {
    install(game, stores);
}

#[cfg(test)]
mod tests {
    use super::*;

    const Z: u64 = ZLIB;
    const B: u64 = 3 << 1;

    fn entry(offset: u64, source: u32, destination: u32, options: u64, intermediate: u32, at: u64, len: u32) -> Entry {
        Entry { range: Range { offset, source, destination, options }, intermediate, decoded: destination, at, len, sum: 0x1234_5678_9abc_def0 }
    }

    fn ask(offset: u64, source: u32, destination: u32, options: u64, intermediate: u32) -> Request {
        Request {
            options,
            destination: std::ptr::null_mut(),
            page_offset: 0,
            destination_size: destination,
            source: std::ptr::null(),
            offset,
            source_size: source,
            intermediate_size: intermediate,
            tag: 0,
            name: std::ptr::null(),
        }
    }

    fn slots(entries: &[Entry]) -> Box<[Slot]> {
        let mut s: Vec<Slot> = entries.iter().map(|e| Slot::of(e).unwrap()).collect();
        s.sort_by_key(|s| s.offset);
        s.into_boxed_slice()
    }

    #[test]
    fn a_slot_is_40_bytes() {
        assert_eq!(size_of::<Slot>(), 40);
        let s = Slot::of(&entry(7, 1, 2, B | Z, 3, (1 << 56) - 1, 4)).unwrap();
        assert_eq!((s.options(), s.at_options & ((1 << 56) - 1)), (B | Z, (1 << 56) - 1));
        assert_eq!(Slot::of(&entry(7, 1, 2, Z, 3, 1 << 56, 4)), None);
    }

    #[test]
    fn requests_are_told_by_how_they_lie() {
        let s = slots(&[entry(1000, 100, 4096, B | Z, 500, 0, 50), entry(2000, 100, 4096, Z, 0, 50, 50)]);
        assert_eq!(find(&s, &ask(1000, 100, 4096, B | Z, 500)), Outcome::Hit);
        assert_eq!(find(&s, &ask(2000, 100, 4096, Z, 0)), Outcome::Hit);
        // Another destination, source, options or a smaller intermediate.
        assert_eq!(find(&s, &ask(1000, 100, 8192, B | Z, 500)), Outcome::Different);
        assert_eq!(find(&s, &ask(1000, 99, 4096, B | Z, 500)), Outcome::Different);
        assert_eq!(find(&s, &ask(1000, 100, 4096, B, 500)), Outcome::Different);
        assert_eq!(find(&s, &ask(1000, 100, 4096, B | Z, 499)), Outcome::Different);
        // Options outside the decoding bits do not take part.
        assert_eq!(find(&s, &ask(2000, 100, 4096, Z | 1 << 21, 0)), Outcome::Hit);
        // Inside one entry; spanning two; starting between and reaching one.
        assert_eq!(find(&s, &ask(1050, 10, 4096, B | Z, 500)), Outcome::Inside);
        assert_eq!(find(&s, &ask(1050, 1000, 4096, B | Z, 500)), Outcome::Inside);
        assert_eq!(find(&s, &ask(1500, 600, 4096, Z, 0)), Outcome::Inside);
        // Touching no entry: between, before, after, ending where one starts.
        assert_eq!(find(&s, &ask(1100, 900, 4096, Z, 0)), Outcome::Absent);
        assert_eq!(find(&s, &ask(0, 10, 4096, Z, 0)), Outcome::Absent);
        assert_eq!(find(&s, &ask(5000, 10, 4096, Z, 0)), Outcome::Absent);
        assert_eq!(find(&[], &ask(1000, 100, 4096, B | Z, 500)), Outcome::Absent);
    }

    #[test]
    fn the_intermediate_size_may_be_larger_than_the_entrys() {
        let s = slots(&[entry(0, 100, 4096, B | Z, 500, 0, 50)]);
        assert_eq!(find(&s, &ask(0, 100, 4096, B | Z, 500)), Outcome::Hit);
        assert_eq!(find(&s, &ask(0, 100, 4096, B | Z, 9000)), Outcome::Hit);
        assert_eq!(find(&s, &ask(0, 100, 4096, B | Z, 0)), Outcome::Different);
    }

    #[test]
    fn several_entries_at_one_offset() {
        let s = slots(&[entry(0, 100, 4096, Z, 0, 0, 50), entry(0, 100, 8192, Z, 0, 50, 50)]);
        assert_eq!(find(&s, &ask(0, 100, 8192, Z, 0)), Outcome::Hit);
        assert_eq!(find(&s, &ask(0, 100, 4096, Z, 0)), Outcome::Hit);
        assert_eq!(find(&s, &ask(0, 100, 100, Z, 0)), Outcome::Different);
    }

    struct Store {
        _dir: tempfile::TempDir,
        path: PathBuf,
        header: Header,
    }

    fn store(header: Header, entries: &[Entry], streams: u64, tail: &str) -> Store {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rpf.gdeflate");
        std::fs::create_dir(&path).unwrap();
        let mut text = header.line();
        for e in entries {
            text.push_str(&e.line());
        }
        text.push_str(tail);
        std::fs::write(path.join("index.tsv"), text).unwrap();
        std::fs::write(path.join("streams.bin"), vec![0u8; streams as usize]).unwrap();
        Store { _dir: dir, path, header }
    }

    fn header() -> Header {
        Header { size: 1 << 20, time: 133_000_000_000_000_000, path: "Data\\A.rpf".into() }
    }

    fn two() -> [Entry; 2] {
        [entry(2000, 100, 4096, Z, 0, 50, 70), entry(1000, 100, 4096, B | Z, 500, 0, 50)]
    }

    fn loaded(s: &Store, rel: &str, size: u64, time: u64) -> Loaded {
        load(&s.path, Path::new(rel), size, time)
    }

    #[test]
    fn a_store_loads_sorted_and_with_any_letter_case() {
        let s = store(header(), &two(), 120, "");
        let Loaded::Ready(slots, streams) = loaded(&s, "data/a.RPF", s.header.size, s.header.time) else { panic!() };
        assert_eq!(streams, 120);
        assert_eq!(slots.iter().map(|s| s.offset).collect::<Vec<_>>(), [1000, 2000]);
        assert_eq!(slots[0].sum, 0x9abc_def0);
    }

    #[test]
    fn a_torn_last_line_is_dropped() {
        let torn = entry(3000, 1, 1, Z, 0, 0, 1).line();
        let s = store(header(), &two(), 120, torn.trim_end());
        let Loaded::Ready(slots, _) = loaded(&s, "Data\\A.rpf", s.header.size, s.header.time) else { panic!() };
        assert_eq!(slots.len(), 2);
    }

    #[test]
    fn stale_stores_are_refused() {
        let h = header();
        let s = store(h.clone(), &two(), 120, "");
        let stale = |l: Loaded| matches!(l, Loaded::Stale(_));
        assert!(stale(loaded(&s, "Data\\A.rpf", h.size + 1, h.time)), "by size");
        assert!(stale(loaded(&s, "Data\\A.rpf", h.size, h.time + 1)), "by time");
        assert!(stale(loaded(&s, "Data\\B.rpf", h.size, h.time)), "by path");
        assert!(stale(loaded(&s, "A.rpf", h.size, h.time)), "by folder");
        // A stream past the end of streams.bin.
        let short = store(h.clone(), &two(), 119, "");
        assert!(stale(loaded(&short, "Data\\A.rpf", h.size, h.time)));
        // A line in the middle that does not read.
        let bad = store(h.clone(), &two(), 120, "x\n");
        assert!(stale(loaded(&bad, "Data\\A.rpf", h.size, h.time)));
        // Another format version.
        let other = store(h.clone(), &[], 0, "");
        let text = std::fs::read_to_string(other.path.join("index.tsv")).unwrap();
        let text = text.replacen(&format!("{MAGIC}\t{VERSION}\t"), &format!("{MAGIC}\t{}\t", VERSION + 1), 1);
        std::fs::write(other.path.join("index.tsv"), text).unwrap();
        let Loaded::Stale(why) = loaded(&other, "Data\\A.rpf", h.size, h.time) else { panic!("by version") };
        assert!(why.contains("version"), "{why}");
    }

    #[test]
    fn a_folder_without_an_index_has_no_store() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(load(dir.path(), Path::new("a.rpf"), 1, 1), Loaded::Absent));
    }

    #[test]
    fn archives_map_to_store_folders() {
        let game = Path::new(r"D:\Games\The Game");
        let rel = relative(game, Path::new(r"d:\games\THE GAME\Sub\Folder\X.rpf")).unwrap();
        assert_eq!(rel, Path::new(r"Sub\Folder\X.rpf"));
        assert_eq!(relative(game, Path::new(r"\\?\D:\Games\The Game\x.rpf")).unwrap(), Path::new("x.rpf"));
        assert_eq!(relative(game, Path::new(r"D:\Games\The Gamer\x.rpf")), None);
        assert_eq!(relative(game, Path::new(r"D:\Other\x.rpf")), None);
        assert_eq!(relative(game, game), None);
        assert_eq!(dir(Path::new(r"D:\Out"), &rel), Path::new(r"D:\Out\Sub\Folder\X.rpf.gdeflate"));
    }
}
