//! `darner repack`: the game's compressed streaming ranges re-encoded as
//! GDeflate, for decoding on the card later. The input folder (the game's) is
//! only read; side stores are written into another folder.
//!
//! Which ranges exist is known only from what the game asked for: the tool
//! reads a streaming log (`DARNER_DSTORAGE_LOG`), its `F` lines (file object,
//! path as the game gave it) and `R` lines (queue, number, file object,
//! offset, source bytes, destination bytes, options in hex, four times,
//! result in hex). A request that succeeded (result `0`), read from a file and
//! decoded (zlib, BCPack or both; other option bits than the destination's
//! kind refuse it) becomes a range; each range once. A path from the log is
//! matched to the file under the input folder with the longest common tail
//! of folder names (case ignored).
//!
//! Per archive, in `<output>\<folder under input>\<archive file name>.gdeflate\`:
//! - `streams.bin`: the GDeflate streams, appended one after another.
//! - `index.tsv`: a header line `darner-gdeflate`, format version, the
//!   archive's size, its modification time (FILETIME, as Darner's
//!   decoded-result store keys a file), its path under the input folder; then
//!   one line per range, tab-separated: source offset, source bytes, zlib
//!   intermediate bytes (the inflated length with zlib before BCPack, else
//!   0), destination bytes, decoded bytes (what the CPU decode wrote; zlib
//!   alone may end short of the destination), options (hex, `ZLIB` and the
//!   BCPack bits only), offset and length in `streams.bin`, and the first 8
//!   bytes of the BLAKE3 of the decoded bytes (hex, little-endian `u64`).
//!   The fields are those of the decoded-result store's key (`dstorage/store.rs`
//!   `Key::of`), so that a request can be looked up by them.
//!
//! A line is written after its stream, both flushed per range. A store is
//! resumed: lines that parse and whose stream lies inside `streams.bin` are
//! kept (and their ranges skipped), the rest and any stream bytes past the
//! last kept line are cut off. A header that does not match the archive's
//! size and time starts that store over.
//!
//! Each stream is decoded back and compared with the CPU decode before it is
//! written: a mismatch stops the tool with the range named. A range the CPU
//! decoder refuses (damaged data) is skipped and counted, as the game's
//! request for it fails too.
//!
//! The GDeflate codec is Microsoft's DirectStorage runtime
//! (`DStorageCreateCompressionCodec`, `dstorage.dll` and `dstoragecore.dll`),
//! loaded from `--runtime`, else `DARNER_DSTORAGE_RUNTIME`, else the folder of
//! this program.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{FileExt, MetadataExt};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

/// The format of `index.tsv` and `streams.bin`.
const VERSION: u32 = 1;
const MAGIC: &str = "darner-gdeflate";
// Request options (`dstorage.rs`).
const ZLIB: u64 = 1;
const BCPACK: u64 = 0xf << 1;
const PAGE_DESTINATION: u64 = 1 << 21;
/// The most room tried for the zlib stage before BCPack.
const INTERMEDIATE_MAX: usize = 256 << 20;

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

/// One line of `index.tsv`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Entry {
    range: Range,
    intermediate: u32,
    decoded: u32,
    at: u64,
    len: u32,
    sum: u64,
}

impl Entry {
    fn line(&self) -> String {
        let r = &self.range;
        format!(
            "{}\t{}\t{}\t{}\t{}\t{:x}\t{}\t{}\t{:016x}\n",
            r.offset, r.source, self.intermediate, r.destination, self.decoded, r.options, self.at, self.len, self.sum
        )
    }

    fn parse(line: &str) -> Option<Entry> {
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

    fn end(&self) -> u64 {
        self.at + u64::from(self.len)
    }
}

/// The archive a store belongs to.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Header {
    size: u64,
    time: u64,
    path: String,
}

impl Header {
    fn line(&self) -> String {
        format!("{MAGIC}\t{VERSION}\t{}\t{}\t{}\n", self.size, self.time, self.path)
    }

