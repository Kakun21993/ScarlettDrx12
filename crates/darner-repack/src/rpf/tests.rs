//! Synthetic archives built here with made-up tables and keys: nothing of
//! the game. The made-up lookup tables put each substituted byte in its own
//! byte of the output word, so the cipher can be inverted to encrypt.

use std::sync::Arc;

use super::cipher::{Cipher, KEY_SUBSTITUTIONS, TABLE_BYTES, TAPS};
use super::*;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
    fn permutation(&mut self) -> [u8; 256] {
        let mut p: [u8; 256] = std::array::from_fn(|i| i as u8);
        for i in (1..256).rev() {
            p.swap(i, (self.next() % (i as u64 + 1)) as usize);
        }
        p
    }
}

fn inverse(p: &[u8]) -> [u8; 256] {
    let mut q = [0u8; 256];
    for (i, &v) in p.iter().enumerate() {
        q[v as usize] = i as u8;
    }
    q
}

/// Made-up material and what it takes to encrypt with it.
struct Material {
    tables: Vec<u8>,
    keys: Vec<Vec<u8>>,
}

impl Material {
    fn new(seed: u64, keys: usize) -> Material {
        let mut rng = Rng(seed);
        let mut tables = Vec::with_capacity(TABLE_BYTES);
        for _ in 0..16 {
            tables.extend_from_slice(&rng.permutation());
        }
        let mut lookup = [[0u32; 256]; 16];
        for taps in TAPS {
            for (slot, &(t, _, _)) in taps.iter().enumerate() {
                let s = rng.permutation();
                lookup[t] = std::array::from_fn(|x| u32::from(s[x]) << (24 - 8 * slot));
            }
        }
        for table in lookup {
            for v in table {
                tables.extend_from_slice(&v.to_le_bytes());
            }
        }
        let keys = (0..keys)
            .map(|_| {
                let mut k = rng.bytes(KEY_SUBSTITUTIONS);
                for _ in 0..16 {
                    k.extend_from_slice(&rng.permutation());
                }
                k
            })
            .collect();
        Material { tables, keys }
    }

    fn cipher(&self) -> Arc<Cipher> {
        let keys: Vec<&[u8]> = self.keys.iter().map(Vec::as_slice).collect();
        Arc::new(Cipher::new(&self.tables, &keys).unwrap())
    }

    fn encrypt_block(&self, key: usize, block: &mut [u8; 16]) {
        let k = &self.keys[key];
        let round: Vec<u32> = (0..60).map(|w| u32::from_le_bytes(k[4 + w * 4..8 + w * 4].try_into().unwrap())).collect();
        let mut s = [0u32; 4];
        for i in 0..16 {
            let v = inverse(&k[KEY_SUBSTITUTIONS + i * 256..KEY_SUBSTITUTIONS + (i + 1) * 256])[block[i] as usize];
            s[(i / 4 + 4 - i % 4) % 4] |= u32::from(v) << (24 - 8 * (i % 4));
        }
        for r in (0..13).rev() {
            let mut before = [0u32; 4];
            for (w, taps) in TAPS.iter().enumerate() {
                let v = s[w] ^ round[4 + r * 4 + w];
                for (slot, &(t, src, shift)) in taps.iter().enumerate() {
                    let at = 0x1000 + t * 0x400;
                    let table: Vec<u8> = (0..256).map(|x| self.tables[at + x * 4 + 3 - slot]).collect();
                    let b = inverse(&table)[((v >> (24 - 8 * slot)) & 255) as usize];
                    before[src] |= u32::from(b) << shift;
                }
            }
            s = before;
        }
        for w in 0..4 {
            let bytes = (s[w] ^ round[w]).to_be_bytes();
            for j in 0..4 {
                let i = 4 * w + j;
                block[i] = inverse(&self.tables[i * 256..(i + 1) * 256])[bytes[j] as usize];
            }
        }
    }

    fn encrypt_cbc(&self, key: usize, iv: [u8; 16], data: &mut [u8]) {
        let mut chain = iv;
        for block in data.chunks_exact_mut(16) {
            let block: &mut [u8; 16] = block.try_into().unwrap();
            for (b, c) in block.iter_mut().zip(chain) {
                *b ^= c;
            }
            self.encrypt_block(key, block);
            chain = *block;
        }
    }
}

/// Bits written LSB first, as deflate wants.
struct Bits {
    out: Vec<u8>,
    bit: u32,
}

