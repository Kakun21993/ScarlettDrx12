//! The block cipher of an `.rpf` archive's directory: sixteen input
//! substitutions, a whitening key, thirteen table rounds and sixteen output
//! substitutions per key, chained as CBC. The algorithm (the round taps and
//! the order of the stages) follows gta6-explorer's `rpf9_crypto.py`, which
//! adapts forge9's `src/rpf9/crypto.rs` (both MIT; notices in
//! `docs/rpf-third-party.md`).
//!
//! Only the algorithm is here. The tables (`TABLE_BYTES`: 16 input
//! substitutions of 256 bytes, then 16 lookup tables of 256 `u32`) and the
//! keys (`KEY_BYTES` each: 4 bytes, 60 round words, 16 output substitutions)
//! come from a [`super::KeySource`] at run time and stay in memory.
//!
//! What a valid set looks like is checked without knowing it
//! ([`tables_valid`]): every substitution is a byte permutation; every lookup
//! table holds 256 distinct words whose differences span 8 bits over GF(2);
//! the four tables that feed one output word span all 32 bits together.

use anyhow::{Result, bail};

/// Bytes of the shared tables.
pub const TABLE_BYTES: usize = 0x5000;
/// Bytes of one key: a word, 60 round words, 16 output substitutions.
pub const KEY_BYTES: usize = 0x10F4;
/// Where a key's output substitutions start.
pub const KEY_SUBSTITUTIONS: usize = 0xF4;
const ROUNDS: usize = 13;

/// Per output word of a round: (lookup table, input word, shift of the byte).
/// Part of the algorithm, not of the key material.
pub const TAPS: [[(usize, usize, u32); 4]; 4] = [
    [(10, 2, 8), (13, 3, 16), (0, 0, 24), (7, 1, 0)],
    [(1, 0, 16), (14, 3, 8), (4, 1, 24), (11, 2, 0)],
    [(5, 1, 16), (2, 0, 8), (8, 2, 24), (15, 3, 0)],
    [(9, 2, 16), (6, 1, 8), (12, 3, 24), (3, 0, 0)],
];

/// One key: its round words and output substitutions.
struct Schedule {
    round: [u32; 60],
    out: Box<[u8; 0x1000]>,
}

/// One set of shared tables.
struct Tables {
    input: Box<[u8; 0x1000]>,
    lookup: Box<[[u32; 256]; 16]>,
}

/// Every candidate table set and key. The executable holds more than one
/// set of the tables' shape (the payload cipher's too), so a candidate is a
/// (table set, key) pair, numbered set-major; which one an archive uses is
/// found by trying them (`super::Archive::open`).
pub struct Cipher {
    sets: Vec<Tables>,
    keys: Vec<Schedule>,
}

impl std::fmt::Debug for Cipher {
    // Never the material itself.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cipher").field("table_sets", &self.sets.len()).field("keys", &self.keys.len()).finish_non_exhaustive()
    }
}

/// Whether `bytes` (256 of them) hold each byte value once.
pub fn is_permutation(bytes: &[u8]) -> bool {
    let mut seen = [false; 256];
    bytes.len() == 256 && bytes.iter().all(|&b| !std::mem::replace(&mut seen[b as usize], true))
}

/// The rank over GF(2) of `values`.
fn rank(values: impl IntoIterator<Item = u32>) -> u32 {
    let mut pivots = [0u32; 32];
    let mut n = 0;
    for mut v in values {
        while v != 0 {
            let bit = 31 - v.leading_zeros() as usize;
            if pivots[bit] == 0 {
                pivots[bit] = v;
                n += 1;
                break;
            }
            v ^= pivots[bit];
        }
    }
    n
}

fn lookup_table(tables: &[u8], index: usize) -> [u32; 256] {
    let at = 0x1000 + index * 0x400;
    std::array::from_fn(|i| u32::from_le_bytes(tables[at + i * 4..at + i * 4 + 4].try_into().unwrap()))
}

