//! Checks on the mip handles' copies ([`super::mipsend`]), with the mip streaming replacements
//! placed only (`crate::mips::installed`: nothing here runs otherwise), and their counts, said
//! once a second while any moved.
//!
//! The device was lost about 40 s into the world with the replacement on, and only then; the
//! device-removed data of that run had one list stopped part way, at a texture copy between two
//! of its barriers, as the mip handles' list records them. What a copy there can do wrong is
//! checked before it is recorded:
//!
//! - a copy between two textures whose source level is larger than the destination's, or names
//!   a subresource the texture does not have (the card writes past the level): left out;
//! - an upload whose footprint does not lie in its upload buffer, or does not match the
//!   destination subresource: left out;
//! - a texture cut from a block (`crate::pool`) gets an aliasing barrier ahead of its first copy,
//!   as Darner's preludes give one (the piece may have been another texture's).
//!
//! And where the state each texture's first barrier starts from came from (`StateBefore`): an
//! object's host copy at a loaded handle (moved by the title's barriers, so not in its resting
//! state between lists, where the views of the registry read it), the state a host copy that
//! went left, or the drain's own guess. `crate::resource::handle_texture_made` counts the states
//! kept for a texture pointer that was let go and reused by a new texture (they would have been
//! that new texture's first `StateBefore`).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Textures of the list whose first state was their object's host copy's.
pub(crate) const FROM_OBJECT: usize = 0;
/// Of them, those whose state does not hold the shader-read states the registry's views read
/// them in (the title's barriers left them elsewhere).
pub(crate) const OBJECT_AWAY: usize = 1;
/// Textures whose first state was the one the last object's host copy left.
pub(crate) const FROM_LEFT: usize = 2;
/// Textures whose first state was guessed: resting (drained before) or copy destination.
pub(crate) const GUESSED: usize = 3;
/// Kept states found for a texture pointer when a new registry texture was made there.
pub(crate) const STALE_LEFT: usize = 4;
/// Copies between two textures left out (source level larger, or no such subresource).
pub(crate) const COPY_LEFT_OUT: usize = 5;
/// Upload copies left out (footprint outside its buffer, or unlike the subresource).
pub(crate) const UPLOAD_LEFT_OUT: usize = 6;
/// Aliasing barriers ahead of a pooled texture's first copy.
pub(crate) const ALIASED: usize = 7;
/// Registry textures let go while the title had submissions the host had not begun.
pub(crate) const RETIRED_QUEUED: usize = 8;
/// Lists sent, copies recorded.
pub(crate) const LISTS: usize = 9;
pub(crate) const COPIES: usize = 10;
const N: usize = 11;

static COUNTS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

pub(crate) fn add(i: usize, n: u64) {
    COUNTS[i].fetch_add(n, Relaxed);
}

/// The subresources of a texture of `mips` levels and `depth_or_array` slices (one plane).
pub(crate) fn subresources(mips: u32, depth_or_array: u32, three_d: bool) -> u32 {
    mips.max(1) * if three_d { 1 } else { depth_or_array.max(1) }
}

/// Width, height and depth of subresource `sub` of a texture (one plane), `None` if it has no
/// such subresource.
pub(crate) fn extent(width: u64, height: u32, depth_or_array: u32, mips: u32, three_d: bool, sub: u32) -> Option<[u64; 3]> {
    let mips = mips.max(1);
    if sub >= subresources(mips, depth_or_array, three_d) {
        return None;
    }
    let level = sub % mips;
    let depth = if three_d { (u64::from(depth_or_array) >> level).max(1) } else { 1 };
    Some([(width >> level).max(1), (u64::from(height) >> level).max(1), depth])
}

/// Whether a whole subresource of extent `from` fits in one of extent `into` at its origin.
pub(crate) fn fits(from: [u64; 3], into: [u64; 3]) -> bool {
    from.iter().zip(into.iter()).all(|(a, b)| a <= b)
}

/// The bytes a placed footprint reads from its offset: every row but the last at its pitch,
/// the last as long as its bytes.
pub(crate) fn footprint_bytes(row_pitch: u32, rows: u32, depth: u32, row_bytes: u64) -> u64 {
    let rows = u64::from(rows) * u64::from(depth.max(1));
    if rows == 0 {
        return 0;
    }
    u64::from(row_pitch) * (rows - 1) + row_bytes
}

/// Whether `[offset, offset + bytes)` lies in a buffer of `len` bytes.
pub(crate) fn in_buffer(offset: u64, bytes: u64, len: u64) -> bool {
    offset.checked_add(bytes).is_some_and(|end| end <= len)
}

#[cfg(windows)]
mod checks {
    use windows::Win32::Graphics::Direct3D12::*;

    fn extent_of(d: &D3D12_RESOURCE_DESC, sub: u32) -> Option<[u64; 3]> {
        super::extent(
            d.Width,
            d.Height,
            u32::from(d.DepthOrArraySize),
            u32::from(d.MipLevels),
            d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D,
            sub,
        )
    }

