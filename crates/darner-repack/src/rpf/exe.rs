//! The directory cipher's tables and keys found in the user's own game
//! executable at run time ([`GameExe`]). Nothing about them is in this
//! repository: no bytes, no hashes of them, no offsets. They are found by
//! their shape alone (`cipher.rs`), in the executable's initialized data
//! sections (`.rdata`, `.data`), and kept in memory only.
//!
//! - The tables: the places where 16 byte permutations of 256 bytes follow
//!   one another and are followed by 16 lookup tables of the right algebraic
//!   shape ([`super::cipher::tables_valid`]). The game's executable has more
//!   than one (the payload cipher's tables have the same shape), so every
//!   one is a candidate, tried with every key.
//! - The keys: every other place where 16 byte permutations follow one
//!   another; the key starts `KEY_SUBSTITUTIONS` bytes before them. Which of
//!   these an archive uses is found when it is opened, by the directory that
//!   one of them, and only one, decrypts into a valid table set. A false
//!   candidate costs a trial and nothing else.
//!
//! gta6-explorer (MIT) finds the tables by the same shape check, and its keys
//! at offsets fixed for one build; searching for the keys by shape too lets
//! another build of the same format work without a change here.

use std::fs::File;
use std::os::windows::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result, anyhow, bail};

use super::KeySource;
use super::cipher::{Cipher, KEY_BYTES, KEY_SUBSTITUTIONS, TABLE_BYTES, tables_valid};

/// Data sections larger than this are not read (none of the game's is near).
const MAX_SECTION: usize = 256 << 20;
/// Table sets and keys tried at most: bounds on the trials per archive.
const MAX_TABLE_SETS: usize = 16;
const MAX_KEYS: usize = 256;

/// The keys of the game executable at `path`, found on first use and kept
/// for the life of this value.
pub struct GameExe {
    path: PathBuf,
    cipher: OnceLock<Result<Arc<Cipher>, String>>,
}

impl GameExe {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into(), cipher: OnceLock::new() }
    }
}

impl KeySource for GameExe {
    fn cipher(&self) -> Result<Arc<Cipher>> {
        self.cipher
            .get_or_init(|| from_executable(&self.path).map(Arc::new).map_err(|e| format!("{e:#}")))
            .clone()
            .map_err(|e| anyhow!(e))
    }
}

/// The initialized data sections of the PE image in `file`: (file offset, bytes).
fn data_sections(file: &File, len: u64) -> Result<Vec<(u64, usize)>> {
    let mut dos = [0u8; 64];
    file.seek_read(&mut dos, 0).context("reading the DOS header")?;
    if &dos[..2] != b"MZ" {
        bail!("not a PE executable");
    }
    let pe = u64::from(u32::from_le_bytes(dos[60..64].try_into().unwrap()));
    let mut coff = [0u8; 24];
    if pe + 24 > len || file.seek_read(&mut coff, pe)? != 24 || &coff[..4] != b"PE\0\0" {
        bail!("not a PE executable");
    }
    let machine = u16::from_le_bytes([coff[4], coff[5]]);
    let count = u16::from_le_bytes([coff[6], coff[7]]) as usize;
    let optional = u64::from(u16::from_le_bytes([coff[20], coff[21]]));
    if machine != 0x8664 || !(1..=96).contains(&count) {
        bail!("not an x64 executable");
    }
    let mut headers = vec![0u8; count * 40];
    let at = pe + 24 + optional;
    if at + headers.len() as u64 > len {
        bail!("the section table lies outside the file");
    }
    file.seek_read(&mut headers, at)?;
    let mut sections = Vec::new();
    for h in headers.as_chunks::<40>().0 {
        let name = &h[..8];
        let size = u64::from(u32::from_le_bytes(h[16..20].try_into().unwrap()));
        let offset = u64::from(u32::from_le_bytes(h[20..24].try_into().unwrap()));
        let flags = u32::from_le_bytes(h[36..40].try_into().unwrap());
        let initialized_data = flags & 0x40 != 0 && flags & 0x2000_0000 == 0;
        if !(name.starts_with(b".rdata\0") || name.starts_with(b".data\0")) || !initialized_data {
            continue;
        }
        if size as usize > MAX_SECTION || offset + size > len {
            bail!("a data section lies outside the file or is too large");
        }
        sections.push((offset, size as usize));
    }
    if sections.is_empty() {
        bail!("no initialized data sections");
    }
    Ok(sections)
}