    fn parse(line: &str) -> Option<Header> {
        let mut f = line.splitn(5, '\t');
        (f.next()? == MAGIC).then_some(())?;
        (f.next()?.parse::<u32>().ok()? == VERSION).then_some(())?;
        Some(Header {
            size: f.next()?.parse().ok()?,
            time: f.next()?.parse().ok()?,
            path: f.next()?.to_string(),
        })
    }
}

/// The checksum of decoded bytes kept in the index.
fn checksum(bytes: &[u8]) -> u64 {
    let hash = blake3::hash(bytes);
    u64::from_le_bytes(hash.as_bytes()[..8].try_into().unwrap())
}

/// The lines of a store's index that are whole, belong to `header` and name
/// bytes inside a `streams.bin` of `streams_len`; `None` when the header
/// differs (or there is none): the store starts over.
fn read_index(text: &str, header: &Header, streams_len: u64) -> Option<Vec<Entry>> {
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

/// The decoded ranges a streaming log names, by the path the game opened.
#[derive(Default, Debug)]
struct Trace {
    files: BTreeMap<String, BTreeSet<Range>>,
    /// Requests from memory, without decoding, with options not known, that
    /// failed, or from a file object no `F` line named.
    skipped: u64,
}

fn parse_trace(reader: impl BufRead) -> Result<Trace> {
    let mut names: HashMap<String, String> = HashMap::new();
    let mut trace = Trace::default();
    for (n, line) in reader.lines().enumerate() {
        let line = line.with_context(|| format!("reading line {} of the requests", n + 1))?;
        let f: Vec<&str> = line.split('\t').collect();
        match f.as_slice() {
            ["F", id, path] => {
                names.insert(id.to_string(), path.to_string());
            }
            ["R", _, _, file, offset, source, destination, options, _, _, _, _, result] => {
                let parsed = (|| {
                    Some((
                        offset.parse::<u64>().ok()?,
                        source.parse::<u32>().ok()?,
                        destination.parse::<u32>().ok()?,
                        u64::from_str_radix(options, 16).ok()?,
                    ))
                })();
                let Some((offset, source, destination, options)) = parsed else {
                    bail!("line {} of the requests is not a request line: {line}", n + 1);
                };
                let decoded = options & (ZLIB | BCPACK);
                let wanted = *result == "0"
                    && decoded != 0
                    && options & !(ZLIB | BCPACK | PAGE_DESTINATION) == 0;
                match names.get(*file).filter(|_| wanted) {
                    Some(path) => {
                        let range = Range { offset, source, destination, options: decoded };
                        trace.files.entry(path.clone()).or_default().insert(range);
                    }
                    None => trace.skipped += 1,
                }
            }
            _ => {}
        }
    }
    Ok(trace)
}

/// The folder names of a path, lower case.
fn parts(path: &Path) -> Vec<String> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_lowercase()),
            _ => None,
        })
        .collect()
}

/// The file under the input folder (as a path under it) that a path from the
/// log names: the same file name and the longest common tail of folders.
fn find_in(files: &[PathBuf], game_path: &str) -> Option<PathBuf> {
    let wanted = parts(Path::new(&game_path.replace('/', "\\")));
    let tail = |p: &PathBuf| {
        let have = parts(p);
        have.iter().rev().zip(wanted.iter().rev()).take_while(|(a, b)| a == b).count()
    };
    files.iter().map(|p| (tail(p), p)).filter(|(n, _)| *n > 0).max_by_key(|(n, _)| *n).map(|(_, p)| p.clone())
}

/// Free bytes on the volume of `dir`.
fn free_bytes(dir: &Path) -> Result<u64> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    // SAFETY: a NUL-terminated path; the other outputs may be null.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("free space of {}", dir.display()));
    }
    Ok(free)
}

