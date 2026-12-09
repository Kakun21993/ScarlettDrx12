//! A side store's files (`index.tsv`, `streams.bin`) and the output's
//! `stats.tsv`; the format is described in the crate's documentation. The
//! index's lines and its reading live in `darner-hle` (`dstorage::side`),
//! which reads the stores too.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::path::Path;

use anyhow::{Context, Result};

pub(crate) use darner_hle::modules::dstorage::side::{Entry, Header, VERSION, dir, read_index};

const STATS_MAGIC: &str = "darner-gdeflate-stats";

/// The header of the archive `rel` under `input`, and the archive opened.
pub(crate) fn header_of(input: &Path, rel: &Path) -> Result<(Header, File)> {
    use std::os::windows::fs::MetadataExt;
    let archive = File::open(input.join(rel)).with_context(|| format!("opening {}", rel.display()))?;
    let meta = archive.metadata()?;
    let header = Header { size: meta.file_size(), time: meta.last_write_time(), path: rel.to_string_lossy().into_owned() };
    Ok((header, archive))
}

/// The checksum of decoded bytes kept in the index.
pub(crate) fn checksum(bytes: &[u8]) -> u64 {
    let hash = blake3::hash(bytes);
    u64::from_le_bytes(hash.as_bytes()[..8].try_into().unwrap())
}

/// The kept lines of the store in `dir` for `header` (`None`: none, or it
/// starts over).
pub(crate) fn kept(dir: &Path, header: &Header) -> Option<Vec<Entry>> {
    let streams_len = std::fs::metadata(dir.join("streams.bin")).map_or(0, |m| m.len());
    let text = std::fs::read_to_string(dir.join("index.tsv")).ok()?;
    read_index(&text, header, streams_len)
}

/// A store's files opened for appending: the index written again with its kept
/// lines (or only its header), `streams.bin` cut after the last kept stream.
/// Returns them and where the next stream goes.
pub(crate) fn open(dir: &Path, header: &Header, kept: &[Entry]) -> Result<(File, File, u64)> {
    let end = kept.iter().map(Entry::end).max().unwrap_or(0);
    let streams_path = dir.join("streams.bin");
    let streams = OpenOptions::new().create(true).truncate(false).write(true).open(&streams_path)?;
    streams.set_len(end)?;
    drop(streams);
    let mut text = header.line();
    for e in kept {
        text.push_str(&e.line());
    }
    let index_path = dir.join("index.tsv");
    std::fs::write(&index_path, text).with_context(|| format!("writing {}", index_path.display()))?;
    let streams = OpenOptions::new().append(true).open(&streams_path)?;
    let index = OpenOptions::new().append(true).open(&index_path)?;
    Ok((streams, index, end))
}

/// One archive's row of `stats.tsv`: what its store holds.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub(crate) struct Stat {
    pub(crate) ranges: u64,
    /// The original (compressed) bytes of its ranges.
    pub(crate) source: u64,
    /// Their destination (decoded) bytes: what `needed` counts.
    pub(crate) destination: u64,
    /// GDeflate bytes in `streams.bin`.
    pub(crate) written: u64,
}

impl Stat {
    pub(crate) fn of(entries: &[Entry]) -> Stat {
        entries.iter().fold(Stat::default(), |s, e| Stat {
            ranges: s.ranges + 1,
            source: s.source + u64::from(e.range.source),
            destination: s.destination + u64::from(e.range.destination),
            written: s.written + u64::from(e.len),
        })
    }
}

/// `stats.tsv` read: archive (as under the input folder) -> its row. Lines
/// that do not parse are left out; no file or another header gives none.
pub(crate) fn read_stats(output: &Path) -> BTreeMap<String, Stat> {
    let mut stats = BTreeMap::new();
    let Ok(text) = std::fs::read_to_string(output.join("stats.tsv")) else { return stats };
    let mut lines = text.lines();
    if lines.next().is_none_or(|first| first != format!("{STATS_MAGIC}\t{VERSION}")) {
        return stats;
    }
    for line in lines {
        let mut f = line.splitn(5, '\t');
        let row = (|| {
            let stat = Stat {
                ranges: f.next()?.parse().ok()?,
                source: f.next()?.parse().ok()?,
                destination: f.next()?.parse().ok()?,
                written: f.next()?.parse().ok()?,
            };
            Some((f.next()?.to_string(), stat))
        })();
        if let Some((path, stat)) = row {
            stats.insert(path, stat);
        }
    }
    stats
}

/// Sets the row of `path` in `stats.tsv`, the file written whole and put in
/// place by a rename.
pub(crate) fn write_stat(output: &Path, path: &str, stat: Stat) -> Result<()> {
    let mut stats = read_stats(output);
    stats.insert(path.to_string(), stat);
    let mut text = format!("{STATS_MAGIC}\t{VERSION}\n");
    for (path, s) in &stats {
        text.push_str(&format!("{}\t{}\t{}\t{}\t{path}\n", s.ranges, s.source, s.destination, s.written));
    }
    let partial = output.join("stats.tsv.partial");
    std::fs::write(&partial, text).with_context(|| format!("writing {}", partial.display()))?;
    std::fs::rename(&partial, output.join("stats.tsv")).context("putting stats.tsv in place")
}
