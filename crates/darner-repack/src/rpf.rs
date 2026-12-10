//! The game's `.rpf` archives (container tag `9FPR`) read without the game:
//! the directory decrypted and parsed, entries listed and read. For the
//! converter tool only; nothing on the game's path uses it.
//!
//! The layout and the directory cipher were learned from gta6-explorer
//! (`HolyRoses`, MIT), whose RPF9 reader adapts forge9 (nineforge0, MIT); this
//! reader is written anew and their notices are in
//! `docs/rpf-third-party.md`. No key, table or file content of the game is in
//! this repository: the keys come from a [`KeySource`], in practice the
//! user's own executable ([`GameExe`], `exe.rs`), at run time.
//!
//! Layout as read here (all little-endian; "directory offsets" count from the
//! end of the 64-byte header):
//! - Header: `9FPR`; `+4` index end (header and directory); `+8` end of the
//!   fixed directory; `+0xc` trailer bytes at the end of the archive;
//!   `+0x18` high half: bootstrap cell count; `+0x1c` encrypted prefix;
//!   `+0x20` table count (`u16`); `+0x22` parameter tables (`u16`); `+0x24`
//!   rows (entries); `+0x2c` low byte: index width (1, 2 or 4), third byte:
//!   mode (9 encrypted; 0, 2, 8 plain); `+0x30` bootstrap span. Others opaque.
//! - Encrypted directory: CBC over the whole directory. A bootstrap of
//!   counted 8-byte cells at its start (checked, not used); the table
//!   descriptors at prefix + the cells' 16-aligned extent (0 when plain).
//!   Only the bootstrap's first block needs the IV, so the IV is not needed.
//! - Descriptors (24 bytes): table id `u64`, record count, record offset,
//!   record size, opaque. Then the row matrix: per entry, per fixed table, an
//!   index (all ones: none). Records start at the matrix's 8-aligned end.
//! - Tables used: file records (24 bytes: offset/16 and a kind byte, stored
//!   bytes/16, size), resource records (20 bytes: system size, graphics size,
//!   stored/16, offset/16, kind), name hashes (8), short hashes (4), chunk
//!   maps (8: relative offset of the chunk array, count and profile), payload
//!   cipher contexts (64: such an entry's bytes are encrypted, not read here).
//! - Entry bytes: independent zlib streams per chunk (or stored chunks) after
//!   a 16-byte prefix for resource records; an entry without a chunk map is
//!   stored, or one raw deflate stream when its stored bytes are fewer than
//!   its size. A resource's bytes are its system part, then its graphics part.
//!
//! A directory key is chosen by trial: the one key whose decryption gives the
//! expected tables and parses whole; none or two is an error.

mod cipher;
mod exe;
pub mod graphics;
#[cfg(test)]
mod tests;
pub mod textures;

pub use cipher::{Cipher, KEY_BYTES, TABLE_BYTES};
pub use exe::{GameExe, from_executable};

use std::fs::File;
use std::os::windows::fs::FileExt;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail, ensure};

/// Where the directory keys come from.
pub trait KeySource {
    /// The tables and every candidate key.
    fn cipher(&self) -> Result<Arc<Cipher>>;
}

/// Keys already in hand (tests; a caller that found them some other way).
impl KeySource for Arc<Cipher> {
    fn cipher(&self) -> Result<Arc<Cipher>> {
        Ok(self.clone())
    }
}

/// No keys: plain archives only.
pub struct NoKeys;

impl KeySource for NoKeys {
    fn cipher(&self) -> Result<Arc<Cipher>> {
        bail!("rpf: this archive's directory is encrypted; give the game's executable")
    }
}

pub const MAGIC: &[u8; 4] = b"9FPR";
pub const HEADER: usize = 64;
const MAX_ROWS: u32 = 1 << 20;
const MAX_INDEX: u32 = 256 << 20;
const MAX_CHUNKS: usize = 1 << 16;
/// Bootstrap cells at most (a bound on work, not a format limit).
const MAX_CELLS: u32 = 32;
/// The bootstrap's fixed start after its first block (`u32`s 4 and 5).
const BOOTSTRAP_WORDS: [u32; 2] = [6, 48];