impl Bits {
    fn put(&mut self, value: u32, n: u32) {
        for i in 0..n {
            if self.bit == 0 {
                self.out.push(0);
            }
            *self.out.last_mut().unwrap() |= (((value >> i) & 1) as u8) << self.bit;
            self.bit = (self.bit + 1) % 8;
        }
    }
    /// A Huffman code: most significant bit first.
    fn code(&mut self, code: u32, n: u32) {
        self.put(code.reverse_bits() >> (32 - n), n);
    }
}

/// `1 + 258 * runs` bytes of `b'a'` as one fixed-Huffman raw deflate stream.
fn deflate_run(runs: usize) -> (Vec<u8>, Vec<u8>) {
    let mut bits = Bits { out: Vec::new(), bit: 0 };
    bits.put(1, 1);
    bits.put(1, 2);
    bits.code(0x30 + u32::from(b'a'), 8);
    for _ in 0..runs {
        bits.code(0xc5, 8); // length 258
        bits.code(0, 5); // distance 1
    }
    bits.code(0, 7); // end of block
    (bits.out, vec![b'a'; 1 + 258 * runs])
}

/// `data` as a zlib stream of stored blocks.
fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let mut blocks = data.chunks(65535).peekable();
    if data.is_empty() {
        out.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
    }
    while let Some(b) = blocks.next() {
        out.push(u8::from(blocks.peek().is_none()));
        out.extend_from_slice(&(b.len() as u16).to_le_bytes());
        out.extend_from_slice(&(!(b.len() as u16)).to_le_bytes());
        out.extend_from_slice(b);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + u32::from(x)) % 65521;
        b = (b + a) % 65521;
    }
    out.extend_from_slice(&((b << 16) | a).to_be_bytes());
    out
}

fn pad16(v: &mut Vec<u8>) {
    v.resize(v.len().next_multiple_of(16), 0);
}

/// One test entry: what it is and how it is stored.
struct Made {
    kind: Kind,
    data: Vec<u8>,
    system: Option<u64>,
    stored: Vec<u8>,
    /// Chunk map: profile and words.
    map: Option<(u8, Vec<u64>)>,
    compression: Compression,
}

fn entries(rng: &mut Rng) -> Vec<Made> {
    let mut v = Vec::new();
    // A stored file.
    let data = rng.bytes(100);
    let mut stored = data.clone();
    pad16(&mut stored);
    v.push(Made { kind: Kind::File, data, system: None, stored, map: None, compression: Compression::Stored });
    // A raw deflate file.
    let (mut stored, data) = deflate_run(4);
    pad16(&mut stored);
    v.push(Made { kind: Kind::File, data, system: None, stored, map: None, compression: Compression::Deflate });
    // A file of two chunks, zlib and stored (profile 4).
    let (a, b) = (rng.bytes(500), rng.bytes(200));
    let mut stored = zlib_stored(&a);
    let read0 = stored.len() as u64;
    pad16(&mut stored);
    let at1 = stored.len();
    stored.extend_from_slice(&b);
    pad16(&mut stored);
    let word = |size: u64, read: u64, codec: u64| {
        let alloc = read.div_ceil(16);
        size | alloc << 28 | (alloc * 16 - read) << 52 | codec << 56
    };
    let map = vec![word(500, read0, 3), word(200, 200, 0)];
    assert_eq!(at1 as u64, read0.next_multiple_of(16));
    v.push(Made {
        kind: Kind::File,
        data: [a, b].concat(),
        system: None,
        stored,
        map: Some((4, map)),
        compression: Compression::Chunks { profile: 4, count: 2 },
    });
    // A resource: system and graphics parts as two zlib chunks (profile 2).
    let (sys, gfx) = (rng.bytes(256), rng.bytes(512));
    let mut stored = rng.bytes(16);
    let mut map = Vec::new();
    for part in [&sys, &gfx] {
        let z = zlib_stored(part);
        let alloc = (z.len() as u64).div_ceil(16);
        map.push((part.len() as u64 / 16) | (alloc << 32) | ((alloc * 16 - z.len() as u64) << 58) | (3 << 62));
        stored.extend_from_slice(&z);
        pad16(&mut stored);
    }
    v.push(Made {
        kind: Kind::Resource,
        data: [sys, gfx].concat(),
        system: Some(256),
        stored,
        map: Some((2, map)),
        compression: Compression::Chunks { profile: 2, count: 2 },
    });
    // A resource of one zlib chunk (profile 3).
    let data = rng.bytes(4096);
    let mut stored = rng.bytes(16);
    let z = zlib_stored(&data);
    let map = vec![(65536 - 4096) | (65536 - z.len() as u64) << 16 | 3 << 60];
    stored.extend_from_slice(&z);
    pad16(&mut stored);
    v.push(Made {
        kind: Kind::Resource,
        data,
        system: Some(1024),
        stored,
        map: Some((3, map)),
        compression: Compression::Chunks { profile: 3, count: 1 },
    });
    // A nested archive, stored.
    let data = rng.bytes(64);
    v.push(Made { kind: Kind::Archive, stored: data.clone(), data, system: None, map: None, compression: Compression::Stored });
    v
}

