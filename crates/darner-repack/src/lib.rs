//! The game's compressed streaming ranges re-encoded as GDeflate, for
//! decoding on the card later: the core of `darner repack` and of the
//! conversion window. The input folder (the game's) is only read; side
//! stores are written into another folder. Originals are never changed or
//! deleted.
//!
//! Use: [`detect`] the folders where the program lies in the game's folder,
//! [`scan`] what there is to convert, [`needed`] and [`space`] (or
//! [`check_space`]) before starting, then [`convert`] with a [`Progress`].
//!
//! Which ranges exist comes from three sources, merged (`scan`):
//! - an archive's own table, read without the game running: texture packs
//!   (`.ttpf`) only (`table.rs`);
//! - an entry table of the other archives (`.rpf`) made by an outside RPF9
//!   reader, given by the caller or found as `entries.tsv` in the output
//!   folder or beside it (`entries.rs`);
//! - a streaming log (`DARNER_DSTORAGE_LOG`) of the game's requests, given by
//!   the caller or found as `requests.log` in the output folder or beside it
//!   (`trace.rs`). Without an entry table, `.rpf` archives are known only
//!   from a log.
//!
//! Per archive, in `<output>\<folder under input>\<archive file name>.gdeflate\`:
//! - `streams.bin`: the GDeflate streams, appended one after another.
//! - `index.tsv`: a header line `darner-gdeflate`, format version, the
//!   archive's size, its modification time (FILETIME, as Darner's
//!   decoded-result store keys a file), its path under the input folder; then
//!   one line per range, tab-separated: source offset, source bytes, zlib
//!   intermediate bytes (the request's own where the log gave it and zlib is
//!   used, else the inflated length with zlib before BCPack, else 0),
//!   destination bytes, decoded bytes (what the CPU decode wrote; zlib alone
//!   may end short of the destination), options (hex, `ZLIB` and the BCPack
//!   bits only), offset and length in `streams.bin`, and the first 8 bytes of
//!   the BLAKE3 of the decoded bytes (hex, little-endian `u64`). The fields
//!   are those of the decoded-result store's key (`dstorage/store.rs`
//!   `Key::of`), so that a request can be looked up by them.
//!
//! And `<output>\stats.tsv`: a header line `darner-gdeflate-stats` and the
//! format version, then per archive converted: ranges, source bytes,
//! destination bytes, GDeflate bytes, its path under the input folder. From
//! it [`needed`] takes the measured ratio of GDeflate to destination bytes.
//!
//! A line is written after its stream, both flushed per range. A store is
//! resumed: lines that parse and whose stream lies inside `streams.bin` are
//! kept (and their ranges skipped), the rest and any stream bytes past the
//! last kept line are cut off. A header that does not match the archive's
//! size and time starts that store over.
//!
//! Each stream is decoded back and compared with the CPU decode before it is
//! written: a mismatch stops the conversion with the range named. A range the
//! CPU decoder refuses (damaged data) is skipped and counted, as the game's
//! request for it fails too.
//!
//! Within an archive, worker threads ([`Options::threads`]) read, decode,
//! encode and check ranges; the thread that called [`convert`] is the one
//! writer, and takes their results strictly in the plan's order, so a store
//! is byte for byte what one thread makes and resumes the same way. Workers
//! run at most [`window`] ranges ahead of the writer: with ranges of
//! destination size `D`, about `window * D` of streams waiting plus three
//! buffers of `D` per worker (source, decode, decode back) are held at most.
//!
//! The GDeflate codec is Microsoft's DirectStorage runtime
//! (`DStorageCreateCompressionCodec`, `dstorage.dll` and `dstoragecore.dll`),
//! loaded from the folder given, else `DARNER_DSTORAGE_RUNTIME`, else the
//! folder of this program.
#![cfg(windows)]

mod codec;
mod entries;
mod store;
mod table;
mod trace;

use store::Header;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

// Request options (`dstorage.rs`).
const ZLIB: u64 = 1;
const BCPACK: u64 = 0xf << 1;
const PAGE_DESTINATION: u64 = 1 << 21;

/// The game's executable, as `darner play` looks for it beside itself
/// (`apps/darner/src/play.rs` `GAME`).
const GAME: &str = "game_scarlett_master.exe";
/// The extensions of the game's archives, case ignored.
const ARCHIVES: [&str; 2] = ["rpf", "ttpf"];

