//! Ranges read from an archive's own table, without the game running: only
//! texture packs (`.ttpf`, an `RDS5` chunk table followed by `ETPF`). Ported
//! from the `texture_requests` table reader of the earlier `repack_gdeflate`
//! example (VIctory-NVIDIA-scarlett, `crates/victory-formats/examples`), whose
//! layout was cross-checked against `SixNG`'s TTPF notes and the game's
//! requests in a Series S capture.
//!
//! Layout: `RDS5`, the number of rows (`u32`), and from offset 24 one 8-byte
//! row per chunk after the first (two `u32`, `a` and `b`; a zero row ends
//! them): stored offset `(a & 0x03ff_ffff) << 8`, codec `(a >> 26) & 15`,
//! logical offset `0x1000 + (b & 0xf_ffff) * 0x4000 + (a >> 30) * 0x1000`,
//! padding at the stored end `b >> 20`. A chunk's stored bytes run to the
//! next chunk's stored offset less its padding, its decoded bytes to the
//! next chunk's logical offset. Codec 0 is stored (nothing to convert), 8
//! zlib, 1 and 3 to 7 `BCPack` of that kind (the request's option bits
//! `codec << 1`); others refuse the archive. `ETPF` follows the table at the
//! next 256-byte boundary after `0x10 + 8 * rows`.
//!
//! `shortcut:` the row at offset 16 (inside the 24-byte header) is not read,
//! as in the example: its chunk is not converted if it is ever compressed.
//!
//! The game's other archives (`.rpf`) have no reader here: their ranges come
//! only from a streaming log.

use std::fs::File;
use std::path::Path;

use crate::{Range, ZLIB, read_at};

/// The rows a table may have.
const ROWS: std::ops::RangeInclusive<usize> = 2..=1_000_000;

/// The decoded ranges of the texture pack at `path`.
pub fn ranges(path: &Path) -> Result<Vec<Range>, String> {
    let file = File::open(path).map_err(|e| format!("opening: {e}"))?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    let mut header = [0u8; 24];
    read_at(&file, &mut header, 0).map_err(|e| format!("reading its header: {e}"))?;
    let rows = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
    if &header[..4] != b"RDS5" || !ROWS.contains(&rows) {
        return Err("not an RDS5 table".into());
    }
    let mut table = vec![0u8; (rows - 1) * 8];
    read_at(&file, &mut table, 24).map_err(|e| format!("reading its table: {e}"))?;
    let mut magic = [0u8; 4];
    read_at(&file, &mut magic, (0x10 + 8 * rows as u64 + 255) & !255).map_err(|e| format!("reading past its table: {e}"))?;
    if &magic != b"ETPF" {
        return Err("no ETPF after its table".into());
    }
    parse(&table, size)
}

/// The ranges of a table's rows (after the first) in an archive of `size`.
fn parse(table: &[u8], size: u64) -> Result<Vec<Range>, String> {
    let rows: Vec<(u64, u64, u32, u64)> = table
        .as_chunks::<8>().0.iter()
        .map(|row| (u32::from_le_bytes(row[..4].try_into().unwrap()), u32::from_le_bytes(row[4..].try_into().unwrap())))
        .take_while(|&(a, b)| a != 0 || b != 0)
        .map(|(a, b)| {
            let stored = u64::from(a & 0x03ff_ffff) << 8;
            let logical = 0x1000 + u64::from(b & 0x000f_ffff) * 0x4000 + u64::from(a >> 30) * 0x1000;
            (stored, logical, (a >> 26) & 15, u64::from(b >> 20))
        })
        .collect();
    let mut ranges = Vec::new();
    for pair in rows.windows(2) {
        let [(offset, logical, codec, pad), (end, next, _, _)] = *pair else { unreachable!() };
        let source = end.checked_sub(offset + pad).ok_or_else(|| format!("chunk at {offset:#x}: its stored end lies before it"))?;
        let destination = next.checked_sub(logical).ok_or_else(|| format!("chunk at {offset:#x}: its decoded end lies before it"))?;
        let (Ok(source), Ok(destination)) = (u32::try_from(source), u32::try_from(destination)) else {
            return Err(format!("chunk at {offset:#x}: too large"));
        };
        if end > size || source == 0 || destination == 0 {
            return Err(format!("chunk at {offset:#x}: outside the archive or empty"));
        }
        let options = match codec {
            0 => continue,
            8 => ZLIB,
            1 | 3..=7 => u64::from(codec) << 1,
            _ => return Err(format!("chunk at {offset:#x}: codec {codec} not known")),
        };
        ranges.push(Range { offset, source, destination, options });
    }
    Ok(ranges)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row of the table.
    fn row(stored: u64, codec: u32, page: u32, quarter: u32, pad: u32) -> [u8; 8] {
        let a = (stored >> 8) as u32 | codec << 26 | quarter << 30;
        let b = page | pad << 20;
        let mut row = [0u8; 8];
        row[..4].copy_from_slice(&a.to_le_bytes());
        row[4..].copy_from_slice(&b.to_le_bytes());
        row
    }

    #[test]
    fn texture_pack_tables_give_compressed_chunks() {
        let dir = tempfile::tempdir().unwrap();
        // Rows 1..: a stored chunk, a zlib one with 16 bytes of padding, a
        // BCPack kind 3 one, the end row, then the zero row that ends them.
        let rows = [row(0x200, 0, 0, 0, 0), row(0x300, 8, 1, 0, 16), row(0x500, 3, 2, 1, 0), row(0x900, 0, 4, 0, 0), [0; 8]];
        let mut file = vec![0u8; 0x1000];
        file[..4].copy_from_slice(b"RDS5");
        file[4..8].copy_from_slice(&(rows.len() as u32 + 1).to_le_bytes());
        for (i, r) in rows.iter().enumerate() {
            file[24 + i * 8..32 + i * 8].copy_from_slice(r);
        }
        file[0x100..0x104].copy_from_slice(b"ETPF");
        let path = dir.path().join("synthetic.ttpf");
        std::fs::write(&path, &file).unwrap();
        assert_eq!(
            ranges(&path).unwrap(),
            [
                Range { offset: 0x300, source: 0x200 - 16, destination: 0x4000 + 0x1000, options: ZLIB },
                Range { offset: 0x500, source: 0x400, destination: 0x4000 * 2 - 0x1000, options: 3 << 1 },
            ]
        );
        // Not a table, and a table whose chunk runs past the archive's end.
        std::fs::write(&path, &file[4..]).unwrap();
        assert!(ranges(&path).is_err());
        assert!(parse(&[row(0x300, 8, 1, 0, 0), row(0x2000, 0, 2, 0, 0)].concat(), 0x1000).is_err());
    }
}