// Table ids: the format's own names for its tables.
const FILE_TABLE: u64 = 0x33F7_0DFA_F2C5_0989;
const RESOURCE_TABLE: u64 = 0xBA18_0AFB_232D_1B4B;
const NAME_TABLE: u64 = 0x73BC_B72D_CE74_F11F;
const SHORT_NAME_TABLE: u64 = 0xB707_6B62_45D3_5FB5;
const CHUNK_TABLE: u64 = 0xE0C1_2D7A_5D48_84C5;
const CONTEXT_TABLE: u64 = 0x2860_30A3_58A7_89FB;

/// The header fields this reader uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub index_end: u32,
    pub directory_end: u32,
    pub trailer: u32,
    pub cells: u32,
    pub prefix: u32,
    pub tables: u16,
    pub parameter_tables: u16,
    pub rows: u32,
    pub width: u8,
    pub mode: u8,
    pub bootstrap_span: u32,
}

impl Header {
    pub fn parse(raw: &[u8; HEADER]) -> Result<Self> {
        ensure!(&raw[..4] == MAGIC, "rpf: not an RPF9 archive (tag {:?})", &raw[..4]);
        let u32_at = |at: usize| u32::from_le_bytes(raw[at..at + 4].try_into().unwrap());
        let u16_at = |at: usize| u16::from_le_bytes(raw[at..at + 2].try_into().unwrap());
        Ok(Self {
            index_end: u32_at(4),
            directory_end: u32_at(8),
            trailer: u32_at(0xc),
            cells: u32_at(0x18) >> 16,
            prefix: u32_at(0x1c),
            tables: u16_at(0x20),
            parameter_tables: u16_at(0x22),
            rows: u32_at(0x24),
            width: raw[0x2c],
            mode: raw[0x2e],
            bootstrap_span: u32_at(0x30),
        })
    }

    #[must_use]
    pub const fn encrypted(&self) -> bool {
        self.mode == 9
    }

    const fn fixed_tables(&self) -> usize {
        (self.tables - self.parameter_tables) as usize
    }

    /// The bootstrap's 16-aligned extent.
    const fn bootstrap_extent(&self) -> usize {
        (self.cells as usize * 8).next_multiple_of(16)
    }

    /// Where the descriptors start, in directory offsets.
    fn anchor(&self) -> usize {
        if self.encrypted() { self.prefix as usize + self.bootstrap_extent() } else { 0 }
    }

    /// Checks of the shape before any directory byte is read.
    fn check(&self, archive_len: u64) -> Result<()> {
        ensure!(matches!(self.mode, 0 | 2 | 8 | 9), "rpf: unknown directory mode {}", self.mode);
        ensure!(
            (1..=256).contains(&self.tables) && matches!(self.width, 1 | 2 | 4),
            "rpf: unsupported directory dimensions ({} tables, index width {})",
            self.tables,
            self.width
        );
        ensure!(self.parameter_tables < self.tables, "rpf: parameter tables without fixed tables");
        ensure!(self.rows <= MAX_ROWS, "rpf: {} entries is more than this reader takes", self.rows);
        ensure!(
            self.width == 4 || u64::from(self.rows) < 1u64 << (8 * self.width),
            "rpf: more entries than the index width holds"
        );
        ensure!(
            HEADER as u32 <= self.directory_end
                && self.directory_end <= self.index_end
                && self.index_end <= MAX_INDEX
                && u64::from(self.index_end) <= archive_len,
            "rpf: the directory's bounds lie outside the archive"
        );
        ensure!(
            u64::from(self.trailer) <= archive_len - u64::from(self.index_end),
            "rpf: the trailer overlaps the directory"
        );
        if self.encrypted() {
            ensure!(
                (4..=MAX_CELLS).contains(&self.cells)
                    && self.bootstrap_span >= 16
                    && self.bootstrap_span.is_multiple_of(16)
                    && self.prefix != 0
                    && self.prefix.is_multiple_of(16)
                    && self.bootstrap_span <= self.prefix
                    && (self.index_end as usize - HEADER).is_multiple_of(16)
                    && (self.directory_end as usize - HEADER).is_multiple_of(16),
                "rpf: unsupported encrypted directory framing"
            );
        } else {
            ensure!(self.prefix == 0 && self.bootstrap_span == 0, "rpf: unsupported plain directory framing");
        }
        let fixed_bytes = self.anchor() + self.tables as usize * 24 + self.rows as usize * self.fixed_tables() * self.width as usize;
        ensure!(
            fixed_bytes.next_multiple_of(8) <= self.directory_end as usize - HEADER,
            "rpf: descriptors and row matrix exceed the directory"
        );
        Ok(())
    }
}