/// Refuses when the volume of `dir` has less than `needed` bytes free.
fn check_room(dir: &Path, needed: u64) -> Result<u64> {
    let free = free_bytes(dir)?;
    if free < needed {
        bail!(
            "not enough free space on the output's volume: {needed} bytes ({:.2} GB) needed at worst, {free} bytes ({:.2} GB) free",
            needed as f64 / 1e9,
            free as f64 / 1e9
        );
    }
    Ok(free)
}

type CreateCodec = unsafe extern "system" fn(u8, u32, *const u8, *mut *mut c_void) -> i32;
type Compress = unsafe extern "system" fn(*mut c_void, *const u8, usize, i32, *mut u8, usize, *mut usize) -> i32;
type Decompress = unsafe extern "system" fn(*mut c_void, *const u8, usize, *mut u8, usize, *mut usize) -> i32;
type Bound = unsafe extern "system" fn(*mut c_void, usize) -> usize;
type Release = unsafe extern "system" fn(*mut c_void) -> u32;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const u8) -> *const c_void;
}

/// The folder of the DirectStorage runtime: `--runtime`, else
/// `DARNER_DSTORAGE_RUNTIME`, else this program's.
fn runtime_dir(given: Option<&Path>) -> Option<PathBuf> {
    given
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("DARNER_DSTORAGE_RUNTIME").map(PathBuf::from))
        .or_else(|| std::env::current_exe().ok()?.parent().map(Path::to_path_buf))
        .filter(|dir| dir.join("dstorage.dll").is_file() && dir.join("dstoragecore.dll").is_file())
}

/// An `IDStorageCompressionCodec` for GDeflate.
struct Gdeflate(*mut c_void);

impl Gdeflate {
    fn load(dir: &Path) -> Result<Gdeflate> {
        let dir = dir.canonicalize().with_context(|| format!("the runtime folder {}", dir.display()))?;
        let mut create = std::ptr::null();
        for name in ["dstoragecore.dll", "dstorage.dll"] {
            let wide: Vec<u16> = dir.join(name).as_os_str().encode_wide().chain([0]).collect();
            // SAFETY: an absolute path; its dependencies are looked for beside it
            // (LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS).
            // The module stays loaded for the process.
            let module = unsafe { LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), 0x1100) };
            if module.is_null() {
                return Err(std::io::Error::last_os_error()).with_context(|| format!("loading {}", dir.join(name).display()));
            }
            if name == "dstorage.dll" {
                // SAFETY: a loaded module and a NUL-terminated name.
                create = unsafe { GetProcAddress(module, c"DStorageCreateCompressionCodec".as_ptr().cast()) };
            }
        }
        if create.is_null() {
            bail!("dstorage.dll in {} has no DStorageCreateCompressionCodec", dir.display());
        }
        // SAFETY: the export's signature, from dstorage.h.
        let create = unsafe { std::mem::transmute::<*const c_void, CreateCodec>(create) };
        // IDStorageCompressionCodec, in GUID byte order.
        const IID: [u8; 16] = [
            0x21, 0x51, 0xef, 0x84, 0x43, 0x9b, 0x03, 0x4d, 0xb5, 0xc1, 0xcc, 0x34, 0x60, 0x6b, 0x26, 0x2d,
        ];
        let mut codec = std::ptr::null_mut();
        // SAFETY: format 1 is GDeflate, 0 threads the runtime's default; one
        // interface written to `codec`, owned from here.
        let hr = unsafe { create(1, 0, IID.as_ptr(), &mut codec) };
        if hr < 0 || codec.is_null() {
            bail!("DStorageCreateCompressionCodec failed: {:#010x}", hr as u32);
        }
        Ok(Gdeflate(codec))
    }

    /// Slot `n` of the codec's table: 3 `CompressBuffer`, 4
    /// `DecompressBuffer`, 5 `CompressBufferBound` (after IUnknown's three).
    fn slot(&self, n: usize) -> *const c_void {
        // SAFETY: a live COM object: its first word is its table.
        unsafe { *(*self.0.cast::<*const *const c_void>()).add(n) }
    }

    fn compress(&self, raw: &[u8]) -> Result<Vec<u8>> {
        // SAFETY: the table's slots as dstorage.h declares them.
        let (compress, bound) = unsafe {
            (
                std::mem::transmute::<*const c_void, Compress>(self.slot(3)),
                std::mem::transmute::<*const c_void, Bound>(self.slot(5)),
            )
        };
        // SAFETY: the codec is ours.
        let mut packed = vec![0u8; unsafe { bound(self.0, raw.len()) }];
        let mut n = 0;
        // SAFETY: disjoint input and output of the lengths given;
        // DSTORAGE_COMPRESSION_DEFAULT (0).
        let hr = unsafe { compress(self.0, raw.as_ptr(), raw.len(), 0, packed.as_mut_ptr(), packed.len(), &mut n) };
        if hr < 0 || n == 0 || n > packed.len() {
            bail!("GDeflate compression failed: {:#010x}, {n} bytes", hr as u32);
        }
        packed.truncate(n);
        Ok(packed)
    }

    /// Decodes `packed` into `out`, returning the bytes written.
    fn decompress(&self, packed: &[u8], out: &mut [u8]) -> Result<usize> {
        // SAFETY: the table's slot as dstorage.h declares it.
        let decompress = unsafe { std::mem::transmute::<*const c_void, Decompress>(self.slot(4)) };
        let mut n = 0;
        // SAFETY: disjoint input and output of the lengths given.
        let hr = unsafe { decompress(self.0, packed.as_ptr(), packed.len(), out.as_mut_ptr(), out.len(), &mut n) };
        if hr < 0 {
            bail!("GDeflate decompression failed: {:#010x}", hr as u32);
        }
        Ok(n)
    }
}

