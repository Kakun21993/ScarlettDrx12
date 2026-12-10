//! What a resource's graphics part holds, read from its system part alone
//! (the census never inflates graphics parts). Learned from samples of the
//! game's archives by statistics over many entries (which offsets hold
//! `0x6xxxxxxx` graphics pointers, what lies before them, whether the sizes
//! the records give tile the graphics part); no layout is the game's own
//! text, and the field meanings below are inferences, with their evidence.
//!
//! Two shapes cover nearly all graphics bytes (`rpf-census` over the whole
//! game, 2026-12-07: 97.6 % of 240 GiB classed; most of the rest is the
//! padding at the end of acceleration-structure parts). Textures are 0.6 %
//! of them: the game streams its textures from the `.ttpf` pools beside
//! the archives, not from resources.
//!
//! - **Ray-tracing acceleration structures** (resource kind bytes 15 and
//!   17): a 208-byte (or longer) system part with
//!   - `+0x10` `u32` n, the count of structures;
//!   - `+0x18` system pointer to n 8-byte records, each a `u32` of bytes
//!     (256-aligned) at its start;
//!   - `+0x20` `u64` `0x6000_0000`: the graphics part's start;
//!   - `+0x38` system pointer `0x5000_0050`: n 3x4 float transforms there;
//!   - `+0x40` a 64-bit hash.
//!
//!   The graphics part is the n structures back to back, each as large as
//!   its record says. Each starts as a serialized D3D12 acceleration
//!   structure does: a 32-byte driver identifier (all zero here), then
//!   `u64` serialized size, `u64` deserialized size (always 256 less), `u64`
//!   count of bottom-level pointers (always 0: bottom-level structures);
//!   the record's size is the serialized size rounded up to 256. Checked on
//!   every sample (500 of kind 15, all of 30 whole kind-15 and kind-17
//!   entries). Their layout below that header is the console's: a PC card
//!   cannot use it, so these are rebuilt from geometry, not converted.
//! - **GPU resource records** (kinds 2, 3, 4 and others): a record on an
//!   8-byte boundary with `+0x08` `u32` elements, `+0x0c` `u16` 4 (asked of
//!   the mesh buffers only; texture descriptors are taken as before), `+0x0e`
//!   `u16` 8 or 9, `+0x10` `u32` a word that tells them apart, `+0x18` the
//!   graphics pointer `0x6000_0000 | offset`:
//!   - version 9, word `0x1601`: vertex data. Bytes = elements x 4 (the gap
//!     to the next allocation is exactly that in 96 % of samples, padding
//!     in the rest). Its start is a table of `u32`s, a byte offset with a
//!     format code in the low byte per attribute stream, then the streams
//!     (structure of arrays); paired one to one with the next class.
//!   - version 8, word `0x1380`: the mesh's second buffer (indices or
//!     meshlet tables: small, a header of counts at its start). Bytes =
//!     elements x 4.
//!   - version 8, any other word: a texture descriptor (`textures.rs`),
//!     or, with shape byte 0, a typed buffer (word `0x982`, width x 1,
//!     format 29; `textures.rs` says why).
//!
//!   Kinds 2, 3 and 4 are models: kind 2's header holds bounds and LOD
//!   distances, kind 4's a hash-keyed dictionary of them, kind 3 another
//!   model container; nearly all their graphics bytes are these buffers.
//! - Kind 73 starts with `0DRP` at `+0x10` (version `u32` at `+0x14`), the
//!   self-describing structure data the reference reads in its animation
//!   tools: its graphics part is that data's, not a texture or mesh; it is
//!   classed as such without being parsed.

use super::textures::{self, Texture};

/// What a stretch of a graphics part is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Class {
    /// A serialized ray-tracing acceleration structure (console layout).
    Blas,
    /// Vertex streams of a mesh (record version 9).
    Vertices,
    /// A mesh's second buffer (record version 8, word `0x1380`).
    MeshTable,
    /// A typed buffer (texture descriptor shape 0).
    Buffer,
    /// A texture's allocation: all its mips and layers.
    Texture,
    /// `0DRP` structure data's graphics part, not parsed.
    Structured,
}

pub const CLASSES: [Class; 6] = [Class::Blas, Class::Vertices, Class::MeshTable, Class::Buffer, Class::Texture, Class::Structured];

impl Class {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Blas => "accel",
            Self::Vertices => "vertices",
            Self::MeshTable => "mesh 2nd",
            Self::Buffer => "buffers",
            Self::Texture => "textures",
            Self::Structured => "0DRP",
        }
    }
}

/// One allocation in a graphics part.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Part {
    pub class: Class,
    pub offset: u64,
    pub bytes: u64,
    /// A texture's or typed buffer's description.
    pub texture: Option<Texture>,
    /// The record's version and word (`+0x0e`, `+0x10`); 0 for whole-part
    /// classes.
    pub version: u16,
    pub word: u32,
}

const fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

const SYSTEM: u64 = 0x5000_0000;
const GRAPHICS: u64 = 0x6000_0000;
/// Acceleration structures in one resource at most (a bound on work).
const MAX_STRUCTURES: usize = 4096;

/// The acceleration structures of a kind-15/17 shaped system part, if it is
/// one and their sizes fit the graphics part.
fn structures(system: &[u8], graphics: u64) -> Option<Vec<Part>> {
    if system.len() < 0x50 || u64_at(system, 0x20) != GRAPHICS || u64_at(system, 0x38) != SYSTEM | 0x50 {
        return None;
    }
    let n = u32_at(system, 0x10) as usize;
    let records = u64_at(system, 0x18);
    if !(1..=MAX_STRUCTURES).contains(&n) || records >> 28 != SYSTEM >> 28 {
        return None;
    }
    let at = (records & 0x0fff_ffff) as usize;
    if at.checked_add(8 * n).is_none_or(|end| end > system.len()) {
        return None;
    }
    let mut parts = Vec::with_capacity(n);
    let mut offset = 0u64;
    for i in 0..n {
        let bytes = u64::from(u32_at(system, at + 8 * i));
        if bytes == 0 || !bytes.is_multiple_of(256) || offset + bytes > graphics {
            return None;
        }
        parts.push(Part { class: Class::Blas, offset, bytes, texture: None, version: 0, word: 0 });
        offset += bytes;
    }
    Some(parts)
}

/// The resource record at `at`, if one whose allocation lies in `graphics`.
fn record(system: &[u8], at: usize, graphics: u64) -> Option<Part> {
    let d = system.get(at..at + 0x20)?;
    let (tag, version, word) = (u16_at(d, 0x0c), u16_at(d, 0x0e), u32_at(d, 0x10));
    let pointer = u64_at(d, 0x18);
    if pointer >> 28 != GRAPHICS >> 28 {
        return None;
    }
    let offset = pointer & 0x0fff_ffff;
    let elements = u64::from(u32_at(d, 0x08));
    let geometry = |class| {
        let bytes = elements * 4;
        (tag == 4 && bytes > 0 && offset + bytes <= graphics).then_some(Part { class, offset, bytes, texture: None, version, word })
    };
    match (version, word) {
        (9, _) => geometry(Class::Vertices),
        (8, 0x1380) => geometry(Class::MeshTable),
        (8, _) => {
            let t = textures::descriptor(system, at, graphics)?;
            let class = if t.shape == 0 { Class::Buffer } else { Class::Texture };
            Some(Part { class, offset: t.offset, bytes: t.bytes, texture: Some(t), version, word })
        }
        _ => None,
    }
}

/// Every allocation of a resource's graphics part (`graphics` bytes) that
/// its `system` part describes, in the order found.
#[must_use]
pub fn parts(system: &[u8], graphics: u64) -> Vec<Part> {
    if graphics == 0 {
        return Vec::new();
    }
    if let Some(p) = structures(system, graphics) {
        return p;
    }
    if system.get(0x10..0x14) == Some(b"0DRP") {
        return vec![Part { class: Class::Structured, offset: 0, bytes: graphics, texture: None, version: 0, word: 0 }];
    }
    let mut found = Vec::new();
    let mut at = 0;
    while at + 0x20 <= system.len() {
        match record(system, at, graphics) {
            Some(p) => {
                found.push(p);
                // The next record starts past this one's pointer at least.
                at += 0x20;
            }
            None => at += 8,
        }
    }
    found
}

/// How much of a graphics part its parts cover.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cover {
    /// Bytes inside at least one part.
    pub covered: u64,
    /// Bytes inside two or more parts (counted once per extra part).
    pub overlap: u64,
}