/// A table descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Table {
    id: u64,
    count: u32,
    offset: u32,
    record: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A plain file (file record, kind byte not 0).
    File,
    /// A resource: system and graphics parts (resource record, kind byte not 0).
    Resource,
    /// A nested archive (kind byte 0).
    Archive,
}

/// How an entry's bytes are stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compression {
    /// As they are.
    Stored,
    /// One raw deflate stream.
    Deflate,
    /// A chunk map: independent zlib or stored chunks (`profile` 2, 3 or 4).
    Chunks { profile: u8, count: usize },
}

/// One chunk of an entry: where in the stored bytes, and what it becomes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chunk {
    pub offset: u64,
    pub read: u64,
    pub size: u64,
    /// 0 stored, 3 zlib.
    pub codec: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub index: usize,
    pub kind: Kind,
    /// The kind byte of its record.
    pub kind_byte: u8,
    /// From the archive's start.
    pub offset: u64,
    /// Bytes stored in the archive.
    pub stored: u64,
    /// Bytes once read.
    pub size: u64,
    /// A resource's split: its first `system` bytes, then `size - system`
    /// graphics bytes. In the game's archives every resource with a graphics
    /// part has a chunk ending where its system part ends (`rpf-census`); a
    /// graphics size of 0 is real (resources of system bytes only).
    pub system: Option<u64>,
    pub name_hash: Option<u64>,
    pub short_hash: Option<u32>,
    pub compression: Compression,
    pub chunks: Vec<Chunk>,
    /// Its bytes are encrypted with a payload cipher this reader lacks.
    pub encrypted_payload: bool,
}

impl Entry {
    /// A resource's bytes split into system and graphics parts.
    #[must_use]
    pub fn split<'a>(&self, bytes: &'a [u8]) -> Option<(&'a [u8], &'a [u8])> {
        let system = usize::try_from(self.system?).ok()?;
        (system <= bytes.len()).then(|| bytes.split_at(system))
    }
}

/// A checksum over entries' bytes in order (BLAKE3 of each entry's index,
/// length and BLAKE3), for comparing two reads of an archive.
#[derive(Default)]
pub struct Checksum(blake3::Hasher);

impl Checksum {
    pub fn add(&mut self, index: usize, bytes: &[u8]) {
        self.add_digest(index, bytes.len() as u64, *blake3::hash(bytes).as_bytes());
    }

    /// An entry whose digest ([`digest`]) was taken elsewhere (another thread).
    pub fn add_digest(&mut self, index: usize, len: u64, digest: [u8; 32]) {
        self.0.update(&(index as u64).to_le_bytes());
        self.0.update(&len.to_le_bytes());
        self.0.update(&digest);
    }

    #[must_use]
    pub fn hex(&self) -> String {
        self.0.finalize().to_hex().to_string()
    }
}