impl Drop for Gdeflate {
    fn drop(&mut self) {
        // SAFETY: IUnknown::Release of our only reference.
        unsafe { std::mem::transmute::<*const c_void, Release>(self.slot(2))(self.0) };
    }
}

/// A range decoded on the CPU as the game's request is: the decoded bytes and
/// the zlib intermediate length (0 without both stages).
fn decode(range: &Range, source: &[u8]) -> Result<(Vec<u8>, u32), String> {
    let mut out = vec![0u8; range.destination as usize];
    let both = range.options & ZLIB != 0 && range.options & BCPACK != 0;
    // The log does not carry the request's intermediate size: room enough is
    // tried, more each time the inflate does not fit.
    let mut room = (range.destination as usize).max(range.source as usize * 4).max(1 << 16);
    loop {
        match darner_hle::modules::dstorage::decode_on_cpu(range.options, room, source, &mut out) {
            Ok((n, between)) => {
                out.truncate(n);
                return Ok((out, between as u32));
            }
            Err(why) if both && why == "zlib" && room < INTERMEDIATE_MAX => room *= 4,
            Err(why) => return Err(why),
        }
    }
}

/// Totals for the run.
#[derive(Default)]
struct Totals {
    ranges: u64,
    read: u64,
    decoded: u64,
    written: u64,
    refused: u64,
}