/// A request's bytes as the store keys them.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
struct Range {
    offset: u64,
    source: u32,
    destination: u32,
    options: u64,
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

fn is_archive(path: &Path) -> bool {
    path.extension().is_some_and(|e| ARCHIVES.iter().any(|a| e.eq_ignore_ascii_case(a)))
}

/// The folders of a conversion.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Folders {
    /// The game's folder.
    pub input: PathBuf,
    /// Where the side stores go: `<game folder>-GDeflate` beside it.
    pub output: PathBuf,
}

/// The folders when `exe_dir` (the folder of this tool's program) holds the
/// game: its executable or an archive (`.rpf`) lies directly in it. The
/// output is the sibling `<folder name>-GDeflate`. `None` when it does not
/// hold the game, or has no parent.
pub fn detect(exe_dir: &Path) -> Option<Folders> {
    let input = std::path::absolute(exe_dir).ok()?;
    let game = input.join(GAME).is_file()
        || std::fs::read_dir(&input).ok()?.filter_map(std::result::Result::ok).any(|e| {
            let path = e.path();
            path.extension().is_some_and(|x| x.eq_ignore_ascii_case("rpf")) && path.is_file()
        });
    if !game {
        return None;
    }
    let name = input.file_name()?.to_string_lossy().into_owned();
    let output = input.parent()?.join(format!("{name}-GDeflate"));
    Some(Folders { input, output })
}

/// The file `name` for `output`: in it, else beside it.
fn found(output: &Path, name: &str) -> Option<PathBuf> {
    let inside = output.join(name);
    let beside = output.parent().map(|p| p.join(name));
    [Some(inside), beside].into_iter().flatten().find(|p| p.is_file())
}

/// The request log found for `output`: `requests.log` in it, else beside it.
pub fn requests_log(output: &Path) -> Option<PathBuf> {
    found(output, "requests.log")
}

/// The entry table found for `output`: `entries.tsv` in it, else beside it.
pub fn entry_table(output: &Path) -> Option<PathBuf> {
    found(output, "entries.tsv")
}

/// One file of the input folder: an archive, or a file a log named.
#[derive(Clone, Debug)]
pub struct FileItem {
    /// Its path under the input folder.
    pub relative_path: PathBuf,
    /// Its size.
    pub archive_bytes: u64,
    /// Its compressed ranges known (from its table or a log).
    pub ranges: usize,
    /// Their source bytes in the archive.
    pub compressed_bytes: u64,
    /// Their destination (decoded) bytes: the worst case of what their
    /// GDeflate streams take.
    pub decoded_bytes: u64,
    /// Ranges already in its store in the output from an earlier run.
    pub done_ranges: usize,
    /// Their destination bytes.
    pub done_bytes: u64,
    /// Whether any range is known; a file without is not converted.
    pub known: bool,
    /// Its ranges, each with the request's zlib intermediate bytes (0 when
    /// not known), by offset.
    list: Vec<(Range, u32)>,
}

/// What `stats.tsv` measured over earlier conversions.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Measured {
    /// Destination bytes converted.
    pub destination: u64,
    /// GDeflate bytes they took.
    pub written: u64,
}

/// What a conversion would do.
#[derive(Clone, Debug)]
pub struct Scan {
    /// The game's archives and the files a log named, by path.
    pub files: Vec<FileItem>,
    /// The summed size of the files with known ranges: the unit of overall
    /// progress (each file's `file_progress` runs from 0 to its size).
    pub total_bytes: u64,
    /// What could not be used, and why: archives whose table did not read,
    /// paths of a log not found under the input folder.
    pub skipped: Vec<(PathBuf, String)>,
    /// Requests of the log left out: from memory, not decoded, failed, or
    /// from a file no line named.
    pub skipped_requests: u64,
    /// The request log read, if any.
    pub requests: Option<PathBuf>,
    /// The entry table read, if any.
    pub entries: Option<PathBuf>,
    /// Chunks of the entry table left out: not zlib, or encrypted.
    pub skipped_chunks: u64,
    /// From `stats.tsv` in the output, if there is one.
    pub measured: Option<Measured>,
}

