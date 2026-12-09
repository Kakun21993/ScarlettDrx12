//! The decoded-result store (`DARNER_DSTORAGE_CACHE=1`, off by default):
//! the bytes a BCPack request (with or without zlib before it) from a file
//! decoded to, kept across runs, so that the same request again is a read
//! of the store and a copy, with no inflate and no BCPack decode. Ported
//! from the port source's `dstorage/store.rs`.
//!
//! An entry is keyed by what decides its bytes: the file as the title
//! opened it (its path, size and modification time), the source offset and
//! size, the size between the zlib and BCPack stages (with zlib), the
//! options' decoding bits and the destination size. A request from a
//! memory source is never served, and a decode that failed is never
//! stored.
//!
//! Two files in `dstorage` of the cache: `data.bin`, records appended one
//! after another (magic, path length, key, path, decoded bytes), and
//! `index.bin`, one fixed record per entry (key, where its data record
//! starts, its lengths, the decoded bytes' CRC-32, the record's own CRC-32),
//! written after the data record. Both start with the store's identity: a
//! magic and the BLAKE3 of the store's format and the BCPack decoder's
//! sources and tables; another identity (or a file too short to hold one)
//! empties both. At the start the index is read whole: a record whose CRC
//! fails or that points past the end of the data is dropped (and the index
//! written again without it), a torn record at the end and data no record
//! names (a run killed while writing) are cut off. A hit reads the record
//! and checks its magic, key, path, length and the decoded bytes' CRC
//! before it is served; one that fails is dropped from the index and the
//! request decoded as without the store. Nothing unchecked is served.
//!
//! Entries are written by one thread from a queue of at most 128 MiB of
//! decoded bytes; a result that does not fit is not stored (counted). The
//! store stops taking entries at `DARNER_DSTORAGE_CACHE_GB` of data (32 by
//! default) or when the disk has less than 4 GiB free.

use std::collections::VecDeque;
use darner_core::FastHashMap as HashMap;
use std::fs::OpenOptions;
use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, OnceLock, RwLock};

use super::{BCPACK, MEMORY_SOURCE, Request, ZLIB};

/// `DARNER_DSTORAGE_CACHE=1`: keep decoded BCPack results across runs.
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("DARNER_DSTORAGE_CACHE").is_ok_and(|v| v.trim() == "1"))
}

/// `DARNER_DSTORAGE_CACHE_CHECK=1` (with the store on): a hit is decoded as
/// well and the two compared (slow; for checking the store).
pub(crate) fn check() -> bool {
    static CHECK: OnceLock<bool> = OnceLock::new();
    *CHECK.get_or_init(|| std::env::var("DARNER_DSTORAGE_CACHE_CHECK").is_ok_and(|v| v.trim() == "1"))
}

const MAGIC: &[u8; 16] = b"darner dstorage\0";
/// The layout of the two files and what a key means.
const FORMAT: u32 = 1;
/// Magic and identity.
const HEADER: u64 = 48;
const KEY: usize = 48;
/// Key, data offset, path length, decoded length, decoded CRC, own CRC.
const INDEX_RECORD: usize = KEY + 8 + 4 + 4 + 4 + 4;
const RECORD_MAGIC: u32 = u32::from_le_bytes(*b"DDSR");
/// Magic, path length, key.
const RECORD_HEAD: usize = 4 + 4 + KEY;
/// Decoded bytes waiting for the writer.
const QUEUE_BYTES: u64 = 128 << 20;
const DEFAULT_CAP_GB: u64 = 32;
/// The writer stops when the disk has less than this free.
const FREE_RESERVE: u64 = 4 << 30;
/// Free space is looked at again after this much is written.
const FREE_CHECK_EVERY: u64 = 256 << 20;
/// A line of counts at most this often (seconds), when there are any.
const REPORT_EVERY: u64 = 30;
/// Largest thread-local read scratch buffer kept between hits (the port source I/O).
const SCRATCH_RETAIN_CAP: usize = 8 << 20;
/// Payloads up to this size are written with their record head in one
/// write (the port source I/O).
const WRITE_MERGE_MAX: usize = 16 << 10;

/// `DARNER_PORTED_STORE_IO=1`: the port source's store I/O. The writer reuses one buffer
/// and writes a small payload together with its record head in one write;
/// a hit reads into a per-thread scratch buffer that is kept between hits
/// (up to 8 MiB) instead of a new one. The bytes on disk and served are the
/// same either way.
fn ported_io() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("DARNER_PORTED_STORE_IO").is_ok_and(|v| v.trim() == "1"))
}

const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_WRITE: u32 = 2;

/// Not opened yet, being read, serving, or failed to open (nothing served
/// or stored).
const LOADING: u8 = 1;
const READY: u8 = 2;
const FAILED: u8 = 3;
/// The writer has stopped and let the files go (tests' later run).
#[cfg(test)]
const CLOSED: u8 = 4;

#[derive(Default)]
struct Counts {
    hits: AtomicU64,
    hit_bytes: AtomicU64,
    misses: AtomicU64,
    bad: AtomicU64,
    memory: AtomicU64,
    unready: AtomicU64,
    unknown_file: AtomicU64,
    stored: AtomicU64,
    stored_bytes: AtomicU64,
    duplicates: AtomicU64,
    dropped: AtomicU64,
    over_cap: AtomicU64,
    checked: AtomicU64,
    different: AtomicU64,
}