pub(crate) fn run(input: &Path, output: &Path, requests: &Path, limit_gb: Option<f64>, runtime: Option<&Path>) -> Result<()> {
    let input = input.canonicalize().with_context(|| format!("the input folder {}", input.display()))?;
    std::fs::create_dir_all(output).with_context(|| format!("making {}", output.display()))?;
    let output = output.canonicalize()?;
    if output.starts_with(&input) || input.starts_with(&output) {
        bail!("the input and output folders must be apart: {} and {}", input.display(), output.display());
    }
    let limit = limit_gb.map(|gb| (gb * 1e9) as u64).unwrap_or(u64::MAX);
    let trace = parse_trace(BufReader::new(
        File::open(requests).with_context(|| format!("opening {}", requests.display()))?,
    ))?;
    println!(
        "requests: {} decoded ranges in {} files ({} requests skipped: from memory, not decoded, failed or no file)",
        trace.files.values().map(BTreeSet::len).sum::<usize>(),
        trace.files.len(),
        trace.skipped
    );
    let files: Vec<PathBuf> = walkdir::WalkDir::new(&input)
        .into_iter()
        .filter_map(std::result::Result::ok)
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.path().strip_prefix(&input).ok().map(Path::to_path_buf))
        .collect();
    // Archive under the input folder -> its ranges.
    let mut archives: BTreeMap<PathBuf, BTreeSet<Range>> = BTreeMap::new();
    for (game_path, ranges) in &trace.files {
        match find_in(&files, game_path) {
            Some(rel) => archives.entry(rel).or_default().extend(ranges),
            None => println!("not in the input folder, skipped: {game_path} ({} ranges)", ranges.len()),
        }
    }

    // Each store's kept lines, and the worst case of what is left.
    let mut plans = Vec::new();
    let mut needed = 0u64;
    for (rel, ranges) in archives {
        let archive = File::open(input.join(&rel)).with_context(|| format!("opening {}", rel.display()))?;
        let meta = archive.metadata()?;
        let header = Header { size: meta.file_size(), time: meta.last_write_time(), path: rel.to_string_lossy().into_owned() };
        let name = rel.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let dir = output.join(rel.parent().unwrap_or(Path::new(""))).join(format!("{name}.gdeflate"));
        let streams_len = std::fs::metadata(dir.join("streams.bin")).map_or(0, |m| m.len());
        let kept = std::fs::read_to_string(dir.join("index.tsv"))
            .ok()
            .and_then(|text| read_index(&text, &header, streams_len));
        let done: BTreeSet<Range> = kept.iter().flatten().map(|e| e.range).collect();
        let left: Vec<Range> = ranges.into_iter().filter(|r| !done.contains(r)).collect();
        needed += left.iter().map(|r| u64::from(r.destination)).sum::<u64>();
        plans.push((rel, archive, header, dir, kept, left));
    }
    let needed = needed.min(limit);
    let free = check_room(&output, needed)?;
    println!(
        "free space: {:.2} GB on the output's volume, {:.2} GB needed at worst",
        free as f64 / 1e9,
        needed as f64 / 1e9
    );
    if plans.iter().all(|p| p.5.is_empty()) {
        println!("nothing to do");
        return Ok(());
    }
    let dir = runtime_dir(runtime).ok_or_else(|| {
        anyhow!("no DirectStorage runtime (dstorage.dll and dstoragecore.dll): give --runtime <folder> or DARNER_DSTORAGE_RUNTIME")
    })?;
    let codec = Gdeflate::load(&dir)?;

    let mut totals = Totals::default();
    for (rel, archive, header, dir, kept, left) in plans {
        let earlier = kept.as_ref().map_or(0, Vec::len);
        println!("{}: {} ranges to do, {earlier} done earlier", rel.display(), left.len());
        if left.is_empty() {
            continue;
        }
        if totals.written >= limit {
            println!("limit reached: stopping");
            break;
        }
        std::fs::create_dir_all(&dir).with_context(|| format!("making {}", dir.display()))?;
        let (mut streams, mut index, mut at) = open_store(&dir, &header, kept)?;
        let started = std::time::Instant::now();
        let mut shown = started;
        let mut source = Vec::new();
        let mut back = Vec::new();
        for (i, range) in left.iter().enumerate() {
            if totals.written >= limit {
                println!("limit reached: stopping");
                break;
            }
            if range.offset + u64::from(range.source) > header.size {
                bail!("{}: {range} lies past the archive's end ({} bytes)", rel.display(), header.size);
            }
            source.resize(range.source as usize, 0);
            read_at(&archive, &mut source, range.offset).with_context(|| format!("{}: reading {range}", rel.display()))?;
            let (decoded, intermediate) = match decode(range, &source) {
                Ok(d) => d,
                Err(why) => {
                    println!("{}: {range}: the CPU decode refused it ({why}): skipped", rel.display());
                    totals.refused += 1;
                    continue;
                }
            };
            let packed = codec.compress(&decoded).with_context(|| format!("{}: {range}", rel.display()))?;
            back.resize(decoded.len(), 0);
            let n = codec.decompress(&packed, &mut back).with_context(|| format!("{}: {range}", rel.display()))?;
            if n != decoded.len() || back != decoded {
                bail!("{}: {range}: the GDeflate stream does not decode to the CPU's bytes", rel.display());
            }
            let entry = Entry {
                range: *range,
                intermediate,
                decoded: decoded.len() as u32,
                at,
                len: packed.len() as u32,
                sum: checksum(&decoded),
            };
            streams.write_all(&packed)?;
            streams.flush()?;
            index.write_all(entry.line().as_bytes())?;
            index.flush()?;
            at += packed.len() as u64;
            totals.ranges += 1;
            totals.read += u64::from(range.source);
            totals.decoded += decoded.len() as u64;
            totals.written += packed.len() as u64;
            if shown.elapsed().as_secs() >= 5 {
                shown = std::time::Instant::now();
                println!("{}: {}/{} ranges", rel.display(), i + 1, left.len());
            }
        }
        println!("{}: done in {:.1} s", rel.display(), started.elapsed().as_secs_f64());
    }
    println!(
        "repacked {} ranges: {:.1} MB read, {:.1} MB decoded, {:.1} MB of GDeflate written; {} refused by the CPU decode",
        totals.ranges,
        totals.read as f64 / 1e6,
        totals.decoded as f64 / 1e6,
        totals.written as f64 / 1e6,
        totals.refused
    );
    Ok(())
}