/// What there is to convert from `input` into `output`. Ranges come from,
/// in this order: texture packs' own tables; `entries`, an entry table
/// (`entries.rs`; without one, [`entry_table`] of `output` if there is one);
/// `requests`, a streaming log (without one, [`requests_log`] of `output` if
/// there is one). Each file's store in `output` (which need not exist) is
/// read for what is done already.
pub fn scan(input: &Path, output: &Path, requests: Option<&Path>, entries: Option<&Path>) -> Result<Scan> {
    let input = input.canonicalize().with_context(|| format!("the input folder {}", input.display()))?;
    let output_real = output.canonicalize().ok();
    let mut sizes: BTreeMap<PathBuf, u64> = BTreeMap::new();
    let walk = walkdir::WalkDir::new(&input).into_iter().filter_entry(|e| output_real.as_deref() != Some(e.path()));
    for e in walk.filter_map(std::result::Result::ok).filter(|e| e.file_type().is_file()) {
        if let Ok(rel) = e.path().strip_prefix(&input) {
            sizes.insert(rel.to_path_buf(), e.metadata().map_or(0, |m| m.len()));
        }
    }

    let mut wanted: BTreeMap<PathBuf, BTreeMap<Range, u32>> = BTreeMap::new();
    let mut skipped = Vec::new();
    let packs = sizes.keys().filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("ttpf")));
    for rel in packs {
        match table::ranges(&input.join(rel)) {
            Ok(ranges) => wanted.entry(rel.clone()).or_default().extend(ranges.into_iter().map(|r| (r, 0))),
            Err(why) => skipped.push((rel.clone(), format!("its table: {why}"))),
        }
    }
    let entries = entries.map(Path::to_path_buf).or_else(|| entry_table(output));
    let mut skipped_chunks = 0;
    if let Some(table) = &entries {
        let file = File::open(table).with_context(|| format!("opening {}", table.display()))?;
        let (files, left_out) = entries::parse(std::io::BufReader::new(file))?;
        skipped_chunks = left_out;
        for (path, ranges) in files {
            match trace::find_in(sizes.keys(), &path) {
                Some(rel) => wanted.entry(rel).or_default().extend(ranges.into_iter().map(|r| (r, 0))),
                None => skipped.push((PathBuf::from(&path), format!("not in the input folder ({} chunks)", ranges.len()))),
            }
        }
    }
    let requests = requests.map(Path::to_path_buf).or_else(|| requests_log(output));
    let mut skipped_requests = 0;
    if let Some(log) = &requests {
        let file = File::open(log).with_context(|| format!("opening {}", log.display()))?;
        let trace = trace::parse(std::io::BufReader::new(file))?;
        skipped_requests = trace.skipped;
        for (game_path, ranges) in trace.files {
            match trace::find_in(sizes.keys(), &game_path) {
                Some(rel) => {
                    let known = wanted.entry(rel).or_default();
                    for (range, intermediate) in ranges {
                        let i = known.entry(range).or_default();
                        *i = (*i).max(intermediate);
                    }
                }
                None => skipped.push((PathBuf::from(&game_path), format!("not in the input folder ({} ranges)", ranges.len()))),
            }
        }
    }

    let mut files = Vec::new();
    let mut total_bytes = 0;
    for (rel, archive_bytes) in &sizes {
        let ranges = wanted.remove(rel).unwrap_or_default();
        if ranges.is_empty() && !is_archive(rel) {
            continue;
        }
        let list: Vec<(Range, u32)> = ranges.into_iter().collect();
        let done: BTreeSet<Range> = match Header::of(&input, rel) {
            Ok((header, _)) if !list.is_empty() => {
                store::kept(&store::dir(output, rel), &header).into_iter().flatten().map(|e| e.range).collect()
            }
            _ => BTreeSet::new(),
        };
        let done_list = list.iter().filter(|(r, _)| done.contains(r));
        let known = !list.is_empty();
        if known {
            total_bytes += archive_bytes;
        }
        files.push(FileItem {
            relative_path: rel.clone(),
            archive_bytes: *archive_bytes,
            ranges: list.len(),
            compressed_bytes: list.iter().map(|(r, _)| u64::from(r.source)).sum(),
            decoded_bytes: list.iter().map(|(r, _)| u64::from(r.destination)).sum(),
            done_ranges: done_list.clone().count(),
            done_bytes: done_list.map(|(r, _)| u64::from(r.destination)).sum(),
            known,
            list,
        });
    }
    let stats = store::read_stats(output);
    let measured = Measured {
        destination: stats.values().map(|s| s.destination).sum(),
        written: stats.values().map(|s| s.written).sum(),
    };
    Ok(Scan {
        files,
        total_bytes,
        skipped,
        skipped_requests,
        requests,
        entries,
        skipped_chunks,
        measured: (measured.destination > 0).then_some(measured),
    })
}

