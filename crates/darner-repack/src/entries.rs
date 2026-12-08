//! Ranges from an archive entry table made outside Darner without the game
//! running (OpenRAGE's RPF9 reader, run by a local `asset_audit` example):
//! a tab-separated file whose `C` lines name one compressed chunk each:
//! `C`, the archive's path under the game's folder (`/` between folders),
//! the member, the chunk's number, its start in the archive file, stored
//! bytes, decoded bytes, `1` when zlib, `1` when encrypted. Lines of other
//! kinds are left out, as are chunks not zlib or encrypted.
//!
//! `shortcut:` this is a table file rather than a reader of RPF9 archives,
//! as OpenRAGE is GPL-3.0-only and this repository GPL-3.0-or-later: no
//! code of it is copied here. Whether the game asks for each chunk as one
//! request (its key) is not checked: a chunk asked for in another cut is
//! converted to no use.

use std::collections::{BTreeMap, BTreeSet};
use std::io::BufRead;

use anyhow::{Context, Result, bail};

use crate::{Range, ZLIB};

/// The zlib chunks of an entry table by archive path, and the lines left
/// out (not zlib, or encrypted).
pub(crate) fn parse(reader: impl BufRead) -> Result<(BTreeMap<String, BTreeSet<Range>>, u64)> {
    let mut files: BTreeMap<String, BTreeSet<Range>> = BTreeMap::new();
    let mut left_out = 0;
    for (n, line) in reader.lines().enumerate() {
        let line = line.with_context(|| format!("reading line {} of the entry table", n + 1))?;
        let f: Vec<&str> = line.split('\t').collect();
        let ["C", archive, _, _, start, stored, size, zlib, encrypted] = f.as_slice() else { continue };
        let parsed = (|| Some((start.parse::<u64>().ok()?, stored.parse::<u32>().ok()?, size.parse::<u32>().ok()?)))();
        let Some((offset, source, destination)) = parsed else {
            bail!("line {} of the entry table is not a chunk line: {line}", n + 1);
        };
        if *zlib != "1" || *encrypted != "0" || source == 0 || destination == 0 {
            left_out += 1;
            continue;
        }
        files.entry(archive.replace('/', "\\")).or_default().insert(Range { offset, source, destination, options: ZLIB });
    }
    Ok((files, left_out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_tables_give_plain_zlib_chunks() {
        let table = "\
A\tone.pack\t\t0\t100\t2\t2
R\tone.pack\t0\tmember\t\t\t0\t0\t4096\t10\t10\tchunked\t0\t0\t0
C\tone.pack\t0\t0\t4096\t63\t208\t1\t0
C\tone.pack\t0\t1\t4160\t20\t20\t0\t0
C\tsub/two.pack\t0/1\t0\t8192\t50\t300\t1\t1
C\tsub/two.pack\t0/1\t1\t9000\t50\t300\t1\t0
";
        let (files, left_out) = parse(table.as_bytes()).unwrap();
        assert_eq!(left_out, 2);
        let one: Vec<Range> = files["one.pack"].iter().copied().collect();
        assert_eq!(one, [Range { offset: 4096, source: 63, destination: 208, options: ZLIB }]);
        assert_eq!(files["sub\\two.pack"].len(), 1);
        assert!(parse("C\ta\t0\t0\tnot\t1\t1\t1\t0\n".as_bytes()).is_err());
    }
}