pub(crate) struct Store {
    dir: PathBuf,
    data: PathBuf,
    cap: u64,
    state: AtomicU8,
    /// Cleared when a write fails: nothing more is stored.
    writing: AtomicBool,
    /// Set at the cap or when the disk is short: nothing more is stored.
    full: AtomicBool,
    /// Decoded bytes queued for the writer.
    pending: AtomicU64,
    /// Asks the writer to stop and let the files go (tests).
    closing: AtomicBool,
    entries: AtomicU64,
    data_end: AtomicU64,
    counts: Counts,
    /// By the hash of the key: where the entry's data record is.
    index: RwLock<HashMap<u64, Loc>>,
    queue: Mutex<VecDeque<Entry>>,
    wake: Condvar,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Loc {
    offset: u64,
    path_len: u32,
    len: u32,
    crc: u32,
}

impl Loc {
    fn record_len(&self) -> u64 {
        RECORD_HEAD as u64 + u64::from(self.path_len) + u64::from(self.len)
    }
}

struct Entry {
    key: Key,
    path: Box<str>,
    bytes: Kept,
}

static STORE: OnceLock<&'static Store> = OnceLock::new();

/// The cap from `DARNER_DSTORAGE_CACHE_GB` (32 GB unless set).
fn cap_from_env() -> u64 {
    parse_cap_bytes(std::env::var("DARNER_DSTORAGE_CACHE_GB").ok().as_deref())
}

/// The cap in bytes from a `DARNER_DSTORAGE_CACHE_GB` value (from the port source).
fn parse_cap_bytes(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_CAP_GB)
        .saturating_mul(1 << 30)
}

/// Keeps decoded results in `dir` (a folder of the cache) across runs. The
/// store is read on a thread of its own; until it is, nothing is served.
pub(crate) fn open(dir: PathBuf) {
    if STORE.get().is_some() {
        return;
    }
    let store = Store::open(dir, cap_from_env());
    let _ = STORE.set(store);
}

/// The store of this run, if `open` was called.
pub(crate) fn global() -> Option<&'static Store> {
    STORE.get().copied()
}

/// The store's line of the diagnostics report (the port source's `stats`, every five
/// seconds): its counts since the last line, which the writer's own
/// 30-second line then does not repeat.
#[cfg(feature = "diagnostics")]
pub(crate) fn report() {
    if let Some(store) = global() {
        store.report();
    }
}

impl Store {
    /// A store over `dir`, being read by its own thread, which then writes.
    pub(crate) fn open(dir: PathBuf, cap: u64) -> &'static Store {
        let store: &'static Store = Box::leak(Box::new(Store {
            data: dir.join("data.bin"),
            dir,
            cap,
            state: AtomicU8::new(LOADING),
            writing: AtomicBool::new(true),
            full: AtomicBool::new(false),
            pending: AtomicU64::new(0),
            closing: AtomicBool::new(false),
            entries: AtomicU64::new(0),
            data_end: AtomicU64::new(0),
            counts: Counts::default(),
            index: RwLock::new(HashMap::default()),
            queue: Mutex::new(VecDeque::new()),
            wake: Condvar::new(),
        }));
        let started = std::thread::Builder::new()
            .name("dstorage store".into())
            .spawn(move || match store.load() {
                Ok(files) => {
                    store.state.store(READY, Relaxed);
                    store.write(files);
                }
                Err(error) => {
                    store.state.store(FAILED, Relaxed);
                    tracing::warn!(
                        dir = %store.dir.display(),
                        %error,
                        "dstorage cache: cannot be opened; nothing is stored or served (is another game running?)"
                    );
                }
            });
        if started.is_err() {
            store.state.store(FAILED, Relaxed);
        }
        store
    }
}