/// Free bytes on the volume of `output` (or of its nearest folder that
/// exists).
pub fn space(output: &Path) -> Result<u64> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let absolute = std::path::absolute(output).with_context(|| format!("the output folder {}", output.display()))?;
    let dir = absolute.ancestors().find(|p| p.is_dir()).ok_or_else(|| anyhow!("no folder of {} exists", output.display()))?;
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    // SAFETY: a NUL-terminated path; the other outputs may be null.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("free space of {}", dir.display()));
    }
    Ok(free)
}

/// The folder the codec's runtime (`dstorage.dll`, `dstoragecore.dll`) is
/// looked for in, as [`convert`] does with `given`, and whether both are
/// there.
pub fn runtime(given: Option<&Path>) -> (Option<PathBuf>, bool) {
    (codec::runtime_place(given), codec::runtime_dir(given).is_some())
}

/// [`space`], refused with both figures when under `needed`.
pub fn check_space(output: &Path, needed: u64) -> Result<u64> {
    let free = space(output)?;
    if free < needed {
        bail!(
            "not enough free space on the output's volume: {needed} bytes ({:.2} GB) needed, {free} bytes ({:.2} GB) free",
            needed as f64 / 1e9,
            free as f64 / 1e9
        );
    }
    Ok(free)
}

/// The bytes the ranges not yet done will take in the output: their
/// destination bytes (the worst case), times the measured ratio of GDeflate
/// to destination bytes where `stats.tsv` has one.
pub fn needed(scan: &Scan) -> u64 {
    let left: u64 = scan.files.iter().map(|f| f.decoded_bytes - f.done_bytes).sum();
    match scan.measured {
        Some(m) => (u128::from(left) * u128::from(m.written)).div_ceil(u128::from(m.destination)) as u64,
        None => left,
    }
}

/// What a conversion tells as it goes. Calls come from the thread that runs
/// [`convert`] (the writer), in the plan's order.
pub trait Progress {
    /// File `index` (from 0) of `of` (the files with known ranges) begins;
    /// `bytes` is its size.
    fn file_started(&self, index: usize, of: usize, relative_path: &Path, bytes: u64);
    /// How far into the current file the conversion is, in bytes of the
    /// file (the end of the range last handled; its size once done).
    fn file_progress(&self, done_bytes: u64);
    /// The current file is done (or stopped): what its store holds now, in
    /// destination bytes and GDeflate bytes, earlier runs included.
    fn file_done(&self, in_bytes: u64, out_bytes: u64);
    /// A line to show: a range refused by the CPU decode, the codec loaded.
    fn message(&self, text: &str);
    /// Asked before each file and each range: `true` stops after what is
    /// written; the stores stay resumable.
    fn cancelled(&self) -> bool;
    /// A range was converted in this run: its source and GDeflate bytes.
    fn range_done(&self, _source_bytes: u64, _written_bytes: u64) {}
}

/// What a conversion did in this run.
#[derive(Clone, Copy, Default, Debug)]
pub struct Totals {
    /// Files finished.
    pub files: u64,
    /// Ranges converted.
    pub ranges: u64,
    /// Source bytes read.
    pub read: u64,
    /// Bytes decoded.
    pub decoded: u64,
    /// GDeflate bytes written.
    pub written: u64,
    /// Ranges the CPU decode refused.
    pub refused: u64,
    /// Whether [`Progress::cancelled`] stopped it.
    pub cancelled: bool,
    /// Worker threads used.
    pub threads: usize,
    /// From the start to the end of the conversion.
    pub elapsed: Duration,
    /// The most ranges handed to workers and not yet written at one time
    /// (never more than [`window`] of `threads`).
    pub most_ahead: usize,
}