    /// Whether the card may copy subresource `source` of `from` whole into subresource
    /// `destination` of `into` (same format, the level fits).
    pub(in crate::host) fn copy_ok(from: &ID3D12Resource, source: u32, into: &ID3D12Resource, destination: u32) -> bool {
        // SAFETY: plain queries of live resources.
        let (f, i) = unsafe { (from.GetDesc(), into.GetDesc()) };
        match (extent_of(&f, source), extent_of(&i, destination)) {
            (Some(a), Some(b)) => f.Format == i.Format && super::fits(a, b),
            _ => false,
        }
    }

    /// Whether `footprint` (in `buffer`, of `buffer_len` bytes) is a whole copy of subresource
    /// `sub` of `texture`: the texture has it, the footprint is the one the card lays it out
    /// as (format, size, a pitch at least its own), and it lies in the buffer.
    pub(in crate::host) fn upload_ok(
        device: &ID3D12Device,
        texture: &ID3D12Resource,
        sub: u32,
        footprint: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        buffer_len: u64,
    ) -> bool {
        // SAFETY: a plain query of a live resource.
        let d = unsafe { texture.GetDesc() };
        if extent_of(&d, sub).is_none() {
            return false;
        }
        let mut own = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let (mut rows, mut row_bytes, mut total) = (0u32, 0u64, 0u64);
        // SAFETY: outputs for one subresource the texture has.
        unsafe {
            device.GetCopyableFootprints(&d, sub, 1, 0, Some(&mut own), Some(&mut rows), Some(&mut row_bytes), Some(&mut total));
        }
        if total == u64::MAX {
            return false;
        }
        let (a, b) = (&footprint.Footprint, &own.Footprint);
        if (a.Format, a.Width, a.Height, a.Depth) != (b.Format, b.Width, b.Height, b.Depth) || a.RowPitch < b.RowPitch {
            return false;
        }
        super::in_buffer(footprint.Offset, super::footprint_bytes(a.RowPitch, rows, a.Depth, row_bytes), buffer_len)
    }
}

#[cfg(windows)]
pub(super) use checks::{copy_ok, upload_ok};

/// The counts as last said, and when.
static SAID: Mutex<Option<(std::time::Instant, [u64; N])>> = Mutex::new(None);

/// Says what the counts moved by since the last time, at most once a second (from the drain).
pub(super) fn tick() {
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    let now: [u64; N] = std::array::from_fn(|i| COUNTS[i].load(Relaxed));
    let Some((at, last)) = said.as_mut() else {
        *said = Some((std::time::Instant::now(), now));
        return;
    };
    if at.elapsed() < std::time::Duration::from_secs(1) {
        return;
    }
    let d: [u64; N] = std::array::from_fn(|i| now[i] - last[i]);
    *at = std::time::Instant::now();
    *last = now;
    if d.iter().all(|&n| n == 0) {
        return;
    }
    tracing::info!(
        "mip handles' copies, last second: {} lists, {} copies; first states from an object's host copy {} (of them \
         {} away from the resting state the registry's views read), from a host copy that went {}, guessed {}; \
         kept states of a reused texture pointer dropped {}; copies left out {} between textures, {} uploads; \
         aliasing barriers {}; registry textures let go with title submissions not begun {}",
        d[LISTS],
        d[COPIES],
        d[FROM_OBJECT],
        d[OBJECT_AWAY],
        d[FROM_LEFT],
        d[GUESSED],
        d[STALE_LEFT],
        d[COPY_LEFT_OUT],
        d[UPLOAD_LEFT_OUT],
        d[ALIASED],
        d[RETIRED_QUEUED],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subresources_and_extents() {
        assert_eq!(subresources(10, 1, false), 10);
        assert_eq!(subresources(4, 6, false), 24);
        assert_eq!(subresources(5, 64, true), 5);
        assert_eq!(extent(1024, 512, 1, 11, false, 0), Some([1024, 512, 1]));
        assert_eq!(extent(1024, 512, 1, 11, false, 10), Some([1, 1, 1]));
        assert_eq!(extent(1024, 512, 1, 11, false, 11), None);
        // A cube's second face, level 1.
        assert_eq!(extent(256, 256, 6, 9, false, 10), Some([128, 128, 1]));
        assert_eq!(extent(64, 64, 32, 7, true, 2), Some([16, 16, 8]));
        assert_eq!(extent(64, 64, 32, 7, true, 7), None);
    }

    #[test]
    fn a_larger_level_does_not_fit() {
        assert!(fits([128, 128, 1], [128, 128, 1]));
        assert!(fits([125, 64, 1], [128, 64, 1]));
        assert!(!fits([256, 128, 1], [128, 128, 1]));
        assert!(!fits([64, 64, 2], [64, 64, 1]));
    }

    #[test]
    fn footprints_in_their_buffer() {
        // 4 rows of 256-byte pitch, 200 bytes used in the last.
        assert_eq!(footprint_bytes(256, 4, 1, 200), 3 * 256 + 200);
        assert_eq!(footprint_bytes(256, 2, 3, 200), 5 * 256 + 200);
        assert_eq!(footprint_bytes(256, 0, 1, 0), 0);
        assert!(in_buffer(512, 968, 1480));
        assert!(!in_buffer(512, 969, 1480));
        assert!(!in_buffer(u64::MAX, 1, u64::MAX));
    }
}