/// An archive of `made`: encrypted with key `key` of `m`, or plain.
fn build(made: &[Made], names: &[u64], encrypt: Option<(&Material, usize)>) -> Vec<u8> {
    let rows = made.len();
    let (cells, prefix, span) = if encrypt.is_some() { (4u32, 64u32, 16u32) } else { (0, 0, 0) };
    let anchor = if encrypt.is_some() { (prefix + 32) as usize } else { 0 };
    // Tables: names, files, resources, chunk maps; width 1.
    let files: Vec<usize> = (0..rows).filter(|&i| made[i].kind != Kind::Resource).collect();
    let resources: Vec<usize> = (0..rows).filter(|&i| made[i].kind == Kind::Resource).collect();
    let mapped: Vec<usize> = (0..rows).filter(|&i| made[i].map.is_some()).collect();
    let tables = 4usize;
    let matrix_at = anchor + tables * 24;
    let base = (matrix_at + rows * tables).next_multiple_of(8);
    let (names_at, files_at) = (0usize, rows * 8);
    let resources_at = files_at + files.len() * 24;
    let chunks_at = resources_at + resources.len() * 20;
    let arrays_at = (chunks_at + mapped.len() * 8).next_multiple_of(8);
    let words: usize = mapped.iter().map(|&i| made[i].map.as_ref().unwrap().1.len()).sum();
    let directory_end = (base + arrays_at + words * 8).next_multiple_of(16);
    let index_end = HEADER + directory_end;

    // Entry bytes after the directory.
    let mut offsets = Vec::new();
    let mut body = Vec::new();
    for m in made {
        offsets.push((index_end + body.len()) as u64);
        body.extend_from_slice(&m.stored);
        pad16(&mut body);
    }

    let mut dir = vec![0u8; directory_end];
    if encrypt.is_some() {
        for (i, w) in [1u32, 0, 5, 24, 6, 48].iter().enumerate() {
            dir[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        dir[24..26].copy_from_slice(&7u16.to_le_bytes());
        dir[26..28].copy_from_slice(&1u16.to_le_bytes());
        dir[28..32].copy_from_slice(&(prefix - span).to_le_bytes());
    }
    let descriptors = [
        (NAME_TABLE, rows, names_at, 8u32),
        (FILE_TABLE, files.len(), files_at, 24),
        (RESOURCE_TABLE, resources.len(), resources_at, 20),
        (CHUNK_TABLE, mapped.len(), chunks_at, 8),
    ];
    for (i, &(id, count, offset, record)) in descriptors.iter().enumerate() {
        let at = anchor + i * 24;
        dir[at..at + 8].copy_from_slice(&id.to_le_bytes());
        dir[at + 8..at + 12].copy_from_slice(&(count as u32).to_le_bytes());
        dir[at + 12..at + 16].copy_from_slice(&(offset as u32).to_le_bytes());
        dir[at + 16..at + 20].copy_from_slice(&record.to_le_bytes());
    }
    let mut array = base + arrays_at;
    for row in 0..rows {
        let m = &made[row];
        let index = |list: &[usize]| list.iter().position(|&r| r == row).map_or(0xff, |p| p as u8);
        let at = matrix_at + row * tables;
        dir[at..at + 4].copy_from_slice(&[row as u8, index(&files), index(&resources), index(&mapped)]);
        dir[base + names_at + row * 8..][..8].copy_from_slice(&names[row].to_le_bytes());
        let (offset, stored) = (offsets[row] / 16, m.stored.len() as u64 / 16);
        if m.kind == Kind::Resource {
            let at = base + resources_at + index(&resources) as usize * 20;
            let system = m.system.unwrap();
            // Low flag bits are not part of the sizes.
            let w = [system as u32 | 5, (m.data.len() as u64 - system) as u32 | 3, stored as u32, offset as u32, 2];
            for (i, w) in w.iter().enumerate() {
                dir[at + i * 4..at + i * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
        } else {
            let at = base + files_at + index(&files) as usize * 24;
            let kind = u64::from(m.kind != Kind::Archive);
            let w = [offset | kind << 40, stored, m.data.len() as u64];
            for (i, w) in w.iter().enumerate() {
                dir[at + i * 8..at + i * 8 + 8].copy_from_slice(&w.to_le_bytes());
            }
        }
        if let Some((profile, words)) = &m.map {
            let at = base + chunks_at + index(&mapped) as usize * 8;
            dir[at..at + 4].copy_from_slice(&((array - at) as u32).to_le_bytes());
            dir[at + 4..at + 8].copy_from_slice(&(words.len() as u32 | u32::from(*profile) << 24).to_le_bytes());
            for w in words {
                dir[array..array + 8].copy_from_slice(&w.to_le_bytes());
                array += 8;
            }
        }
    }
    if let Some((m, key)) = encrypt {
        m.encrypt_cbc(key, [0x5a; 16], &mut dir);
    }

    let mut header = [0u8; HEADER];
    header[..4].copy_from_slice(MAGIC);
    let mut put = |at: usize, v: u32| header[at..at + 4].copy_from_slice(&v.to_le_bytes());
    put(4, index_end as u32);
    put(8, index_end as u32);
    put(0x18, cells << 16);
    put(0x1c, prefix);
    put(0x24, rows as u32);
    put(0x2c, 1 | if encrypt.is_some() { 9 << 16 } else { 0 });
    put(0x30, span);
    header[0x20..0x22].copy_from_slice(&(tables as u16).to_le_bytes());
    [&header[..], &dir, &body].concat()
}

fn names(n: usize) -> Vec<u64> {
    let mut rng = Rng(77);
    (0..n).map(|_| rng.next()).collect()
}

fn written(bytes: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.rpf");
    std::fs::write(&path, bytes).unwrap();
    (dir, path)
}

#[test]
fn made_up_cipher_round_trips() {
    let m = Material::new(1, 2);
    let c = m.cipher();
    let mut rng = Rng(9);
    let plain = rng.bytes(64);
    let mut data = plain.clone();
    m.encrypt_cbc(1, [3; 16], &mut data);
    assert_ne!(data, plain);
    c.decrypt_cbc(1, [3; 16], &mut data);
    assert_eq!(data, plain);
}

#[test]
fn directory_round_trips() {
    let m = Material::new(2, 3);
    let made = entries(&mut Rng(5));
    let names = names(made.len());
    let (_dir, path) = written(&build(&made, &names, Some((&m, 2))));
    let a = Archive::open(&path, &m.cipher()).unwrap();
    assert_eq!(a.key, Some((2, 3)));
    assert_eq!(a.entries.len(), made.len());
    for (e, m) in a.entries.iter().zip(&made) {
        assert_eq!(e.kind, m.kind);
        assert_eq!(e.size, m.data.len() as u64);
        assert_eq!(e.stored, m.stored.len() as u64);
        assert_eq!(e.system, m.system);
        assert_eq!(e.compression, m.compression);
        assert_eq!(e.name_hash, Some(names[e.index]));
        assert!(!e.encrypted_payload);
    }
}

#[test]
fn reads_every_entry() {
    let m = Material::new(3, 2);
    let made = entries(&mut Rng(6));
    let (_dir, path) = written(&build(&made, &names(made.len()), Some((&m, 0))));
    let a = Archive::open(&path, &m.cipher()).unwrap();
    for (e, m) in a.entries.iter().zip(&made) {
        assert_eq!(a.read(e).unwrap(), m.data, "entry {}", e.index);
    }
}

#[test]
fn splits_a_resource_in_two_parts() {
    let m = Material::new(4, 1);
    let made = entries(&mut Rng(7));
    let (_dir, path) = written(&build(&made, &names(made.len()), Some((&m, 0))));
    let a = Archive::open(&path, &m.cipher()).unwrap();
    let e = &a.entries[3];
    let bytes = a.read(e).unwrap();
    let (system, graphics) = e.split(&bytes).unwrap();
    assert_eq!(system, &made[3].data[..256]);
    assert_eq!(graphics, &made[3].data[256..]);
    assert_eq!(graphics.len(), 512);
    assert!(a.entries[0].split(&bytes).is_none());
}

#[test]
fn reads_a_head_from_the_first_chunks_only() {
    let m = Material::new(4, 1);
    let made = entries(&mut Rng(8));
    let (_dir, path) = written(&build(&made, &names(made.len()), Some((&m, 0))));
    let a = Archive::open(&path, &m.cipher()).unwrap();
    // The resource's system part is its first chunk: that chunk alone.
    let e = &a.entries[3];
    assert_eq!(a.read_head(e, 256).unwrap(), made[3].data[..256]);
    assert_eq!(a.read_head(e, 0).unwrap(), made[3].data[..256]);
    assert_eq!(a.read_head(e, 257).unwrap(), made[3].data);
    // Stored: the bytes asked for; raw deflate: the whole entry.
    assert_eq!(a.read_head(&a.entries[0], 10).unwrap(), made[0].data[..10]);
    assert_eq!(a.read_head(&a.entries[1], 10).unwrap(), made[1].data);
}

#[test]
fn rejects_a_corrupted_directory_and_foreign_keys() {
    let m = Material::new(5, 2);
    let made = entries(&mut Rng(8));
    let good = build(&made, &names(made.len()), Some((&m, 1)));
    // A byte in the descriptors (directory offset 96 on).
    let mut bad = good.clone();
    bad[HEADER + 100] ^= 0x40;
    let (_d1, path) = written(&bad);
    assert!(Archive::open(&path, &m.cipher()).is_err());
    // The header's tag.
    let mut bad = good.clone();
    bad[0] = b'X';
    let (_d2, path) = written(&bad);
    assert!(Archive::open(&path, &m.cipher()).is_err());
    // Keys of another "build".
    let (_d3, path) = written(&good);
    let err = Archive::open(&path, &Material::new(99, 3).cipher()).unwrap_err();
    assert!(format!("{err:#}").contains("another build"), "{err:#}");
    // No keys at all.
    assert!(Archive::open(&path, &NoKeys).is_err());
}

#[test]
fn reads_a_plain_directory_without_keys() {
    let made = entries(&mut Rng(10));
    let (_dir, path) = written(&build(&made, &names(made.len()), None));
    let a = Archive::open(&path, &NoKeys).unwrap();
    assert_eq!(a.key, None);
    for (e, m) in a.entries.iter().zip(&made) {
        assert_eq!(a.read(e).unwrap(), m.data);
    }
}

#[test]
fn finds_the_material_by_its_shape() {
    let m = Material::new(6, 3);
    let mut rng = Rng(11);
    let mut section = rng.bytes(0x2_0000);
    section[0x1235..0x1235 + TABLE_BYTES].copy_from_slice(&m.tables);
    for (i, k) in m.keys.iter().enumerate() {
        let at = 0x9000 + i * 0x1100 + 7;
        section[at..at + k.len()].copy_from_slice(k);
    }
    let found = Arc::new(exe::find_material(&[&rng.bytes(0x3000), &section]).unwrap());
    assert_eq!(found.key_count(), 3);
    let made = entries(&mut Rng(12));
    let (_dir, path) = written(&build(&made, &names(made.len()), Some((&m, 2))));
    let a = Archive::open(&path, &found).unwrap();
    assert_eq!(a.key, Some((2, 3)));
    assert_eq!(a.read(&a.entries[4]).unwrap(), made[4].data);

    let err = exe::find_material(&[&rng.bytes(0x8000)]).unwrap_err();
    assert!(err.to_string().contains("no directory cipher tables"), "{err}");
}

#[test]
fn opens_a_nested_archive_in_place() {
    let m = Material::new(7, 2);
    let inner_made = entries(&mut Rng(13));
    let inner = build(&inner_made, &names(inner_made.len()), Some((&m, 1)));
    let mut stored = inner.clone();
    pad16(&mut stored);
    let outer_made = vec![Made { kind: Kind::Archive, data: inner, system: None, stored, map: None, compression: Compression::Stored }];
    let (_dir, path) = written(&build(&outer_made, &names(1), Some((&m, 0))));
    let keys = m.cipher();
    let outer = Archive::open(&path, &keys).unwrap();
    let nested = outer.nested(&outer.entries[0], &keys).unwrap();
    assert_eq!(nested.key, Some((1, 2)));
    for (e, m) in nested.entries.iter().zip(&inner_made) {
        assert_eq!(nested.read(e).unwrap(), m.data, "entry {}", e.index);
    }
    assert!(nested.nested(&nested.entries[0], &keys).is_err());
}