impl Totals {
    /// Source bytes read a second.
    pub fn read_per_second(&self) -> f64 {
        let seconds = self.elapsed.as_secs_f64();
        if seconds > 0.0 { self.read as f64 / seconds } else { 0.0 }
    }
}

/// How [`convert_with`] runs.
#[derive(Clone, Copy, Default, Debug)]
pub struct Options {
    /// Worker threads; 0 is the default of [`threads`].
    pub threads: usize,
}

/// The worker threads for `asked`: itself, else (0) the logical processors
/// less two; 1 to 16 either way.
pub fn threads(asked: usize) -> usize {
    let n = match asked {
        0 => std::thread::available_parallelism().map_or(1, |n| n.get()).saturating_sub(2),
        n => n,
    };
    n.clamp(1, 16)
}

/// Ranges the workers may run ahead of the writer, for `threads` workers:
/// two each, so one result can wait while its worker does the next.
pub fn window(threads: usize) -> usize {
    2 * threads
}

/// Converts what `scan` found from `input` into `output`, resuming each
/// store. The codec is loaded from `runtime` (else `DARNER_DSTORAGE_RUNTIME`,
/// else this program's folder) when there is a range to do. Files without
/// known ranges are left out. After each file its row in `stats.tsv` is
/// written. On the default number of threads ([`convert_with`]).
pub fn convert(scan: &Scan, input: &Path, output: &Path, runtime: Option<&Path>, progress: &dyn Progress) -> Result<Totals> {
    convert_with(scan, input, output, runtime, &Options::default(), progress)
}

/// [`convert`] as `options` say.
pub fn convert_with(
    scan: &Scan,
    input: &Path,
    output: &Path,
    runtime: Option<&Path>,
    options: &Options,
    progress: &dyn Progress,
) -> Result<Totals> {
    let started = Instant::now();
    let mut totals = Totals { threads: threads(options.threads), ..Totals::default() };
    let result = convert_files(scan, input, output, runtime, progress, &mut totals);
    totals.elapsed = started.elapsed();
    result.map(|()| totals)
}

fn convert_files(
    scan: &Scan,
    input: &Path,
    output: &Path,
    runtime: Option<&Path>,
    progress: &dyn Progress,
    totals: &mut Totals,
) -> Result<()> {
    let input = input.canonicalize().with_context(|| format!("the input folder {}", input.display()))?;
    std::fs::create_dir_all(output).with_context(|| format!("making {}", output.display()))?;
    let output = output.canonicalize()?;
    if output.starts_with(&input) || input.starts_with(&output) {
        bail!("the input and output folders must be apart: {} and {}", input.display(), output.display());
    }
    let files: Vec<&FileItem> = scan.files.iter().filter(|f| f.known).collect();
    let mut codecs: Option<codec::Runtime> = None;
    for (index, item) in files.iter().enumerate() {
        if progress.cancelled() {
            totals.cancelled = true;
            break;
        }
        let rel = &item.relative_path;
        progress.file_started(index, files.len(), rel, item.archive_bytes);
        let (header, archive) = Header::of(&input, rel)?;
        let dir = store::dir(&output, rel);
        let mut entries = store::kept(&dir, &header).unwrap_or_default();
        let done: BTreeSet<Range> = entries.iter().map(|e| e.range).collect();
        let left: Vec<(Range, u32)> = item.list.iter().copied().filter(|(r, _)| !done.contains(r)).collect();
        if !left.is_empty() {
            if codecs.is_none() {
                let dir = codec::runtime_dir(runtime).ok_or_else(|| {
                    anyhow!("no DirectStorage runtime (dstorage.dll and dstoragecore.dll): give its folder or DARNER_DSTORAGE_RUNTIME")
                })?;
                codecs = Some(codec::Runtime::load(&dir)?);
                progress.message(&format!("GDeflate codec loaded from {}; {} threads", dir.display(), totals.threads));
            }
            std::fs::create_dir_all(&dir).with_context(|| format!("making {}", dir.display()))?;
            let (streams, index_file, at) = store::open(&dir, &header, &entries)?;
            let mut writer = Writer { streams, index_file, at, entries: &mut entries };
            let job = Job { rel, archive: &archive, size: header.size, left: &left, runtime: codecs.unwrap() };
            write_ranges(&job, &mut writer, progress, totals)?;
        }
        let stat = store::Stat::of(&entries);
        if !entries.is_empty() {
            store::write_stat(&output, &header.path, stat)?;
        }
        if !totals.cancelled {
            progress.file_progress(item.archive_bytes);
            totals.files += 1;
        }
        progress.file_done(stat.destination, stat.written);
        if totals.cancelled {
            break;
        }
    }
    Ok(())
}