/// Whether `tables` has the shape of the cipher's tables (module comment);
/// identifies them without containing them.
pub fn tables_valid(tables: &[u8]) -> bool {
    if tables.len() != TABLE_BYTES || !tables[..0x1000].chunks(256).all(is_permutation) {
        return false;
    }
    let mut deltas = Vec::with_capacity(16);
    for t in 0..16 {
        let table = lookup_table(tables, t);
        let mut sorted = table;
        sorted.sort_unstable();
        if sorted.windows(2).any(|w| w[0] == w[1]) {
            return false;
        }
        let delta: Vec<u32> = table.iter().map(|v| v ^ table[0]).collect();
        if rank(delta.iter().copied()) != 8 {
            return false;
        }
        deltas.push(delta);
    }
    TAPS.iter().all(|taps| rank(taps.iter().flat_map(|&(t, _, _)| deltas[t].iter().copied())) == 32)
}

/// Whether `key` (`KEY_BYTES`) has a key's shape: 16 output permutations.
pub fn key_valid(key: &[u8]) -> bool {
    key.len() == KEY_BYTES && key[KEY_SUBSTITUTIONS..].chunks(256).all(is_permutation)
}

impl Cipher {
    /// The cipher from `tables` and `keys`, each checked for its shape.
    pub fn new(tables: &[u8], keys: &[&[u8]]) -> Result<Self> {
        Self::with_sets(&[tables], keys)
    }

    /// The cipher from several candidate table sets and `keys`.
    pub fn with_sets(sets: &[&[u8]], keys: &[&[u8]]) -> Result<Self> {
        if sets.is_empty() || !sets.iter().all(|t| tables_valid(t)) {
            bail!("rpf: the cipher tables do not have the expected shape");
        }
        if keys.is_empty() {
            bail!("rpf: no directory keys");
        }
        let mut schedules = Vec::with_capacity(keys.len());
        for (i, key) in keys.iter().enumerate() {
            if !key_valid(key) {
                bail!("rpf: directory key {i} does not have the expected shape");
            }
            schedules.push(Schedule {
                round: std::array::from_fn(|w| u32::from_le_bytes(key[4 + w * 4..8 + w * 4].try_into().unwrap())),
                out: Box::new(key[KEY_SUBSTITUTIONS..].try_into().unwrap()),
            });
        }
        let sets = sets
            .iter()
            .map(|t| Tables {
                input: Box::new(t[..0x1000].try_into().unwrap()),
                lookup: Box::new(std::array::from_fn(|i| lookup_table(t, i))),
            })
            .collect();
        Ok(Self { sets, keys: schedules })
    }

    /// How many (table set, key) candidates there are to try.
    #[must_use]
    pub const fn key_count(&self) -> usize {
        self.sets.len() * self.keys.len()
    }

    /// One block decrypted with candidate `key` ([`Cipher::key_count`]).
    pub fn decrypt_block(&self, key: usize, block: &mut [u8; 16]) {
        let tables = &self.sets[key / self.keys.len()];
        let k = &self.keys[key % self.keys.len()];
        let mut s: [u32; 4] = std::array::from_fn(|w| {
            let b = |i: usize| tables.input[i * 256 + block[i] as usize];
            u32::from_be_bytes([b(4 * w), b(4 * w + 1), b(4 * w + 2), b(4 * w + 3)]) ^ k.round[w]
        });
        for r in 0..ROUNDS {
            s = std::array::from_fn(|w| {
                TAPS[w].iter().fold(k.round[4 + r * 4 + w], |v, &(t, src, shift)| {
                    v ^ tables.lookup[t][((s[src] >> shift) & 255) as usize]
                })
            });
        }
        // The output substitutions also undo the last round's row order.
        for (i, b) in block.iter_mut().enumerate() {
            let word = s[(i / 4 + 4 - i % 4) % 4];
            *b = k.out[i * 256 + ((word >> (24 - 8 * (i % 4))) & 255) as usize];
        }
    }

    /// `data` (whole blocks) decrypted in place as CBC with key `key`;
    /// `chain` is the ciphertext block before `data` (or the IV).
    pub fn decrypt_cbc(&self, key: usize, mut chain: [u8; 16], data: &mut [u8]) {
        debug_assert!(data.len().is_multiple_of(16));
        for block in data.as_chunks_mut::<16>().0 {
            let block: &mut [u8; 16] = block.try_into().unwrap();
            let cipher = *block;
            self.decrypt_block(key, block);
            for (b, c) in block.iter_mut().zip(chain) {
                *b ^= c;
            }
            chain = cipher;
        }
    }
}
