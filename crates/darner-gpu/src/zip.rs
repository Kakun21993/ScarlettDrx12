//! Zip files: written with deflate (stored where that is no smaller), read
//! stored or deflated. No zip64, no encryption: a save is a few megabytes, and
//! the logs [`crate::log_zip`] packs are capped well under 4 GB. Used by the
//! save sharing (`crate::save_share`) and the logs for a report (`crate::log_zip`).

use std::io;

fn bad(text: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, text.into())
}

/// The most a zip may unpack to (all its files together).
pub const MOST: u64 = 1 << 30;
const LOCAL: u32 = 0x0403_4b50;
const CENTRAL: u32 = 0x0201_4b50;
const END: u32 = 0x0605_4b50;

/// `(name, bytes)`; a name ending in `/` is a folder.
pub type Entry = (String, Vec<u8>);

fn deflate(data: &[u8], level: i32) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; zlib_rs::compress_bound(data.len())];
    let config = zlib_rs::DeflateConfig { window_bits: -15, ..zlib_rs::DeflateConfig::new(level) };
    let (packed, rc) = zlib_rs::compress_slice(&mut buf, data, config);
    (rc == zlib_rs::ReturnCode::Ok && packed.len() < data.len()).then(|| packed.to_vec())
}

fn inflate(packed: &[u8], size: usize) -> Option<Vec<u8>> {
    if size == 0 {
        return Some(Vec::new());
    }
    let mut out = vec![0u8; size];
    let (got, rc) = zlib_rs::decompress_slice(&mut out, packed, zlib_rs::InflateConfig { window_bits: -15 });
    let n = got.len();
    (rc == zlib_rs::ReturnCode::Ok && n == size).then_some(out)
}

/// The zip of `entries`, dated `(time, date)` (MS-DOS form), packed at deflate's level 6.
pub fn write(entries: &[Entry], when: (u16, u16)) -> io::Result<Vec<u8>> {
    write_packed(entries, when, 6)
}

/// [`write`] at deflate's `level` (0 to 9): 9 for logs, which shrink most and are read once.
pub fn write_packed(entries: &[Entry], (time, date): (u16, u16), level: i32) -> io::Result<Vec<u8>> {
    if entries.len() >= 0xffff {
        return Err(bad("too many files for a zip"));
    }
    let (mut out, mut central) = (Vec::new(), Vec::new());
    for (name, data) in entries {
        let packed = if name.ends_with('/') { None } else { deflate(data, level) };
        let (method, body): (u16, &[u8]) = match &packed {
            Some(p) => (8, p),
            None => (0, data),
        };
        let offset = u32::try_from(out.len()).map_err(|_| bad("zip over 4 GB"))?;
        let crc = zlib_rs::crc32::crc32(0, data);
        let head = |sig: u32| {
            let mut h = Vec::with_capacity(46 + name.len());
            h.extend_from_slice(&sig.to_le_bytes());
            if sig == CENTRAL {
                h.extend_from_slice(&20u16.to_le_bytes()); // made by: MS-DOS, 2.0
            }
            for v in [20u16, 0x0800, method, time, date] {
                h.extend_from_slice(&v.to_le_bytes()); // 0x0800: the name is UTF-8
            }
            for v in [crc, body.len() as u32, data.len() as u32] {
                h.extend_from_slice(&v.to_le_bytes());
            }
            h.extend_from_slice(&(name.len() as u16).to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes()); // extra
            if sig == CENTRAL {
                let attributes: u32 = if name.ends_with('/') { 0x10 } else { 0x20 };
                for v in [0u16, 0, 0] {
                    h.extend_from_slice(&v.to_le_bytes()); // comment, disk, internal
                }
                h.extend_from_slice(&attributes.to_le_bytes());
                h.extend_from_slice(&offset.to_le_bytes());
            }
            h.extend_from_slice(name.as_bytes());
            h
        };
        out.extend_from_slice(&head(LOCAL));
        out.extend_from_slice(body);
        central.extend_from_slice(&head(CENTRAL));
    }
    let at = u32::try_from(out.len()).map_err(|_| bad("zip over 4 GB"))?;
    out.extend_from_slice(&central);
    out.extend_from_slice(&END.to_le_bytes());
    for v in [0u16, 0, entries.len() as u16, entries.len() as u16] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&at.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    Ok(out)
}

fn u16_at(b: &[u8], at: usize) -> io::Result<u16> {
    b.get(at..at + 2).map(|s| u16::from_le_bytes([s[0], s[1]])).ok_or_else(|| bad("the zip is cut short"))
}

fn u32_at(b: &[u8], at: usize) -> io::Result<u32> {
    b.get(at..at + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]])).ok_or_else(|| bad("the zip is cut short"))
}

/// The entries of the zip `b`, unpacked and checked.
pub fn read(b: &[u8]) -> io::Result<Vec<Entry>> {
    let lowest = b.len().saturating_sub(22 + 0xffff);
    let end = (lowest..=b.len().saturating_sub(22))
        .rev()
        .find(|&i| u32_at(b, i).is_ok_and(|s| s == END))
        .ok_or_else(|| bad("not a zip file"))?;
    let count = u16_at(b, end + 10)? as usize;
    let mut at = u32_at(b, end + 16)? as usize;
    let (mut out, mut total) = (Vec::with_capacity(count), 0u64);
    for _ in 0..count {
        if u32_at(b, at)? != CENTRAL {
            return Err(bad("the zip's list of files is damaged"));
        }
        let (flags, method) = (u16_at(b, at + 8)?, u16_at(b, at + 10)?);
        let crc = u32_at(b, at + 16)?;
        let (packed, size) = (u32_at(b, at + 20)? as usize, u32_at(b, at + 24)? as usize);
        let (name_len, extra, comment) = (u16_at(b, at + 28)? as usize, u16_at(b, at + 30)? as usize, u16_at(b, at + 32)? as usize);
        let local = u32_at(b, at + 42)? as usize;
        let name = b.get(at + 46..at + 46 + name_len).ok_or_else(|| bad("the zip is cut short"))?;
        let name = String::from_utf8_lossy(name).replace('\\', "/");
        at += 46 + name_len + extra + comment;
        if flags & 1 != 0 {
            return Err(bad("the zip has a password"));
        }
        if packed == 0xffff_ffff || size == 0xffff_ffff {
            return Err(bad("zip64 files are not read"));
        }
        total += size as u64;
        if total > MOST {
            return Err(bad("the zip unpacks to more than a save can be"));
        }
        if u32_at(b, local)? != LOCAL {
            return Err(bad("the zip is damaged"));
        }
        let start = local + 30 + u16_at(b, local + 26)? as usize + u16_at(b, local + 28)? as usize;
        let body = b.get(start..start + packed).ok_or_else(|| bad("the zip is cut short"))?;
        let data = match method {
            0 if packed == size => body.to_vec(),
            8 => inflate(body, size).ok_or_else(|| bad(format!("{name}: damaged in the zip")))?,
            _ => return Err(bad(format!("{name}: packed in a way that is not read (method {method})"))),
        };
        if zlib_rs::crc32::crc32(0, &data) != crc {
            return Err(bad(format!("{name}: damaged in the zip")));
        }
        out.push((name, data));
    }
    Ok(out)
}