/// One archive's ranges to convert.
struct Job<'a> {
    rel: &'a Path,
    archive: &'a File,
    /// The archive's size.
    size: u64,
    /// The ranges not in the store yet, in the plan's order, each with the
    /// request's zlib intermediate bytes.
    left: &'a [(Range, u32)],
    runtime: codec::Runtime,
}

/// The store being appended to.
struct Writer<'a> {
    streams: File,
    index_file: File,
    /// The end of `streams.bin`.
    at: u64,
    entries: &'a mut Vec<store::Entry>,
}

/// What a worker made of one range.
enum Made {
    /// Its entry (`at` still to be set) and its stream.
    Stream(store::Entry, Vec<u8>),
    /// The CPU decode refused it: why.
    Refused(String),
}

/// The ranges of one archive between the workers and the writer.
struct Line {
    /// The next range to hand to a worker, by its place in `Job::left`.
    next: usize,
    /// Ranges the writer has taken; results waiting are from here on.
    taken: usize,
    waiting: BTreeMap<usize, Result<Made>>,
    /// No more ranges are handed out: the writer stopped or a worker failed.
    stop: bool,
    /// Workers not ended.
    running: usize,
    /// A worker's failure that belongs to no range (its codec).
    failed: Option<anyhow::Error>,
    /// The most of `next - taken` seen.
    most_ahead: usize,
}

struct Shared {
    line: Mutex<Line>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Line> {
        self.line.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&self, guard: MutexGuard<'a, Line>) -> MutexGuard<'a, Line> {
        self.changed.wait(guard).unwrap_or_else(PoisonError::into_inner)
    }

    fn stop(&self) {
        self.lock().stop = true;
        self.changed.notify_all();
    }
}

/// Stops the workers when the writer leaves, by any path.
struct StopOnDrop<'a>(&'a Shared);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// Counts a worker ended when it leaves, by any path (a panic included), so
/// the writer never waits for a worker that is gone.
struct Ended<'a>(&'a Shared);

impl Drop for Ended<'_> {
    fn drop(&mut self) {
        self.0.lock().running -= 1;
        self.0.changed.notify_all();
    }
}

/// Converts `job`'s ranges on worker threads and appends them to the store
/// on this thread, in order.
fn write_ranges(job: &Job, writer: &mut Writer, progress: &dyn Progress, totals: &mut Totals) -> Result<()> {
    let workers = totals.threads.min(job.left.len()).max(1);
    let window = window(totals.threads);
    let shared = Shared {
        line: Mutex::new(Line {
            next: 0,
            taken: 0,
            waiting: BTreeMap::new(),
            stop: false,
            running: workers,
            failed: None,
            most_ahead: 0,
        }),
        changed: Condvar::new(),
    };
    let result = std::thread::scope(|scope| {
        let _stop = StopOnDrop(&shared);
        for n in 0..workers {
            let shared = &shared;
            std::thread::Builder::new()
                .name(format!("darner-repack-{n}"))
                .spawn_scoped(scope, move || work(job, shared, window))
                .context("starting a worker thread")?;
        }
        take_results(job, writer, &shared, progress, totals)
    });
    totals.most_ahead = totals.most_ahead.max(shared.lock().most_ahead);
    result
}

