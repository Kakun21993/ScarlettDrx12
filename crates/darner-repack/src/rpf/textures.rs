//! The textures a resource's system part describes: a texture dictionary's
//! descriptors, read far enough for a census (format, size, mips, bytes).
//! Nothing is detiled or converted here.
//!
//! Told apart as gta6-explorer (MIT; see `docs/rpf-third-party.md`) tells
//! them: a texture descriptor is a 0x70-byte record on an 8-byte boundary
//! of the system part with
//! - `+0x08` `u32`: elements allocated (of its format's element size, with
//!   the layout's padding), so its bytes are this times the element size;
//! - `+0x0e` `u16` 8;
//! - `+0x18` `u64`: its pixels' pointer, `0x6000_0000 | offset` into the
//!   resource's graphics part;
//! - `+0x38`, `+0x3a`, `+0x3c` `u16`: width, height, depth or layers;
//!   `+0x3e` shape byte; `+0x3f` DXGI format; `+0x42` mip count.
//!
//! The reference also asks for a readable name; a census has no use for
//! names, so instead every descriptor's pixels must lie inside the
//! resource's graphics part, whose size the archive's record gives.
//!
//! Shape byte 0 is not a texture: such a record (word `0x982` at `+0x10`,
//! height 1, one mip, nearly always format 29) is a typed buffer whose
//! width counts its elements; its allocation is exactly width x 4 bytes and
//! lies apart from its neighbours'. Those are what the first census counted
//! as 134,000 tiny format-29 textures (`graphics.rs` classes them).

/// One texture of a dictionary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Texture {
    /// DXGI format number.
    pub format: u8,
    pub width: u16,
    pub height: u16,
    /// Depth, or layers of an array.
    pub depth: u16,
    pub mips: u8,
    /// Shape byte (`+0x3e`): 0 a typed buffer, 1 a 2D texture or array, 3 a
    /// volume (as the reference reads them).
    pub shape: u8,
    /// Where its allocation starts in the graphics part.
    pub offset: u64,
    /// Bytes of its allocation in the graphics part.
    pub bytes: u64,
}

pub const DESCRIPTOR: usize = 0x70;

/// Bytes per element (a block for BC formats) by DXGI format number; `None`
/// for formats without a fixed element. The same table as
/// `darner_formats::texture::format`, kept here so the converter's crate
/// does not take the formats crate (and its lock entry) for nine lines.
pub(super) const fn element_bytes(dxgi: u8) -> Option<u64> {
    Some(match dxgi {
        1..=4 => 16,
        9..=18 => 8,
        19..=47 | 67 | 87..=93 | 116 | 117 | 189 | 191 => 4,
        48..=59 | 85 | 86 | 115 | 118..=120 => 2,
        60..=65 | 190 => 1,
        70..=72 | 79..=81 => 8,
        73..=78 | 82..=84 | 94..=99 => 16,
        _ => return None,
    })
}

const fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

/// The descriptor at `at` of `system`, if it is one whose pixels lie in
/// `graphics` bytes.
pub(super) fn descriptor(system: &[u8], at: usize, graphics: u64) -> Option<Texture> {
    let d = system.get(at..at + DESCRIPTOR)?;
    let pointer = u64::from_le_bytes(d[0x18..0x20].try_into().unwrap());
    if u16_at(d, 0x0e) != 8 || pointer >> 28 != 6 {
        return None;
    }
    let (width, height, depth) = (u16_at(d, 0x38), u16_at(d, 0x3a), u16_at(d, 0x3c));
    let (format, mips) = (d[0x3f], d[0x42]);
    let elements = u64::from(u32::from_le_bytes(d[8..12].try_into().unwrap()));
    let bytes = elements * element_bytes(format)?;
    let offset = pointer & 0x0fff_ffff;
    let shaped = width > 0 && height > 0 && (1..=256).contains(&depth) && (1..=15).contains(&mips);
    (shaped && bytes > 0 && offset + bytes <= graphics).then_some(Texture { format, width, height, depth, mips, shape: d[0x3e], offset, bytes })
}

/// Every texture descriptor in a resource's system part whose pixels lie in
/// its `graphics` bytes.
#[must_use]
pub fn scan(system: &[u8], graphics: u64) -> Vec<Texture> {
    let mut found = Vec::new();
    let mut at = 0;
    while at + DESCRIPTOR <= system.len() {
        match descriptor(system, at, graphics) {
            Some(t) => {
                found.push(t);
                at += DESCRIPTOR;
            }
            None => at += 8,
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A made-up descriptor.
    fn put(system: &mut [u8], at: usize, format: u8, size: (u16, u16), mips: u8, elements: u32, offset: u64) {
        let d = &mut system[at..at + DESCRIPTOR];
        d[8..12].copy_from_slice(&elements.to_le_bytes());
        d[0x0e..0x10].copy_from_slice(&8u16.to_le_bytes());
        d[0x18..0x20].copy_from_slice(&(0x6000_0000 | offset).to_le_bytes());
        d[0x38..0x3a].copy_from_slice(&size.0.to_le_bytes());
        d[0x3a..0x3c].copy_from_slice(&size.1.to_le_bytes());
        d[0x3c..0x3e].copy_from_slice(&1u16.to_le_bytes());
        d[0x3e] = 1;
        d[0x3f] = format;
        d[0x42] = mips;
    }

    #[test]
    fn finds_descriptors_whose_pixels_fit() {
        let mut system = vec![0u8; 0x400];
        // BC1 (8-byte blocks) 256x128, 9 mips; BC7 (16) 64x64, 7 mips after it.
        put(&mut system, 0x40, 71, (256, 128), 9, 2816, 0);
        put(&mut system, 0xb0, 98, (64, 64), 7, 512, 0x6000);
        let found = scan(&system, 0x8000);
        assert_eq!(found.len(), 2);
        assert_eq!(
            found[0],
            Texture { format: 71, width: 256, height: 128, depth: 1, mips: 9, shape: 1, offset: 0, bytes: 2816 * 8 }
        );
        assert_eq!(found[1].offset, 0x6000);
        assert_eq!(found[1].bytes, 512 * 16);
        // A graphics part too small for the second: only the first is taken.
        assert_eq!(scan(&system, 0x6000).len(), 1);
    }

    #[test]
    fn refuses_what_is_not_a_descriptor() {
        let mut system = vec![0u8; 0x200];
        put(&mut system, 0x40, 71, (256, 256), 9, 100, 0);
        system[0x40 + 0x18 + 3] = 0x50; // a system pointer, not a graphics one
        assert!(scan(&system, 1 << 20).is_empty());
        put(&mut system, 0x40, 200, (256, 256), 9, 100, 0); // no element size
        assert!(scan(&system, 1 << 20).is_empty());
        put(&mut system, 0x40, 71, (256, 256), 0, 100, 0); // no mips
        assert!(scan(&system, 1 << 20).is_empty());
        put(&mut system, 0x40, 71, (0, 256), 1, 100, 0); // no width
        assert!(scan(&system, 1 << 20).is_empty());
    }
}