/// The store's identity: its format and the decoder (its sources and
/// tables), which fix an entry's bytes. A change to what a key means or
/// to the stages before the decoder raises [`FORMAT`].
fn identity() -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(&FORMAT.to_le_bytes());
    for part in darner_formats::bcpack::IDENTITY {
        hash.update(&(part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    // From the port source: the old-BC7 A/B switch changes what the decoder writes for
    // BC7, so a store made with it on is another store. Hashed only when on,
    // so that a store made with it off keeps its identity.
    if darner_formats::bcpack::old_bc7_reading() {
        hash.update(b"old bc7 reading");
    }
    *hash.finalize().as_bytes()
}

fn header() -> [u8; HEADER as usize] {
    let mut header = [0u8; HEADER as usize];
    header[..16].copy_from_slice(MAGIC);
    header[16..].copy_from_slice(&identity());
    header
}

/// The open data and index files and where each ends.
struct Files {
    data: std::fs::File,
    index: std::fs::File,
    data_end: u64,
    index_end: u64,
}

fn read_all_at(file: &std::fs::File, mut out: &mut [u8], mut at: u64) -> std::io::Result<()> {
    while !out.is_empty() {
        match file.seek_read(out, at)? {
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            n => {
                out = &mut out[n..];
                at += n as u64;
            }
        }
    }
    Ok(())
}

fn write_all_at(file: &std::fs::File, mut bytes: &[u8], mut at: u64) -> std::io::Result<()> {
    while !bytes.is_empty() {
        match file.seek_write(bytes, at)? {
            0 => return Err(std::io::ErrorKind::WriteZero.into()),
            n => {
                bytes = &bytes[n..];
                at += n as u64;
            }
        }
    }
    Ok(())
}

fn crc32(bytes: &[u8]) -> u32 {
    zlib_rs::crc32::crc32(0, bytes)
}

/// Writes an entry's data record at `loc.offset` the ported way
/// (`DARNER_PORTED_STORE_IO=1`): the head built in `write_buf` (reused across
/// entries), with the payload in the same write when it is at most
/// [`WRITE_MERGE_MAX`] bytes. A buffer grown past [`SCRATCH_RETAIN_CAP`] is
/// let go afterwards.
fn write_record_merged(
    files: &Files,
    entry: &Entry,
    bytes: &[u8],
    loc: &Loc,
    write_buf: &mut Vec<u8>,
) -> std::io::Result<()> {
    let head_len = RECORD_HEAD + entry.path.len();
    let merge = bytes.len() <= WRITE_MERGE_MAX;
    write_buf.clear();
    write_buf.reserve(if merge { head_len + bytes.len() } else { head_len });
    write_buf.extend_from_slice(&RECORD_MAGIC.to_le_bytes());
    write_buf.extend_from_slice(&loc.path_len.to_le_bytes());
    write_buf.extend_from_slice(&entry.key.0);
    write_buf.extend_from_slice(entry.path.as_bytes());
    if merge {
        write_buf.extend_from_slice(bytes);
    }
    let written = write_all_at(&files.data, write_buf, loc.offset).and_then(|()| {
        if merge { Ok(()) } else { write_all_at(&files.data, bytes, loc.offset + head_len as u64) }
    });
    if write_buf.capacity() > SCRATCH_RETAIN_CAP {
        *write_buf = Vec::new();
    }
    written
}

/// Free bytes on the disk of `dir` for this user (`None`: unknown).
fn free_bytes(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    // SAFETY: a NUL-terminated path and an out value; the rest may be null.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) };
    (ok != 0).then_some(free)
}

/// One index record's bytes.
fn index_record(key: &Key, loc: &Loc) -> [u8; INDEX_RECORD] {
    let mut record = [0u8; INDEX_RECORD];
    record[..KEY].copy_from_slice(&key.0);
    record[KEY..KEY + 8].copy_from_slice(&loc.offset.to_le_bytes());
    for (i, word) in [loc.path_len, loc.len, loc.crc].iter().enumerate() {
        record[KEY + 8 + i * 4..KEY + 12 + i * 4].copy_from_slice(&word.to_le_bytes());
    }
    let own = crc32(&record[..INDEX_RECORD - 4]);
    record[INDEX_RECORD - 4..].copy_from_slice(&own.to_le_bytes());
    record
}

/// An index record read back, if its own CRC holds.
fn parse_index_record(record: &[u8]) -> Option<(Key, Loc)> {
    let word = |at: usize| u32::from_le_bytes(record[at..at + 4].try_into().unwrap_or_default());
    if record.len() != INDEX_RECORD || crc32(&record[..INDEX_RECORD - 4]) != word(INDEX_RECORD - 4) {
        return None;
    }
    let loc = Loc {
        offset: u64::from_le_bytes(record[KEY..KEY + 8].try_into().unwrap_or_default()),
        path_len: word(KEY + 8),
        len: word(KEY + 12),
        crc: word(KEY + 16),
    };
    Some((Key(record[..KEY].try_into().ok()?), loc))
}

impl Store {
    /// Opens the two files (emptied if another identity made them) and reads
    /// the index.
    fn load(&self) -> std::io::Result<Files> {
        let dir = &self.dir;
        std::fs::create_dir_all(dir)?;
        let open = |name: &str| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                // A second process does not write the same store.
                .share_mode(FILE_SHARE_READ)
                .open(dir.join(name))
        };
        let (data, index) = (open("data.bin")?, open("index.bin")?);
        let header = header();
        let ours = |file: &std::fs::File| {
            let mut found = [0u8; HEADER as usize];
            read_all_at(file, &mut found, 0).is_ok() && found == header
        };
        if !(ours(&data) && ours(&index)) {
            let had = data.metadata()?.len();
            data.set_len(0)?;
            index.set_len(0)?;
            write_all_at(&data, &header, 0)?;
            write_all_at(&index, &header, 0)?;
            self.data_end.store(HEADER, Relaxed);
            tracing::info!(
                dir = %dir.display(),
                emptied_mb = had >> 20,
                cap_gb = self.cap >> 30,
                "dstorage cache: new (another decoder or format, damaged, or none before)"
            );
            return Ok(Files {
                data,
                index,
                data_end: HEADER,
                index_end: HEADER,
            });
        }
        let data_len = data.metadata()?.len();
        let index_len = index.metadata()?.len();
        let whole = (index_len.saturating_sub(HEADER)) as usize / INDEX_RECORD;
        let mut records = vec![0u8; whole * INDEX_RECORD];
        read_all_at(&index, &mut records, HEADER)?;
        let mut map = HashMap::with_capacity_and_hasher(whole, Default::default());
        let mut good = Vec::with_capacity(records.len());
        let (mut data_end, mut bad) = (HEADER, 0u64);
        for record in records.chunks_exact(INDEX_RECORD) {
            let Some((key, loc)) = parse_index_record(record) else {
                bad += 1;
                continue;
            };
            if loc.offset < HEADER || loc.offset.saturating_add(loc.record_len()) > data_len {
                bad += 1;
                continue;
            }
            // A later record of a key (one stored again after a bad read) wins.
            map.insert(key.hash(), loc);
            good.extend_from_slice(record);
            data_end = data_end.max(loc.offset + loc.record_len());
        }
        let torn = index_len - HEADER - (whole * INDEX_RECORD) as u64;
        let index_end = HEADER + good.len() as u64;
        if bad > 0 {
            // Written again with the good records only, so that a dropped
            // record cannot name data written after it later.
            write_all_at(&index, &good, HEADER)?;
        }
        if index_len > index_end {
            index.set_len(index_end)?;
        }
        if data_len > data_end {
            data.set_len(data_end)?;
        }
        self.entries.store(map.len() as u64, Relaxed);
        self.data_end.store(data_end, Relaxed);
        tracing::info!(
            dir = %dir.display(),
            entries = map.len(),
            mb = data_end >> 20,
            cap_gb = self.cap >> 30,
            bad_records = bad,
            torn_index_bytes = torn,
            unindexed_data_bytes = data_len - data_end,
            "dstorage cache: read"
        );
        *self.index.write().unwrap_or_else(|e| e.into_inner()) = map;
        Ok(Files {
            data,
            index,
            data_end,
            index_end,
        })
    }

    /// The writer: appends each queued entry not already stored, data record
    /// first, then its index record, then makes it visible.
    fn write(&self, mut files: Files) {
        let mut since_free_check = FREE_CHECK_EVERY;
        let mut reported = std::time::Instant::now();
        // Reused for every record with `DARNER_PORTED_STORE_IO=1`.
        let mut write_buf = Vec::new();
        loop {
            let entry = {
                let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(entry) = queue.pop_front() {
                        break Some(entry);
                    }
                    if self.closing.load(Relaxed) {
                        #[cfg(test)]
                        self.state.store(CLOSED, Relaxed);
                        return;
                    }
                    if reported.elapsed().as_secs() >= REPORT_EVERY {
                        break None;
                    }
                    let wait = std::time::Duration::from_secs(REPORT_EVERY);
                    queue = self.wake.wait_timeout(queue, wait).unwrap_or_else(|e| e.into_inner()).0;
                }
            };
            if reported.elapsed().as_secs() >= REPORT_EVERY {
                self.report();
                reported = std::time::Instant::now();
            }
            let Some(entry) = entry else { continue };
            if !self.writing.load(Relaxed) || self.full.load(Relaxed) {
                continue;
            }
            let hash = entry.key.hash();
            if self.index.read().unwrap_or_else(|e| e.into_inner()).contains_key(&hash) {
                self.counts.duplicates.fetch_add(1, Relaxed);
                continue;
            }
            let bytes = &entry.bytes.0;
            // From the port source: a path or result too long for the record's u32
            // lengths is not stored.
            let (Ok(path_len), Ok(len)) = (u32::try_from(entry.path.len()), u32::try_from(bytes.len())) else {
                self.counts.dropped.fetch_add(1, Relaxed);
                continue;
            };
            let loc = Loc {
                offset: files.data_end,
                path_len,
                len,
                crc: crc32(bytes),
            };
            if since_free_check >= FREE_CHECK_EVERY {
                since_free_check = 0;
                if let Some(free) = free_bytes(&self.dir)
                    && free < FREE_RESERVE + loc.record_len()
                {
                    self.full.store(true, Relaxed);
                    tracing::info!(
                        free_mb = free >> 20,
                        "dstorage cache: the disk is nearly full; nothing more is stored in this run"
                    );
                    self.counts.over_cap.fetch_add(1, Relaxed);
                    continue;
                }
            }
            if files.data_end + loc.record_len() > self.cap {
                if !self.full.swap(true, Relaxed) {
                    tracing::info!(
                        cap_gb = self.cap >> 30,
                        "dstorage cache: full (DARNER_DSTORAGE_CACHE_GB); nothing more is stored"
                    );
                }
                self.counts.over_cap.fetch_add(1, Relaxed);
                continue;
            }
            let record = index_record(&entry.key, &loc);
            let written = (if ported_io() {
                write_record_merged(&files, &entry, bytes, &loc, &mut write_buf)
            } else {
                let mut head = Vec::with_capacity(RECORD_HEAD + entry.path.len());
                head.extend_from_slice(&RECORD_MAGIC.to_le_bytes());
                head.extend_from_slice(&loc.path_len.to_le_bytes());
                head.extend_from_slice(&entry.key.0);
                head.extend_from_slice(entry.path.as_bytes());
                write_all_at(&files.data, &head, loc.offset)
                    .and_then(|()| write_all_at(&files.data, bytes, loc.offset + head.len() as u64))
            })
            .and_then(|()| write_all_at(&files.index, &record, files.index_end));
            if let Err(error) = written {
                self.writing.store(false, Relaxed);
                tracing::warn!(%error, "dstorage cache: a write failed; nothing more is stored in this run");
                self.queue.lock().unwrap_or_else(|e| e.into_inner()).clear();
                continue;
            }
            files.data_end += loc.record_len();
            files.index_end += INDEX_RECORD as u64;
            since_free_check += loc.record_len();
            let entries = {
                let mut index = self.index.write().unwrap_or_else(|e| e.into_inner());
                index.insert(hash, loc);
                index.len()
            };
            self.counts.stored.fetch_add(1, Relaxed);
            self.counts.stored_bytes.fetch_add(u64::from(loc.len), Relaxed);
            self.entries.store(entries as u64, Relaxed);
            self.data_end.store(files.data_end, Relaxed);
        }
    }

    /// Stops the writer once its queue is written and waits until it has let
    /// the files go, as at the end of a run.
    #[cfg(test)]
    fn close(&self) {
        self.closing.store(true, Relaxed);
        self.wake.notify_all();
        let began = std::time::Instant::now();
        while self.state.load(Relaxed) != CLOSED {
            assert!(began.elapsed().as_secs() < 10, "the writer did not stop");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Serving and stored counts so far (tests): hits, entries.
    #[cfg(test)]
    pub(crate) fn counts_for_test(&self) -> (u64, u64) {
        (self.counts.hits.load(Relaxed), self.entries.load(Relaxed))
    }

    /// Waits until the store is read (tests).
    #[cfg(test)]
    pub(crate) fn ready_for_test(&self) {
        tests::ready(self);
    }

    /// A line of the counts since the last one, if there are any.
    fn report(&self) {
        let c = &self.counts;
        let take = |a: &AtomicU64| a.swap(0, Relaxed);
        let (hits, misses, stored) = (take(&c.hits), take(&c.misses), take(&c.stored));
        let (bad, dropped, over_cap) = (take(&c.bad), take(&c.dropped), take(&c.over_cap));
        if hits + misses + stored + bad + dropped + over_cap == 0 {
            return;
        }
        let state = if self.full.load(Relaxed) {
            "full"
        } else if !self.writing.load(Relaxed) {
            "not writing"
        } else {
            "on"
        };
        tracing::info!(
            state,
            served = hits,
            served_mb = take(&c.hit_bytes) >> 20,
            not_found = misses,
            bad_entries = bad,
            memory_source = take(&c.memory),
            not_read_yet = take(&c.unready),
            file_not_known = take(&c.unknown_file),
            stored,
            stored_mb = take(&c.stored_bytes) >> 20,
            already_stored = take(&c.duplicates),
            queue_full = dropped,
            over_cap,
            entries = self.entries.load(Relaxed),
            store_mb = self.data_end.load(Relaxed) >> 20,
            checked = take(&c.checked),
            different = take(&c.different),
            "dstorage cache"
        );
    }
}

/// A file the title opened, as the store tells it apart: its path as the
/// title gave it (lower case), its size and its modification time.
pub(crate) struct FileId {
    path: Box<str>,
    path_hash: u64,
    size: u64,
    time: u64,
}

impl FileId {
    pub(crate) fn of(path: &str, file: &std::fs::File) -> Option<FileId> {
        let meta = file.metadata().ok()?;
        let path: Box<str> = path.to_lowercase().into();
        Some(FileId {
            path_hash: fnv(path.as_bytes()),
            path,
            size: meta.file_size(),
            time: meta.last_write_time(),
        })
    }
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

/// What decides a request's decoded bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Key([u8; KEY]);

impl Key {
    fn of(file: &FileId, request: &Request) -> Key {
        let mut key = [0u8; KEY];
        let decoding = request.options & (ZLIB | BCPACK);
        let intermediate = if decoding & ZLIB != 0 { request.intermediate_size } else { 0 };
        let words = [file.path_hash, file.size, file.time, request.offset];
        for (i, w) in words.iter().enumerate() {
            key[i * 8..i * 8 + 8].copy_from_slice(&w.to_le_bytes());
        }
        let small = [request.source_size, intermediate, request.destination_size, decoding as u32];
        for (i, w) in small.iter().enumerate() {
            key[32 + i * 4..36 + i * 4].copy_from_slice(&w.to_le_bytes());
        }
        Key(key)
    }

    fn hash(&self) -> u64 {
        fnv(&self.0)
    }
}

/// A request the store could serve or keep.
pub(crate) struct Wanted<'a> {
    store: &'static Store,
    key: Key,
    size: u32,
    file: &'a FileId,
}

impl Store {
    /// The store's interest in a request: a BCPack request (with or without
    /// zlib) from a file the store can tell apart, while the store is open.
    /// zlib alone is not stored: its inflate is a small part of the requests'
    /// time, and a hit would read more bytes than the source it saves.
    pub(crate) fn wanted<'a>(&'static self, request: &Request, file: Option<&'a FileId>) -> Option<Wanted<'a>> {
        if request.options & BCPACK == 0 {
            return None;
        }
        match self.state.load(Relaxed) {
            LOADING | READY => {}
            _ => return None,
        }
        if request.options & MEMORY_SOURCE != 0 {
            self.counts.memory.fetch_add(1, Relaxed);
            return None;
        }
        let Some(file) = file else {
            self.counts.unknown_file.fetch_add(1, Relaxed);
            return None;
        };
        Some(Wanted {
            store: self,
            key: Key::of(file, request),
            size: request.destination_size,
            file,
        })
    }
}

/// A stored result read back: the data record, the decoded bytes at
/// `start..end` of it (with `DARNER_PORTED_STORE_IO=1` the record is this
/// thread's scratch buffer, which may be longer, and goes back on drop).
pub(crate) struct Stored {
    record: Vec<u8>,
    start: usize,
    end: usize,
}

impl Stored {
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.record[self.start..self.end]
    }
}

thread_local! {
    /// This thread's read buffer kept between hits (the port source I/O).
    static SCRATCH: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Gives a read buffer back to this thread for the next hit, unless it is
/// past [`SCRATCH_RETAIN_CAP`] or smaller than the one kept.
fn return_scratch(buf: Vec<u8>) {
    if buf.capacity() == 0 || buf.capacity() > SCRATCH_RETAIN_CAP {
        return;
    }
    let _ = SCRATCH.try_with(|cell| {
        if let Ok(mut kept) = cell.try_borrow_mut()
            && buf.capacity() > kept.capacity()
        {
            *kept = buf;
        }
    });
}

impl Drop for Stored {
    fn drop(&mut self) {
        if ported_io() {
            return_scratch(std::mem::take(&mut self.record));
        }
    }
}

/// Why a stored result was not served: this thread has no handle on the
/// data file, or the record did not check (dropped from the index).
enum Unread {
    NoReader,
    Bad,
}

/// Decoded bytes held for the writer; their room in its queue is given
/// back when they are dropped.
pub(crate) struct Kept(Vec<u8>, &'static Store);

impl Drop for Kept {
    fn drop(&mut self) {
        self.1.pending.fetch_sub(self.0.len() as u64, Relaxed);
    }
}

impl Wanted<'_> {
    /// The stored result, checked, if there is one.
    pub(crate) fn get(&self) -> Option<Stored> {
        let store = self.store;
        if store.state.load(Relaxed) != READY {
            store.counts.unready.fetch_add(1, Relaxed);
            return None;
        }
        let hash = self.key.hash();
        let Some(loc) = store.index.read().unwrap_or_else(|e| e.into_inner()).get(&hash).copied() else {
            store.counts.misses.fetch_add(1, Relaxed);
            return None;
        };
        match self.read(loc) {
            Ok(stored) => {
                store.counts.hits.fetch_add(1, Relaxed);
                store.counts.hit_bytes.fetch_add(u64::from(loc.len), Relaxed);
                Some(stored)
            }
            Err(Unread::NoReader) => {
                store.counts.unready.fetch_add(1, Relaxed);
                None
            }
            Err(Unread::Bad) => {
                let n = store.counts.bad.fetch_add(1, Relaxed);
                if n < 4 {
                    tracing::warn!(
                        path = &*self.file.path,
                        offset = loc.offset,
                        len = loc.len,
                        "dstorage cache: a stored entry did not check (damaged); decoded instead"
                    );
                }
                let mut index = store.index.write().unwrap_or_else(|e| e.into_inner());
                if index.get(&hash) == Some(&loc) {
                    index.remove(&hash);
                }
                None
            }
        }
    }

    /// Reads and checks the record at `loc`, through this thread's own
    /// handle on the data file.
    fn read(&self, loc: Loc) -> Result<Stored, Unread> {
        thread_local! {
            static READERS: std::cell::RefCell<Vec<(usize, Option<std::fs::File>)>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        // Checked before anything is read: the entry is the length this
        // request writes, and its path is the file's.
        if loc.len != self.size || loc.path_len as usize != self.file.path.len() {
            return Err(Unread::Bad);
        }
        let store = self.store;
        let Ok(len) = usize::try_from(loc.record_len()) else {
            return Err(Unread::Bad);
        };
        let ported = ported_io();
        let mut record = if ported {
            // the ported way: this thread's kept buffer, grown when short.
            let mut scratch = SCRATCH.with_borrow_mut(std::mem::take);
            if scratch.len() < len {
                scratch.resize(len, 0);
            }
            scratch
        } else {
            vec![0u8; len]
        };
        let read = READERS.with_borrow_mut(|readers| {
            let at = store as *const Store as usize;
            let i = match readers.iter().position(|(s, _)| *s == at) {
                Some(i) => i,
                None => {
                    let file = OpenOptions::new()
                        .read(true)
                        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                        .open(&store.data)
                        .ok();
                    readers.push((at, file));
                    readers.len() - 1
                }
            };
            readers[i].1.as_ref().map(|f| read_all_at(f, &mut record[..len], loc.offset).is_ok())
        });
        let Some(read) = read else {
            if ported {
                return_scratch(record);
            }
            return Err(Unread::NoReader);
        };
        let start = RECORD_HEAD + loc.path_len as usize;
        let slice = &record[..len];
        let ok = read
            && slice[..4] == RECORD_MAGIC.to_le_bytes()
            && slice[4..8] == loc.path_len.to_le_bytes()
            && slice[8..RECORD_HEAD] == self.key.0
            && slice[RECORD_HEAD..start] == *self.file.path.as_bytes()
            && len - start == self.size as usize
            && crc32(&slice[start..]) == loc.crc;
        if ok {
            Ok(Stored { record, start, end: len })
        } else {
            if ported {
                return_scratch(record);
            }
            Err(Unread::Bad)
        }
    }

    /// A copy of `bytes` for the writer, if its queue has room for them.
    pub(crate) fn keep(&self, bytes: &[u8]) -> Option<Kept> {
        let store = self.store;
        if !store.writing.load(Relaxed) || store.state.load(Relaxed) == FAILED {
            return None;
        }
        if store.full.load(Relaxed) {
            store.counts.over_cap.fetch_add(1, Relaxed);
            return None;
        }
        if bytes.len() != self.size as usize {
            return None;
        }
        let n = bytes.len() as u64;
        if store.pending.fetch_add(n, Relaxed) + n > QUEUE_BYTES {
            store.pending.fetch_sub(n, Relaxed);
            store.counts.dropped.fetch_add(1, Relaxed);
            return None;
        }
        Some(Kept(bytes.to_vec(), store))
    }

    /// Hands a request's decoded bytes (its decode and destination done) to
    /// the writer.
    pub(crate) fn put(self, bytes: Kept) {
        let entry = Entry {
            key: self.key,
            path: self.file.path.clone(),
            bytes,
        };
        let mut queue = self.store.queue.lock().unwrap_or_else(|e| e.into_inner());
        // From the port source: after a failed write nothing is queued (the writer
        // cleared its queue and would only drop it).
        if !self.store.writing.load(Relaxed) {
            return;
        }
        queue.push_back(entry);
        drop(queue);
        self.store.wake.notify_one();
    }

    /// The check's result: the stored bytes against a decode of the same
    /// request (`None`: the decode failed). The first mismatches are said.
    pub(crate) fn checked(&self, request: &Request, stored: &[u8], decoded: Option<&[u8]>) {
        let counts = &self.store.counts;
        counts.checked.fetch_add(1, Relaxed);
        if decoded == Some(stored) {
            return;
        }
        let n = counts.different.fetch_add(1, Relaxed) + 1;
        if n <= 8 || n.is_power_of_two() {
            let first = decoded.map(|d| d.iter().zip(stored).position(|(a, b)| a != b));
            tracing::warn!(
                mismatches = n,
                path = &*self.file.path,
                offset = request.offset,
                source_size = request.source_size,
                destination_size = request.destination_size,
                options = format_args!("{:#x}", request.options),
                stored = stored.len(),
                decoded = ?decoded.map(<[u8]>::len),
                first_difference = ?first,
                "dstorage cache: a stored result differs from its decode"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(options: u64, offset: u64, size: u32) -> Request {
        Request {
            options,
            destination: std::ptr::null_mut(),
            page_offset: 0,
            destination_size: size,
            source: std::ptr::null(),
            offset,
            source_size: 100,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        }
    }

    fn file_id(dir: &Path) -> FileId {
        let path = dir.join("source.bin");
        std::fs::write(&path, b"source").unwrap();
        FileId::of("D:\\Title\\Source.BIN", &std::fs::File::open(path).unwrap()).unwrap()
    }

    fn wait(what: impl Fn() -> bool) {
        let began = std::time::Instant::now();
        while !what() {
            assert!(began.elapsed().as_secs() < 10, "timed out");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    pub(super) fn ready(store: &Store) {
        wait(|| store.state.load(Relaxed) != LOADING);
        assert_eq!(store.state.load(Relaxed), READY);
    }

    /// Writes `n` entries of `size` bytes each and waits for them.
    fn fill(dir: &Path, id: &FileId, n: u64, size: u32) -> &'static Store {
        let store = Store::open(dir.join("cache"), 1 << 30);
        ready(store);
        for i in 0..n {
            let r = request(2 << 1, i * 1000, size);
            let w = store.wanted(&r, Some(id)).unwrap();
            assert!(w.get().is_none());
            let bytes: Vec<u8> = (0..size).map(|b| (b as u64 + i) as u8).collect();
            let kept = w.keep(&bytes).unwrap();
            w.put(kept);
        }
        wait(|| store.entries.load(Relaxed) == n);
        store
    }

    fn lookup(store: &'static Store, id: &FileId, i: u64, size: u32) -> Option<Vec<u8>> {
        let r = request(2 << 1, i * 1000, size);
        store.wanted(&r, Some(id)).unwrap().get().map(|s| s.bytes().to_vec())
    }

    #[test]
    fn stored_results_are_served_in_a_later_run() {
        let dir = tempfile::tempdir().unwrap();
        let id = file_id(dir.path());
        let first = fill(dir.path(), &id, 3, 4096);
        // In this run already.
        assert_eq!(lookup(first, &id, 1, 4096).unwrap()[..4], [1, 2, 3, 4]);
        // Another key: another offset, size or decoding.
        assert!(lookup(first, &id, 7, 4096).is_none());
        assert!(lookup(first, &id, 1, 4095).is_none());
        let zlib = request(ZLIB | 2 << 1, 1000, 4096);
        assert!(first.wanted(&zlib, Some(&id)).unwrap().get().is_none());
        // Not wanted at all: zlib alone, memory source, unknown file.
        assert!(first.wanted(&request(ZLIB, 0, 4096), Some(&id)).is_none());
        assert!(first.wanted(&request(MEMORY_SOURCE | 2 << 1, 0, 4096), Some(&id)).is_none());
        assert!(first.wanted(&request(2 << 1, 0, 4096), None).is_none());
        // A later run.
        first.close();
        let second = Store::open(dir.path().join("cache"), 1 << 30);
        ready(second);
        assert_eq!(second.entries.load(Relaxed), 3);
        for i in 0..3 {
            let bytes = lookup(second, &id, i, 4096).unwrap();
            assert_eq!(bytes.len(), 4096);
            assert!(bytes.iter().enumerate().all(|(b, &v)| v == (b as u64 + i) as u8));
        }
        // Another file time or size is another file.
        let other = FileId { time: id.time + 1, path: id.path.clone(), ..id };
        assert!(lookup(second, &other, 0, 4096).is_none());
    }

    /// Fills a store of three entries, lets `damage` change its files as
    /// they lie between runs, and opens it again.
    fn damaged(damage: impl FnOnce(&Path)) -> (tempfile::TempDir, FileId, &'static Store) {
        let dir = tempfile::tempdir().unwrap();
        let id = file_id(dir.path());
        fill(dir.path(), &id, 3, 4096).close();
        damage(&dir.path().join("cache"));
        let store = Store::open(dir.path().join("cache"), 1 << 30);
        ready(store);
        (dir, id, store)
    }

    fn flip(path: &Path, at: u64) {
        let mut bytes = std::fs::read(path).unwrap();
        bytes[at as usize] ^= 0x40;
        std::fs::write(path, bytes).unwrap();
    }

    fn data_start(i: u64) -> u64 {
        let path_len = "d:\\title\\source.bin".len() as u64;
        HEADER + i * (RECORD_HEAD as u64 + path_len + 4096) + RECORD_HEAD as u64 + path_len
    }

    #[test]
    fn a_damaged_decoded_byte_is_never_served() {
        let (_dir, id, store) = damaged(|dir| flip(&dir.join("data.bin"), data_start(1) + 100));
        assert_eq!(store.entries.load(Relaxed), 3);
        assert!(lookup(store, &id, 1, 4096).is_none());
        assert_eq!(store.counts.bad.load(Relaxed), 1);
        // Dropped from the index: the next look is a miss, not a read.
        assert!(lookup(store, &id, 1, 4096).is_none());
        assert_eq!(store.counts.misses.load(Relaxed), 1);
        assert!(lookup(store, &id, 0, 4096).is_some());
        assert!(lookup(store, &id, 2, 4096).is_some());
    }

    #[test]
    fn a_damaged_record_head_is_never_served() {
        // The key in the data record's head.
        let (_dir, id, store) = damaged(|dir| flip(&dir.join("data.bin"), data_start(0) - 30));
        assert!(lookup(store, &id, 0, 4096).is_none());
        assert_eq!(store.counts.bad.load(Relaxed), 1);
        assert!(lookup(store, &id, 1, 4096).is_some());
    }

    #[test]
    fn a_truncated_data_file_drops_what_it_lost() {
        let (dir, id, store) = damaged(|dir| {
            let file = OpenOptions::new().write(true).open(dir.join("data.bin")).unwrap();
            file.set_len(data_start(2) + 10).unwrap();
        });
        assert_eq!(store.entries.load(Relaxed), 2);
        assert!(lookup(store, &id, 0, 4096).is_some());
        assert!(lookup(store, &id, 1, 4096).is_some());
        assert!(lookup(store, &id, 2, 4096).is_none());
        // The part of the lost record is cut off and its index record
        // written out, so a new entry goes where it was.
        store.close();
        let cache = dir.path().join("cache");
        let index = std::fs::metadata(cache.join("index.bin")).unwrap().len();
        assert_eq!(index, HEADER + 2 * INDEX_RECORD as u64);
        let data = std::fs::metadata(cache.join("data.bin")).unwrap().len();
        assert_eq!(data, data_start(2) - (RECORD_HEAD + "d:\\title\\source.bin".len()) as u64);
    }

    #[test]
    fn a_damaged_or_torn_index_record_is_dropped() {
        let (dir, id, store) = damaged(|dir| {
            let index = dir.join("index.bin");
            flip(&index, HEADER + INDEX_RECORD as u64 + 9);
            // Half a record at the end, as a run killed while writing it.
            let mut bytes = std::fs::read(&index).unwrap();
            bytes.extend_from_slice(&[7; INDEX_RECORD / 2]);
            std::fs::write(&index, bytes).unwrap();
        });
        assert_eq!(store.entries.load(Relaxed), 2);
        assert!(lookup(store, &id, 1, 4096).is_none());
        assert!(lookup(store, &id, 0, 4096).is_some());
        assert!(lookup(store, &id, 2, 4096).is_some());
        store.close();
        let index = std::fs::metadata(dir.path().join("cache/index.bin")).unwrap().len();
        assert_eq!(index, HEADER + 2 * INDEX_RECORD as u64);
    }

    #[test]
    fn another_identity_or_a_damaged_header_empties_the_store() {
        let (_dir, id, store) = damaged(|dir| flip(&dir.join("data.bin"), 20));
        assert_eq!(store.entries.load(Relaxed), 0);
        assert!(lookup(store, &id, 0, 4096).is_none());
        let (_dir, id, store) = damaged(|dir| {
            let file = OpenOptions::new().write(true).open(dir.join("index.bin")).unwrap();
            file.set_len(10).unwrap();
        });
        assert_eq!(store.entries.load(Relaxed), 0);
        assert!(lookup(store, &id, 0, 4096).is_none());
    }

    #[test]
    fn an_index_record_pointing_at_other_data_is_not_served() {
        // A record (its own CRC made good again) that names entry 0's data
        // under entry 1's key: the key in the data record's head differs.
        let (_dir, id, store) = damaged(|dir| {
            let path = dir.join("index.bin");
            let mut bytes = std::fs::read(&path).unwrap();
            let second = HEADER as usize + INDEX_RECORD;
            let (key, mut loc) = parse_index_record(&bytes[second..second + INDEX_RECORD]).unwrap();
            loc.offset = HEADER;
            bytes[second..second + INDEX_RECORD].copy_from_slice(&index_record(&key, &loc));
            std::fs::write(&path, bytes).unwrap();
        });
        assert!(lookup(store, &id, 1, 4096).is_none());
        assert_eq!(store.counts.bad.load(Relaxed), 1);
        assert!(lookup(store, &id, 0, 4096).is_some());
    }

    #[test]
    fn nothing_is_stored_past_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let id = file_id(dir.path());
        // Room for the header and one record of 4096 bytes.
        let cap = data_start(1);
        let store = Store::open(dir.path().join("cache"), cap);
        ready(store);
        for i in 0..2 {
            let r = request(2 << 1, i * 1000, 4096);
            let w = store.wanted(&r, Some(&id)).unwrap();
            let kept = w.keep(&[i as u8; 4096]).unwrap();
            w.put(kept);
        }
        wait(|| store.full.load(Relaxed));
        assert_eq!(store.entries.load(Relaxed), 1);
        assert!(lookup(store, &id, 0, 4096).is_some());
        assert!(lookup(store, &id, 1, 4096).is_none());
        // Once full, nothing more is even copied for the writer.
        let r = request(2 << 1, 5000, 4096);
        assert!(store.wanted(&r, Some(&id)).unwrap().keep(&[0; 4096]).is_none());
        wait(|| store.pending.load(Relaxed) == 0);
    }

    #[test]
    fn cap_parsing_saturates_without_overflow() {
        // From the port source.
        assert_eq!(parse_cap_bytes(None), DEFAULT_CAP_GB << 30);
        assert_eq!(parse_cap_bytes(Some("0")), 0);
        assert_eq!(parse_cap_bytes(Some(" 64 ")), 64 << 30);
        assert_eq!(parse_cap_bytes(Some("not-a-number")), DEFAULT_CAP_GB << 30);
        assert_eq!(parse_cap_bytes(Some("18446744073709551615")), u64::MAX);
    }

    #[test]
    fn ported_merged_records_are_the_same_bytes_small_and_large() {
        // `DARNER_PORTED_STORE_IO=1` writes a small payload with its head in
        // one write and a large one in two: the data file is the same.
        let dir = tempfile::tempdir().unwrap();
        let id = file_id(dir.path());
        let open = |name: &str| {
            OpenOptions::new().read(true).write(true).create(true).truncate(true).open(dir.path().join(name)).unwrap()
        };
        let files = Files {
            data: open("data.bin"),
            index: open("index.bin"),
            data_end: 0,
            index_end: 0,
        };
        let owner = Store::open(dir.path().join("cache"), 1 << 30);
        let mut write_buf = Vec::new();
        let mut at = 0u64;
        let mut expected = Vec::new();
        for (i, size) in [4096usize, WRITE_MERGE_MAX + 8192].into_iter().enumerate() {
            let payload: Vec<u8> = (0..size).map(|b| (b * 17 + i) as u8).collect();
            let key = Key::of(&id, &request(2 << 1, i as u64 * 1000, size as u32));
            let entry = Entry {
                key,
                path: id.path.clone(),
                // Empty: its room in the queue is not counted.
                bytes: Kept(Vec::new(), owner),
            };
            let loc = Loc {
                offset: at,
                path_len: id.path.len() as u32,
                len: size as u32,
                crc: crc32(&payload),
            };
            write_record_merged(&files, &entry, &payload, &loc, &mut write_buf).unwrap();
            expected.extend_from_slice(&RECORD_MAGIC.to_le_bytes());
            expected.extend_from_slice(&loc.path_len.to_le_bytes());
            expected.extend_from_slice(&key.0);
            expected.extend_from_slice(id.path.as_bytes());
            expected.extend_from_slice(&payload);
            at += loc.record_len();
        }
        drop(files);
        assert_eq!(std::fs::read(dir.path().join("data.bin")).unwrap(), expected);
    }

    #[test]
    fn an_outsized_scratch_buffer_is_not_kept() {
        // From the port source: the per-thread read buffer keeps at most 8 MiB.
        SCRATCH.with_borrow_mut(|s| *s = Vec::new());
        return_scratch(Vec::with_capacity(SCRATCH_RETAIN_CAP + 4096));
        assert_eq!(SCRATCH.with_borrow(Vec::capacity), 0);
        return_scratch(Vec::with_capacity(4096));
        assert!(SCRATCH.with_borrow(Vec::capacity) >= 4096);
        SCRATCH.with_borrow_mut(|s| *s = Vec::new());
    }

    #[test]
    fn a_result_of_another_length_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let id = file_id(dir.path());
        let store = Store::open(dir.path().join("cache"), 1 << 30);
        ready(store);
        let r = request(2 << 1, 0, 4096);
        assert!(store.wanted(&r, Some(&id)).unwrap().keep(&[0; 100]).is_none());
    }
}