#[must_use]
pub fn cover(parts: &[Part]) -> Cover {
    let mut spans: Vec<(u64, u64)> = parts.iter().map(|p| (p.offset, p.offset + p.bytes)).collect();
    spans.sort_unstable();
    let mut c = Cover::default();
    let mut end = 0u64;
    for (start, stop) in spans {
        c.covered += stop.saturating_sub(start.max(end));
        c.overlap += stop.min(end).saturating_sub(start);
        end = end.max(stop);
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put32(b: &mut [u8], at: usize, v: u32) {
        b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn put64(b: &mut [u8], at: usize, v: u64) {
        b[at..at + 8].copy_from_slice(&v.to_le_bytes());
    }

    /// A made-up resource record.
    fn put_record(b: &mut [u8], at: usize, version: u16, word: u32, elements: u32, offset: u64) {
        put32(b, at + 8, elements);
        b[at + 0x0c..at + 0x0e].copy_from_slice(&4u16.to_le_bytes());
        b[at + 0x0e..at + 0x10].copy_from_slice(&version.to_le_bytes());
        put32(b, at + 0x10, word);
        put64(b, at + 0x18, GRAPHICS | offset);
    }

    /// A made-up acceleration-structure header with structures of `sizes`.
    fn structures_header(sizes: &[u32]) -> Vec<u8> {
        let mut b = vec![0u8; 0x80 + 0x30 * sizes.len() + 8 * sizes.len()];
        let records = 0x50 + 0x30 * sizes.len();
        put32(&mut b, 0x10, sizes.len() as u32);
        put64(&mut b, 0x18, SYSTEM | records as u64);
        put64(&mut b, 0x20, GRAPHICS);
        put64(&mut b, 0x38, SYSTEM | 0x50);
        for (i, s) in sizes.iter().enumerate() {
            put32(&mut b, records + 8 * i, *s);
        }
        b
    }

    #[test]
    fn reads_acceleration_structures() {
        let system = structures_header(&[0x1600, 0x400]);
        let p = parts(&system, 0x2000);
        assert_eq!(p.len(), 2);
        assert_eq!((p[0].class, p[0].offset, p[0].bytes), (Class::Blas, 0, 0x1600));
        assert_eq!((p[1].offset, p[1].bytes), (0x1600, 0x400));
        assert_eq!(cover(&p), Cover { covered: 0x1a00, overlap: 0 });
        // Larger than the graphics part, or not 256-aligned: not taken.
        assert!(parts(&system, 0x1800).iter().all(|p| p.class != Class::Blas));
        assert!(parts(&structures_header(&[0x1610]), 0x2000).is_empty());
    }

    #[test]
    fn classes_mesh_buffers_and_typed_buffers() {
        let mut system = vec![0u8; 0x300];
        put_record(&mut system, 0x40, 9, 0x1601, 318, 0x1000);
        put_record(&mut system, 0xa0, 8, 0x1380, 48, 0x1500);
        // A typed buffer: a descriptor with shape 0, 13 x 1, format 29.
        put_record(&mut system, 0x100, 8, 0x982, 13, 0x1600);
        system[0x100 + 0x38] = 13;
        system[0x100 + 0x3a] = 1;
        system[0x100 + 0x3c] = 1;
        system[0x100 + 0x3f] = 29;
        system[0x100 + 0x42] = 1;
        // A 64x64 BC1 texture with 7 mips (shape 1).
        put_record(&mut system, 0x180, 8, 0x980, 344, 0x2000);
        system[0x180 + 0x38] = 64;
        system[0x180 + 0x3a] = 64;
        system[0x180 + 0x3c] = 1;
        system[0x180 + 0x3e] = 1;
        system[0x180 + 0x3f] = 71;
        system[0x180 + 0x42] = 7;
        let p = parts(&system, 0x3000);
        let got: Vec<(Class, u64, u64)> = p.iter().map(|p| (p.class, p.offset, p.bytes)).collect();
        assert_eq!(
            got,
            vec![
                (Class::Vertices, 0x1000, 318 * 4),
                (Class::MeshTable, 0x1500, 48 * 4),
                (Class::Buffer, 0x1600, 13 * 4),
                (Class::Texture, 0x2000, 344 * 8),
            ]
        );
        assert_eq!(p[3].texture.map(|t| (t.width, t.mips, t.format)), Some((64, 7, 71)));
        // A pointer past the graphics part is no allocation of it.
        assert_eq!(parts(&system, 0x1200).len(), 0);
    }

    #[test]
    fn refuses_records_of_other_shapes() {
        let mut system = vec![0u8; 0x100];
        put_record(&mut system, 0x40, 9, 0x1601, 16, 0);
        system[0x4c] = 5; // not tag 4
        assert!(parts(&system, 0x1000).is_empty());
        put_record(&mut system, 0x40, 7, 0x1601, 16, 0); // unknown version
        assert!(parts(&system, 0x1000).is_empty());
        put_record(&mut system, 0x40, 9, 0x1601, 0, 0); // no elements
        assert!(parts(&system, 0x1000).is_empty());
        // No graphics part: nothing, whatever the system part says.
        put_record(&mut system, 0x40, 9, 0x1601, 16, 0);
        assert!(parts(&system, 0).is_empty());
    }

    #[test]
    fn structure_data_takes_its_whole_graphics_part() {
        let mut system = vec![0u8; 0x40];
        system[0x10..0x14].copy_from_slice(b"0DRP");
        assert_eq!(parts(&system, 0x900), vec![Part { class: Class::Structured, offset: 0, bytes: 0x900, texture: None, version: 0, word: 0 }]);
    }

    #[test]
    fn cover_counts_overlap_once() {
        let p = |offset, bytes| Part { class: Class::Vertices, offset, bytes, texture: None, version: 9, word: 0 };
        assert_eq!(cover(&[p(0, 100), p(50, 100), p(300, 10)]), Cover { covered: 160, overlap: 50 });
        assert_eq!(cover(&[p(0, 100), p(10, 20)]), Cover { covered: 100, overlap: 20 });
    }
}