/// Bit `p` set where `data[p..p + 256]` holds each byte value once.
fn permutation_windows(data: &[u8]) -> Vec<u64> {
    let mut bits = vec![0u64; data.len().div_ceil(64)];
    if data.len() < 256 {
        return bits;
    }
    let mut counts = [0u32; 256];
    let mut repeats = 0u32;
    for &b in &data[..256] {
        counts[b as usize] += 1;
        if counts[b as usize] > 1 {
            repeats += 1;
        }
    }
    for p in 0..=data.len() - 256 {
        if repeats == 0 {
            bits[p / 64] |= 1 << (p % 64);
        }
        if p + 256 == data.len() {
            break;
        }
        let (old, new) = (data[p] as usize, data[p + 256] as usize);
        if counts[old] > 1 {
            repeats -= 1;
        }
        counts[old] -= 1;
        if counts[new] > 0 {
            repeats += 1;
        }
        counts[new] += 1;
    }
    bits
}

/// Offsets in `data` where 16 permutations of 256 bytes follow one another.
fn permutation_runs(data: &[u8]) -> Vec<usize> {
    let bits = permutation_windows(data);
    let set = |p: usize| bits[p / 64] >> (p % 64) & 1 != 0;
    (0..data.len().saturating_sub(0x1000 - 1)).filter(|&p| set(p) && (1..16).all(|i| set(p + i * 256))).collect()
}

/// The tables and key candidates in `sections` (each a data section's bytes).
pub fn find_material(sections: &[&[u8]]) -> Result<Cipher> {
    let mut tables: Vec<(usize, usize)> = Vec::new();
    let mut runs = Vec::new();
    for (s, data) in sections.iter().enumerate() {
        for p in permutation_runs(data) {
            if p + TABLE_BYTES <= data.len() && tables_valid(&data[p..p + TABLE_BYTES]) {
                tables.push((s, p));
            }
            runs.push((s, p));
        }
    }
    if tables.is_empty() {
        bail!(
            "no directory cipher tables found: not the game's executable, or a build whose archives this reader does not know"
        );
    }
    if tables.len() > MAX_TABLE_SETS {
        bail!("{} places look like cipher tables; refusing to guess", tables.len());
    }
    let in_tables = |s: usize, p: usize| tables.iter().any(|&(ts, tp)| s == ts && p < tp + TABLE_BYTES && p + 0x1000 > tp);
    let keys: Vec<&[u8]> = runs
        .iter()
        .filter(|&&(s, p)| !in_tables(s, p))
        .filter_map(|&(s, p)| {
            let start = p.checked_sub(KEY_SUBSTITUTIONS)?;
            sections[s].get(start..start + KEY_BYTES)
        })
        .collect();
    if keys.is_empty() {
        bail!("the directory cipher tables were found but no directory keys");
    }
    if keys.len() > MAX_KEYS {
        bail!("{} places look like directory keys; refusing to try them all", keys.len());
    }
    let sets: Vec<&[u8]> = tables.iter().map(|&(s, p)| &sections[s][p..p + TABLE_BYTES]).collect();
    Cipher::with_sets(&sets, &keys)
}

/// The cipher from the executable at `path` (module comment).
pub fn from_executable(path: &Path) -> Result<Cipher> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let len = file.metadata()?.len();
    let what = || format!("{}: looking for the directory keys", path.display());
    let sections = data_sections(&file, len).with_context(what)?;
    let mut bytes = Vec::with_capacity(sections.len());
    for &(offset, size) in &sections {
        let mut data = vec![0u8; size];
        let mut done = 0;
        while done < size {
            let n = file.seek_read(&mut data[done..], offset + done as u64).with_context(what)?;
            if n == 0 {
                bail!("{}: a data section ends early", path.display());
            }
            done += n;
        }
        bytes.push(data);
    }
    let views: Vec<&[u8]> = bytes.iter().map(Vec::as_slice).collect();
    find_material(&views).with_context(what)
}