/// A store's files opened for appending: the index written again with its kept
/// lines (or only its header), `streams.bin` cut after the last kept stream.
/// Returns them and where the next stream goes.
fn open_store(dir: &Path, header: &Header, kept: Option<Vec<Entry>>) -> Result<(File, File, u64)> {
    let kept = kept.unwrap_or_default();
    let end = kept.iter().map(Entry::end).max().unwrap_or(0);
    let streams_path = dir.join("streams.bin");
    let streams = OpenOptions::new().create(true).truncate(false).write(true).open(&streams_path)?;
    streams.set_len(end)?;
    drop(streams);
    let mut text = header.line();
    for e in &kept {
        text.push_str(&e.line());
    }
    let index_path = dir.join("index.tsv");
    std::fs::write(&index_path, text).with_context(|| format!("writing {}", index_path.display()))?;
    let streams = OpenOptions::new().append(true).open(&streams_path)?;
    let index = OpenOptions::new().append(true).open(&index_path)?;
    Ok((streams, index, end))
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
mod tests {
    use super::*;

    fn entry(offset: u64, at: u64, len: u32) -> Entry {
        Entry {
            range: Range { offset, source: 100, destination: 4096, options: ZLIB | (7 << 1) },
            intermediate: 300,
            decoded: 4096,
            at,
            len,
            sum: 0x0123_4567_89ab_cdef,
        }
    }

    #[test]
    fn index_round_trips_and_drops_torn_lines() {
        let header = Header { size: 1 << 30, time: 133_000_000_000_000_000, path: "a\\b.pack".into() };
        assert_eq!(Header::parse(header.line().trim_end()), Some(header.clone()));
        let entries = [entry(0, 0, 50), entry(4096, 50, 70)];
        let mut text = header.line();
        for e in &entries {
            assert_eq!(Entry::parse(e.line().trim_end()), Some(*e));
            text.push_str(&e.line());
        }
        assert_eq!(read_index(&text, &header, 120).unwrap(), entries);
        // A stream not wholly in `streams.bin` and its line are dropped.
        assert_eq!(read_index(&text, &header, 119).unwrap(), entries[..1]);
        // A line without its end is torn.
        let torn = format!("{text}8192\t1\t2");
        assert_eq!(read_index(&torn, &header, 120).unwrap(), entries);
        // Another archive's size or time starts the store over.
        let other = Header { size: header.size + 1, ..header.clone() };
        assert_eq!(read_index(&text, &other, 120), None);
    }

    #[test]
    fn trace_gives_unique_decoded_ranges_by_file() {
        let log = "\
F\t1000\tX:\\game\\data\\one.pack
F\t2000\tX:\\game\\data\\two.pack
R\t0\t1\t1000\t4096\t100\t8192\t1\t1\t2\t3\t4\t0
R\t1\t2\t1000\t4096\t100\t8192\t1\t1\t2\t3\t4\t0
R\t0\t3\t1000\t0\t50\t65536\t20000f\t1\t2\t3\t4\t0
R\t0\t4\t2000\t12\t40\t40\t0\t1\t2\t3\t4\t0
R\t0\t5\t2000\t12\t40\t40\t400001\t1\t2\t3\t4\t0
R\t0\t6\t2000\t12\t40\t80\t1\t1\t2\t3\t4\t80070057
R\t0\t7\t3000\t12\t40\t80\t1\t1\t2\t3\t4\t0
M\t5\tcosts
";
        let trace = parse_trace(log.as_bytes()).unwrap();
        assert_eq!(trace.skipped, 4);
        let one: Vec<Range> = trace.files["X:\\game\\data\\one.pack"].iter().copied().collect();
        assert_eq!(
            one,
            [
                Range { offset: 0, source: 50, destination: 65536, options: 0xf },
                Range { offset: 4096, source: 100, destination: 8192, options: ZLIB },
            ]
        );
        assert!(!trace.files.contains_key("X:\\game\\data\\two.pack"));
        assert!(parse_trace("R\t0\t1\t1000\tnot\t1\t1\t1\t1\t2\t3\t4\t0\n".as_bytes()).is_err());
    }

    #[test]
    fn log_paths_find_the_input_file_with_the_longest_tail() {
        let files = [PathBuf::from("a\\data\\x.pack"), PathBuf::from("b\\data2\\x.pack"), PathBuf::from("y.pack")];
        assert_eq!(find_in(&files, "Q:\\Game\\B\\Data2\\X.PACK"), Some(files[1].clone()));
        assert_eq!(find_in(&files, "Q:/game/a/data/x.pack"), Some(files[0].clone()));
        assert_eq!(find_in(&files, "Q:\\other\\z.pack"), None);
    }

    #[test]
    fn too_little_free_space_is_refused_with_both_figures() {
        let dir = tempfile::tempdir().unwrap();
        let free = check_room(dir.path(), 0).unwrap();
        let error = check_room(dir.path(), u64::MAX).unwrap_err().to_string();
        assert!(error.contains(&u64::MAX.to_string()), "{error}");
        assert!(error.contains("free"), "{error}");
        assert!(free > 0);
    }

    /// Needs the DirectStorage runtime (`DARNER_DSTORAGE_RUNTIME` or beside
    /// the test program); passes without testing anything where it is absent.
    #[test]
    fn gdeflate_round_trips_generated_bytes() {
        let Some(dir) = runtime_dir(None) else {
            eprintln!("skipped: no DirectStorage runtime");
            return;
        };
        let codec = Gdeflate::load(&dir).unwrap();
        let raw: Vec<u8> = (0..1_000_003u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 27) as u8 ^ (i / 4096) as u8).collect();
        let packed = codec.compress(&raw).unwrap();
        assert!(packed.len() < raw.len());
        let mut back = vec![0u8; raw.len()];
        assert_eq!(codec.decompress(&packed, &mut back).unwrap(), raw.len());
        assert_eq!(back, raw);
    }
}