/// The digest of one entry's bytes, for [`Checksum::add_digest`].
#[must_use]
pub fn digest(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

/// An open archive: its directory parsed.
#[derive(Debug)]
pub struct Archive {
    file: File,
    /// Where it starts in its file (a nested archive's offset).
    pub start: u64,
    pub len: u64,
    pub header: Header,
    /// The key that decrypted the directory, of how many tried.
    pub key: Option<(usize, usize)>,
    pub entries: Vec<Entry>,
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn read_at(file: &File, buf: &mut [u8], at: u64) -> Result<()> {
    let mut done = 0;
    while done < buf.len() {
        let n = file.seek_read(&mut buf[done..], at + done as u64)?;
        ensure!(n > 0, "rpf: the archive ends early");
        done += n;
    }
    Ok(())
}

/// Whether some key gives the bootstrap its expected cells. Blocks 1 on
/// only: block 0 would need the IV.
fn bootstrap_ok(header: &Header, cipher: &Cipher, body: &[u8]) -> bool {
    let extent = header.bootstrap_extent().max(32);
    let cells_end = header.cells as usize * 8;
    if body.len() < extent {
        return false;
    }
    (0..cipher.key_count()).any(|k| {
        let mut plain = body[16..extent].to_vec();
        cipher.decrypt_cbc(k, body[..16].try_into().unwrap(), &mut plain);
        if [u32_at(&plain, 0), u32_at(&plain, 4)] != BOOTSTRAP_WORDS {
            return false;
        }
        let first = (24..cells_end)
            .step_by(8)
            .find(|&at| u16::from_le_bytes([plain[at + 2 - 16], plain[at + 3 - 16]]) == 1)
            .map(|at| u32_at(&plain, at + 4 - 16));
        first.is_some_and(|v| v.checked_add(header.bootstrap_span) == Some(header.prefix))
    })
}

/// The fixed directory parsed: `plain` holds it from the descriptors
/// (directory offset `header.anchor()`) to its end.
fn parse(header: &Header, plain: &[u8], payload_end: u64) -> Result<Vec<Entry>> {
    let anchor = header.anchor();
    let fixed = header.fixed_tables();
    let width = header.width as usize;
    let rows = header.rows as usize;
    let descriptors = header.tables as usize * 24;
    let base = (anchor + descriptors + rows * fixed * width).next_multiple_of(8) - anchor;
    ensure!(base <= plain.len(), "rpf: descriptors and row matrix exceed the directory");
    let tables: Vec<Table> = (0..header.tables as usize)
        .map(|i| {
            let at = i * 24;
            Table { id: u64_at(plain, at), count: u32_at(plain, at + 8), offset: u32_at(plain, at + 12), record: u32_at(plain, at + 16) }
        })
        .collect();
    let mut ids: Vec<u64> = tables.iter().map(|t| t.id).collect();
    ids.sort_unstable();
    ensure!(ids.windows(2).all(|w| w[0] != w[1]), "rpf: a table id appears twice");
    let tables = &tables[..fixed];
    for t in tables {
        ensure!(t.record >> 16 == 0 && t.record > 0, "rpf: unexpected fixed table record size");
        let end = u64::from(t.offset) + u64::from(t.count) * u64::from(t.record);
        ensure!(end <= (plain.len() - base) as u64, "rpf: a record table exceeds the directory");
    }
    let find = |id: u64| tables.iter().position(|t| t.id == id);
    let (file_t, res_t, name_t, short_t, chunk_t, ctx_t) = (
        find(FILE_TABLE),
        find(RESOURCE_TABLE),
        find(NAME_TABLE),
        find(SHORT_NAME_TABLE),
        find(CHUNK_TABLE),
        find(CONTEXT_TABLE),
    );
    ensure!(file_t.is_some() || res_t.is_some(), "rpf: no file or resource table");
    ensure!(name_t.is_some(), "rpf: no name hash table");
    for (t, least) in [(file_t, 24), (res_t, 20), (name_t, 8), (short_t, 4)] {
        if let Some(t) = t {
            ensure!(tables[t].record >= least, "rpf: a table's records are too small for its kind");
        }
    }
    for (t, exact) in [(chunk_t, 8), (ctx_t, 64)] {
        if let Some(t) = t {
            ensure!(tables[t].record == exact, "rpf: unexpected chunk map or payload context record size");
        }
    }

    let missing = if width == 4 { u32::MAX as usize } else { (1usize << (8 * width)) - 1 };
    let mut entries = Vec::with_capacity(rows);
    for row in 0..rows {
        let at = descriptors + row * fixed * width;
        let index = |t: usize| -> Result<Option<usize>> {
            let mut v = [0u8; 4];
            v[..width].copy_from_slice(&plain[at + t * width..at + (t + 1) * width]);
            let v = u32::from_le_bytes(v) as usize;
            if v == missing {
                return Ok(None);
            }
            ensure!(v < tables[t].count as usize, "rpf: entry {row} points past a table's records");
            Ok(Some(v))
        };
        // Directory offset of a record of table `t` for this row, and its bytes.
        let record = |t: Option<usize>| -> Result<Option<(usize, &[u8])>> {
            let Some(t) = t else { return Ok(None) };
            let Some(i) = index(t)? else { return Ok(None) };
            let at = base + tables[t].offset as usize + i * tables[t].record as usize;
            Ok(Some((at, &plain[at..at + tables[t].record as usize])))
        };
        for t in 0..fixed {
            index(t)?;
        }
        let (file, res) = (record(file_t)?, record(res_t)?);
        let (kind, kind_byte, offset, stored, size, system, prefix) = match (file, res) {
            (Some((_, r)), None) => {
                let (w0, w1, w2) = (u64_at(r, 0), u64_at(r, 8), u64_at(r, 16));
                let kind_byte = (w0 >> 40) as u8;
                let kind = if kind_byte == 0 { Kind::Archive } else { Kind::File };
                (kind, kind_byte, (w0 & 0xff_ffff_ffff) * 16, (w1 & 0xff_ffff_ffff) * 16, w2 & 0xfff_ffff_ffff, None, 0)
            }
            (None, Some((_, r))) => {
                let w: [u32; 5] = std::array::from_fn(|i| u32_at(r, i * 4));
                let kind_byte = w[4] as u8;
                let kind = if kind_byte == 0 { Kind::Archive } else { Kind::Resource };
                let system = u64::from(w[0] & !0xf);
                let size = system + u64::from(w[1] & !0xf);
                ensure!(u32::try_from(size).is_ok(), "rpf: entry {row}'s resource size overflows");
                (kind, kind_byte, u64::from(w[3]) * 16, u64::from(w[2]) * 16, size, Some(system), 16)
            }
            _ => bail!("rpf: entry {row} has not exactly one file or resource record"),
        };
        ensure!(
            offset >= u64::from(header.index_end) && offset <= payload_end && stored <= payload_end - offset,
            "rpf: entry {row}'s bytes lie outside the archive's body"
        );
        let name_hash = record(name_t)?.map(|(_, r)| u64_at(r, 0));
        let short_hash = record(short_t)?.map(|(_, r)| u32_at(r, 0));
        let encrypted_payload = record(ctx_t)?.is_some();
        let (compression, chunks) = match record(chunk_t)? {
            None => (if stored >= size { Compression::Stored } else { Compression::Deflate }, Vec::new()),
            Some((at, r)) => {
                let (relative, packed) = (u32_at(r, 0) as usize, u32_at(r, 4));
                let (count, profile) = ((packed & 0xffff) as usize, (packed >> 24) as u8);
                let chunks = chunk_map(plain, at + relative, count, profile, prefix)
                    .with_context(|| format!("rpf: entry {row}'s chunk map"))?;
                check_chunks(&chunks, stored, size, prefix).with_context(|| format!("rpf: entry {row}'s chunk map"))?;
                (Compression::Chunks { profile, count }, chunks)
            }
        };
        entries.push(Entry {
            index: row,
            kind,
            kind_byte,
            offset,
            stored,
            size,
            system,
            name_hash,
            short_hash,
            compression,
            chunks,
            encrypted_payload,
        });
    }
    let mut spans: Vec<(u64, u64)> = entries.iter().map(|e| (e.offset, e.stored)).collect();
    spans.sort_unstable();
    ensure!(spans.windows(2).all(|w| w[0].0 + w[0].1 <= w[1].0), "rpf: entries' stored bytes overlap");
    Ok(entries)
}

/// The chunks of a chunk map at `at` (offset into the parsed directory).
fn chunk_map(plain: &[u8], at: usize, count: usize, profile: u8, prefix: u64) -> Result<Vec<Chunk>> {
    ensure!((1..=MAX_CHUNKS).contains(&count), "{count} chunks");
    ensure!(at.checked_add(count * 8).is_some_and(|end| end <= plain.len()), "the chunk array lies outside the directory");
    let mut chunks = Vec::with_capacity(count);
    let mut offset = prefix;
    for i in 0..count {
        let w = u64_at(plain, at + i * 8);
        let (read, size, codec) = match profile {
            3 => (65536 - ((w >> 16) & 0xffff), 65536 - (w & 0xffff), ((w >> 60) & 3) as u8),
            2 => {
                let (allocation, trim) = (((w >> 32) & 0x3ff_ffff) * 16, (w >> 58) & 15);
                ensure!(trim <= allocation, "a chunk's trim exceeds its allocation");
                (allocation - trim, (w & 0xffff_ffff) * 16, (w >> 62) as u8)
            }
            4 => {
                let (allocation, trim) = (((w >> 28) & 0xff_ffff) * 16, (w >> 52) & 15);
                ensure!(trim <= allocation && w & 0xfff_ffff != 0, "a malformed profile-4 chunk");
                (allocation - trim, w & 0xfff_ffff, ((w >> 56) & 3) as u8)
            }
            _ => bail!("unknown chunk map profile {profile}"),
        };
        chunks.push(Chunk { offset, read, size, codec });
        offset = (offset + read).next_multiple_of(16);
    }
    Ok(chunks)
}

fn check_chunks(chunks: &[Chunk], stored: u64, size: u64, prefix: u64) -> Result<()> {
    ensure!(prefix <= stored, "the prefix exceeds the stored bytes");
    let mut total = 0u64;
    for c in chunks {
        ensure!(c.offset + c.read <= stored, "a chunk lies outside the stored bytes");
        ensure!(matches!(c.codec, 0 | 3), "unknown chunk codec {}", c.codec);
        ensure!(c.codec != 0 || c.read == c.size, "a stored chunk changes size");
        total += c.size;
    }
    ensure!(total == size, "chunk sizes add up to {total}, not the entry's {size}");
    Ok(())
}

impl Archive {
    /// Opens the archive at `path` and reads its directory; the keys are
    /// asked for only if it is encrypted.
    pub fn open(path: &Path, keys: &dyn KeySource) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let len = file.metadata()?.len();
        Self::within(file, 0, len, keys)
    }

    /// A nested archive (`Kind::Archive`, stored as it is) of this one,
    /// opened in place. Its offsets count from its own start.
    pub fn nested(&self, entry: &Entry, keys: &dyn KeySource) -> Result<Self> {
        ensure!(
            entry.kind == Kind::Archive && entry.compression == Compression::Stored && !entry.encrypted_payload,
            "rpf: entry {} is not a nested archive stored as it is",
            entry.index
        );
        Self::within(self.file.try_clone()?, self.start + entry.offset, entry.size, keys)
    }

    /// The archive of `len` bytes at `start` in `file`.
    fn within(file: File, start: u64, len: u64, keys: &dyn KeySource) -> Result<Self> {
        let read_at = |buf: &mut [u8], at: u64| read_at(&file, buf, start + at);
        ensure!(len >= HEADER as u64, "rpf: shorter than a header");
        let mut raw = [0u8; HEADER];
        read_at(&mut raw, 0)?;
        let header = Header::parse(&raw)?;
        header.check(len)?;
        let payload_end = len - u64::from(header.trailer);
        let anchor = header.anchor();
        let directory_end = header.directory_end as usize - HEADER;
        if !header.encrypted() {
            let mut plain = vec![0u8; directory_end];
            read_at(&mut plain, HEADER as u64)?;
            let entries = parse(&header, &plain, payload_end)?;
            return Ok(Self { file, start, len, header, key: None, entries });
        }
        let mut body = vec![0u8; header.index_end as usize - HEADER];
        read_at(&mut body, HEADER as u64)?;
        let cipher = keys.cipher()?;
        ensure!(
            bootstrap_ok(&header, &cipher, &body),
            "rpf: no key gives this archive's bootstrap: keys of another build, or a damaged archive"
        );
        let chain: [u8; 16] = body[anchor - 16..anchor].try_into().unwrap();
        let descriptors = (header.tables as usize * 24).next_multiple_of(16);
        let mut found: Option<(usize, Vec<Entry>)> = None;
        let mut last_error = None;
        let mut head = vec![0u8; descriptors];
        for k in 0..cipher.key_count() {
            head.copy_from_slice(&body[anchor..anchor + descriptors]);
            cipher.decrypt_cbc(k, chain, &mut head);
            let ids: Vec<u64> = (0..header.tables as usize).map(|i| u64_at(&head, i * 24)).collect();
            if !ids.contains(&NAME_TABLE) || !(ids.contains(&FILE_TABLE) || ids.contains(&RESOURCE_TABLE)) {
                continue;
            }
            let mut plain = body[anchor..directory_end].to_vec();
            cipher.decrypt_cbc(k, chain, &mut plain);
            match parse(&header, &plain, payload_end) {
                Ok(entries) => {
                    ensure!(found.is_none(), "rpf: two keys give a valid directory; refusing to guess");
                    found = Some((k, entries));
                }
                Err(e) => last_error = Some(e),
            }
        }
        let (k, entries) = found.ok_or_else(|| match last_error {
            Some(e) => e.context("rpf: no key gives a valid directory"),
            None => anyhow!("rpf: no key decrypts this archive's directory: keys of another build, or a damaged archive"),
        })?;
        Ok(Self { file, start, len, header, key: Some((k, cipher.key_count())), entries })
    }

    /// The bytes of `entry` as stored in the archive.
    pub fn read_stored(&self, entry: &Entry) -> Result<Vec<u8>> {
        let mut stored = vec![0u8; usize::try_from(entry.stored)?];
        read_at(&self.file, &mut stored, self.start + entry.offset)?;
        Ok(stored)
    }

    /// The bytes of `entry` once read: chunks inflated (libdeflate, as
    /// Darner's streaming does), a resource's two parts one after the other.
    pub fn read(&self, entry: &Entry) -> Result<Vec<u8>> {
        self.read_head(entry, entry.size)
    }

    /// At least the first `want` bytes of `entry` once read (all of them if
    /// it has fewer): of a chunked entry only the chunks that hold them are
    /// read and inflated, so its start (a resource's header or system part)
    /// costs a fraction of the whole. A raw deflate stream is read whole.
    pub fn read_head(&self, entry: &Entry, want: u64) -> Result<Vec<u8>> {
        ensure!(!entry.encrypted_payload, "rpf: entry {}'s bytes are encrypted (payload cipher not supported)", entry.index);
        let size = usize::try_from(entry.size)?;
        match entry.compression {
            Compression::Stored => {
                let mut out = vec![0u8; size.min(usize::try_from(want)?)];
                read_at(&self.file, &mut out, self.start + entry.offset)?;
                Ok(out)
            }
            Compression::Deflate => {
                let stored = self.read_stored(entry)?;
                let mut out = vec![0u8; size];
                let n = darner_hle::modules::dstorage::inflate_raw(&stored, &mut out)
                    .map_err(|e| anyhow!("rpf: entry {}: {e}", entry.index))?;
                ensure!(n == size, "rpf: entry {} inflates to {n} bytes, not {size}", entry.index);
                Ok(out)
            }
            Compression::Chunks { .. } => {
                // The chunks that hold the first `want` bytes, and the stored
                // bytes they span.
                let (mut take, mut produced) = (0usize, 0u64);
                while take < entry.chunks.len() && (produced < want || take == 0) {
                    produced += entry.chunks[take].size;
                    take += 1;
                }
                let chunks = &entry.chunks[..take];
                let span = chunks.last().map_or(0, |c| c.offset + c.read);
                let mut stored = vec![0u8; usize::try_from(span)?];
                read_at(&self.file, &mut stored, self.start + entry.offset)?;
                let mut out = vec![0u8; usize::try_from(produced)?];
                let mut at = 0usize;
                for (i, c) in chunks.iter().enumerate() {
                    let source = &stored[c.offset as usize..(c.offset + c.read) as usize];
                    let dest = &mut out[at..at + c.size as usize];
                    if c.codec == 0 {
                        dest.copy_from_slice(source);
                    } else {
                        let (n, _) = darner_hle::modules::dstorage::decode_on_cpu(0, 0, source, dest)
                            .map_err(|e| anyhow!("rpf: entry {} chunk {i}: {e}", entry.index))?;
                        ensure!(n == dest.len(), "rpf: entry {} chunk {i} inflates to {n} bytes, not {}", entry.index, c.size);
                    }
                    at += c.size as usize;
                }
                Ok(out)
            }
        }
    }
}