/// The writer: each range's result in the plan's order, written and flushed.
fn take_results(job: &Job, writer: &mut Writer, shared: &Shared, progress: &dyn Progress, totals: &mut Totals) -> Result<()> {
    let rel = job.rel.display();
    for (i, (range, _)) in job.left.iter().enumerate() {
        if progress.cancelled() {
            totals.cancelled = true;
            return Ok(());
        }
        let made = {
            let mut line = shared.lock();
            loop {
                if let Some(made) = line.waiting.remove(&i) {
                    line.taken = i + 1;
                    break made;
                }
                if let Some(why) = line.failed.take() {
                    return Err(why);
                }
                if line.running == 0 {
                    bail!("{rel}: {range}: the workers ended before converting it");
                }
                line = shared.wait(line);
            }
        };
        // A worker waiting for room may go on.
        shared.changed.notify_all();
        let end = range.offset + u64::from(range.source);
        match made? {
            Made::Refused(why) => {
                progress.message(&format!("{rel}: {range}: the CPU decode refused it ({why}): skipped"));
                totals.refused += 1;
            }
            Made::Stream(mut entry, packed) => {
                entry.at = writer.at;
                writer.streams.write_all(&packed)?;
                writer.streams.flush()?;
                writer.index_file.write_all(entry.line().as_bytes())?;
                writer.index_file.flush()?;
                writer.at += packed.len() as u64;
                writer.entries.push(entry);
                totals.ranges += 1;
                totals.read += u64::from(range.source);
                totals.decoded += u64::from(entry.decoded);
                totals.written += packed.len() as u64;
                progress.range_done(u64::from(range.source), packed.len() as u64);
            }
        }
        progress.file_progress(end);
    }
    Ok(())
}

/// A worker: takes the next range while it is within `window` of the
/// writer, converts it and leaves the result for the writer.
fn work(job: &Job, shared: &Shared, window: usize) {
    let _ended = Ended(shared);
    let codec = match job.runtime.codec() {
        Ok(codec) => codec,
        Err(why) => {
            let mut line = shared.lock();
            line.failed.get_or_insert(why.context(format!("{}: a worker's codec", job.rel.display())));
            line.stop = true;
            drop(line);
            shared.changed.notify_all();
            return;
        }
    };
    let (mut source, mut back) = (Vec::new(), Vec::new());
    loop {
        let i = {
            let mut line = shared.lock();
            while !line.stop && line.next < job.left.len() && line.next >= line.taken + window {
                line = shared.wait(line);
            }
            if line.stop || line.next >= job.left.len() {
                return;
            }
            let i = line.next;
            line.next += 1;
            line.most_ahead = line.most_ahead.max(line.next - line.taken);
            i
        };
        let (range, intermediate) = job.left[i];
        let made = convert_range(job, &codec, range, intermediate, &mut source, &mut back);
        let mut line = shared.lock();
        if made.is_err() {
            // Ranges before it are handed out already and finish; none after.
            line.stop = true;
        }
        line.waiting.insert(i, made);
        drop(line);
        shared.changed.notify_all();
    }
}

/// One range read, decoded on the CPU, encoded and decoded back to check.
fn convert_range(
    job: &Job,
    codec: &codec::Gdeflate,
    range: Range,
    intermediate: u32,
    source: &mut Vec<u8>,
    back: &mut Vec<u8>,
) -> Result<Made> {
    let rel = job.rel.display();
    let end = range.offset + u64::from(range.source);
    if end > job.size {
        bail!("{rel}: {range} lies past the archive's end ({} bytes)", job.size);
    }
    source.resize(range.source as usize, 0);
    read_at(job.archive, source, range.offset).with_context(|| format!("{rel}: reading {range}"))?;
    let (decoded, between) = match codec::decode(&range, intermediate, source) {
        Ok(d) => d,
        Err(why) => return Ok(Made::Refused(why)),
    };
    let packed = codec.compress(&decoded).with_context(|| format!("{rel}: {range}"))?;
    back.resize(decoded.len(), 0);
    let n = codec.decompress(&packed, back).with_context(|| format!("{rel}: {range}"))?;
    if n != decoded.len() || *back != decoded {
        bail!("{rel}: {range}: the GDeflate stream does not decode to the CPU's bytes");
    }
    let entry = store::Entry {
        range,
        // The store keys the request's own intermediate bytes where zlib is used.
        intermediate: if intermediate != 0 && range.options & ZLIB != 0 { intermediate } else { between },
        decoded: decoded.len() as u32,
        at: 0,
        len: packed.len() as u32,
        sum: store::checksum(&decoded),
    };
    Ok(Made::Stream(entry, packed))
}

fn read_at(file: &File, mut out: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    while !out.is_empty() {
        let n = file.seek_read(out, offset)?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        out = &mut out[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
