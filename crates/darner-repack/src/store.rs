//! A side store's files (`index.tsv`, `streams.bin`) and the output's
//! `stats.tsv`; the format is described in the crate's documentation.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::Range;

/// The format of `index.tsv` and `streams.bin`.
const VERSION: u32 = 1;
const MAGIC: &str = "darner-gdeflate";
const STATS_MAGIC: &str = "darner-gdeflate-stats";

/// One line of `index.tsv`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Entry {
    pub(crate) range: Range,
    pub(crate) intermediate: u32,
    pub(crate) decoded: u32,
    pub(crate) at: u64,
    pub(crate) len: u32,
    pub(crate) sum: u64,
}

impl Entry {
    pub(crate) fn line(&self) -> String {
        let r = &self.range;
        format!(
            "{}\t{}\t{}\t{}\t{}\t{:x}\t{}\t{}\t{:016x}\n",
            r.offset, r.source, self.intermediate, r.destination, self.decoded, r.options, self.at, self.len, self.sum
        )
    }

    pub(crate) fn parse(line: &str) -> Option<Entry> {
        let f: Vec<&str> = line.split('\t').collect();
        let [offset, source, intermediate, destination, decoded, options, at, len, sum] = f.as_slice() else {
            return None;
        };
        Some(Entry {
            range: Range {
                offset: offset.parse().ok()?,
                source: source.parse().ok()?,
                destination: destination.parse().ok()?,
                options: u64::from_str_radix(options, 16).ok()?,
            },
            intermediate: intermediate.parse().ok()?,
            decoded: decoded.parse().ok()?,
            at: at.parse().ok()?,
            len: len.parse().ok()?,
            sum: u64::from_str_radix(sum, 16).ok()?,
        })
    }

    pub(crate) fn end(&self) -> u64 {
        self.at + u64::from(self.len)
    }
}

/// The archive a store belongs to.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct Header {
    pub(crate) size: u64,
    pub(crate) time: u64,
    pub(crate) path: String,
}

impl Header {
    /// The header of the archive `rel` under `input`, and the archive opened.
    pub(crate) fn of(input: &Path, rel: &Path) -> Result<(Header, File)> {
        use std::os::windows::fs::MetadataExt;
        let archive = File::open(input.join(rel)).with_context(|| format!("opening {}", rel.display()))?;
        let meta = archive.metadata()?;
        let header = Header { size: meta.file_size(), time: meta.last_write_time(), path: rel.to_string_lossy().into_owned() };
        Ok((header, archive))
    }

    pub(crate) fn line(&self) -> String {
        format!("{MAGIC}\t{VERSION}\t{}\t{}\t{}\n", self.size, self.time, self.path)
    }

    pub(crate) fn parse(line: &str) -> Option<Header> {
        let mut f = line.splitn(5, '\t');
        (f.next()? == MAGIC).then_some(())?;
        (f.next()?.parse::<u32>().ok()? == VERSION).then_some(())?;
        Some(Header {
            size: f.next()?.parse().ok()?,
            time: f.next()?.parse().ok()?,
            path: f.next()?.to_string(),
        })
    }
}

/// The checksum of decoded bytes kept in the index.
pub(crate) fn checksum(bytes: &[u8]) -> u64 {
    let hash = blake3::hash(bytes);
    u64::from_le_bytes(hash.as_bytes()[..8].try_into().unwrap())
}

/// The store folder of the archive `rel` under `output`.
pub(crate) fn dir(output: &Path, rel: &Path) -> PathBuf {
    let name = rel.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    output.join(rel.parent().unwrap_or(Path::new(""))).join(format!("{name}.gdeflate"))
}

/// The lines of a store's index that are whole, belong to `header` and name
/// bytes inside a `streams.bin` of `streams_len`; `None` when the header
/// differs (or there is none): the store starts over.
pub(crate) fn read_index(text: &str, header: &Header, streams_len: u64) -> Option<Vec<Entry>> {
    let mut lines = text.split_inclusive('\n');
    let first = lines.next()?;
    let first = first.strip_suffix('\n')?;
    if Header::parse(first.trim_end_matches('\r'))? != *header {
        return None;
    }
    let mut kept = Vec::new();
    for line in lines {
        // A line without its end was torn by a stop while writing.
        let Some(line) = line.strip_suffix('\n') else { break };
        match Entry::parse(line.trim_end_matches('\r')) {
            Some(e) if e.end() <= streams_len => kept.push(e),
            _ => break,
        }
    }
    Some(kept)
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
