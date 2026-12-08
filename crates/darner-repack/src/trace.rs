//! Ranges from a streaming log (`DARNER_DSTORAGE_LOG`): its `F` lines (file
//! object, path as the game gave it) and `R` lines (queue, number, file
//! object, offset, source bytes, destination bytes, options in hex, four
//! times, result in hex, and in newer logs the zlib intermediate bytes). A
//! request that succeeded (result `0`), read from a file and decoded (zlib,
//! BCPack or both; other option bits than the destination's kind refuse it)
//! becomes a range; each range once. A path from the log is matched to the
//! file under the input folder with the longest common tail of folder names
//! (case ignored).

use std::collections::{BTreeMap, HashMap};
use std::io::BufRead;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::{BCPACK, PAGE_DESTINATION, Range, ZLIB};

/// The decoded ranges a streaming log names, by the path the game opened,
/// each with the request's zlib intermediate bytes (0 where the log is older
/// than that column).
#[derive(Default, Debug)]
pub(crate) struct Trace {
    pub(crate) files: BTreeMap<String, BTreeMap<Range, u32>>,
    /// Requests from memory, without decoding, with options not known, that
    /// failed, or from a file object no `F` line named.
    pub(crate) skipped: u64,
}

pub(crate) fn parse(reader: impl BufRead) -> Result<Trace> {
    let mut names: HashMap<String, String> = HashMap::new();
    let mut trace = Trace::default();
    for (n, line) in reader.lines().enumerate() {
        let line = line.with_context(|| format!("reading line {} of the requests", n + 1))?;
        let f: Vec<&str> = line.split('\t').collect();
        let (request, intermediate) = match f.as_slice() {
            ["F", id, path] => {
                names.insert(id.to_string(), path.to_string());
                continue;
            }
            ["R", _, _, file, offset, source, destination, options, _, _, _, _, result] => {
                ((file, offset, source, destination, options, result), None)
            }
            ["R", _, _, file, offset, source, destination, options, _, _, _, _, result, intermediate] => {
                ((file, offset, source, destination, options, result), Some(intermediate))
            }
            _ => continue,
        };
        let (file, offset, source, destination, options, result) = request;
        let parsed = (|| {
            Some((
                offset.parse::<u64>().ok()?,
                source.parse::<u32>().ok()?,
                destination.parse::<u32>().ok()?,
                u64::from_str_radix(options, 16).ok()?,
                match intermediate {
                    Some(i) => i.parse::<u32>().ok()?,
                    None => 0,
                },
            ))
        })();
        let Some((offset, source, destination, options, intermediate)) = parsed else {
            bail!("line {} of the requests is not a request line: {line}", n + 1);
        };
        let decoded = options & (ZLIB | BCPACK);
        let wanted = *result == "0" && decoded != 0 && options & !(ZLIB | BCPACK | PAGE_DESTINATION) == 0;
        match names.get(*file).filter(|_| wanted) {
            Some(path) => {
                let range = Range { offset, source, destination, options: decoded };
                let known = trace.files.entry(path.clone()).or_default().entry(range).or_default();
                *known = (*known).max(intermediate);
            }
            None => trace.skipped += 1,
        }
    }
    Ok(trace)
}

/// The folder names of a path, lower case.
fn parts(path: &Path) -> Vec<String> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_lowercase()),
            _ => None,
        })
        .collect()
}

/// The file under the input folder (as a path under it) that a path from the
/// log names: the same file name and the longest common tail of folders.
pub(crate) fn find_in<'a>(files: impl IntoIterator<Item = &'a PathBuf>, game_path: &str) -> Option<PathBuf> {
    let wanted = parts(Path::new(&game_path.replace('/', "\\")));
    let tail = |p: &PathBuf| {
        let have = parts(p);
        have.iter().rev().zip(wanted.iter().rev()).take_while(|(a, b)| a == b).count()
    };
    files.into_iter().map(|p| (tail(p), p)).filter(|(n, _)| *n > 0).max_by_key(|(n, _)| *n).map(|(_, p)| p.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_gives_unique_decoded_ranges_by_file() {
        let log = "\
F\t1000\tX:\\game\\data\\one.pack
F\t2000\tX:\\game\\data\\two.pack
R\t0\t1\t1000\t4096\t100\t8192\t1\t1\t2\t3\t4\t0
R\t1\t2\t1000\t4096\t100\t8192\t1\t1\t2\t3\t4\t0\t9000
R\t0\t3\t1000\t0\t50\t65536\t20000f\t1\t2\t3\t4\t0
R\t0\t4\t2000\t12\t40\t40\t0\t1\t2\t3\t4\t0
R\t0\t5\t2000\t12\t40\t40\t400001\t1\t2\t3\t4\t0
R\t0\t6\t2000\t12\t40\t80\t1\t1\t2\t3\t4\t80070057
R\t0\t7\t3000\t12\t40\t80\t1\t1\t2\t3\t4\t0
M\t5\tcosts
";
        let trace = parse(log.as_bytes()).unwrap();
        assert_eq!(trace.skipped, 4);
        let one: Vec<(Range, u32)> = trace.files["X:\\game\\data\\one.pack"].iter().map(|(r, i)| (*r, *i)).collect();
        assert_eq!(
            one,
            [
                (Range { offset: 0, source: 50, destination: 65536, options: 0xf }, 0),
                // The newer line's intermediate bytes are kept over the older's none.
                (Range { offset: 4096, source: 100, destination: 8192, options: ZLIB }, 9000),
            ]
        );
        assert!(!trace.files.contains_key("X:\\game\\data\\two.pack"));
        assert!(parse("R\t0\t1\t1000\tnot\t1\t1\t1\t1\t2\t3\t4\t0\n".as_bytes()).is_err());
        assert!(parse("R\t0\t1\t1000\t1\t1\t1\t1\t1\t2\t3\t4\t0\tnot\n".as_bytes()).is_err());
    }

    #[test]
    fn log_paths_find_the_input_file_with_the_longest_tail() {
        let files = [PathBuf::from("a\\data\\x.pack"), PathBuf::from("b\\data2\\x.pack"), PathBuf::from("y.pack")];
        assert_eq!(find_in(&files, "Q:\\Game\\B\\Data2\\X.PACK"), Some(files[1].clone()));
        assert_eq!(find_in(&files, "Q:/game/a/data/x.pack"), Some(files[0].clone()));
        assert_eq!(find_in(&files, "Q:\\other\\z.pack"), None);
    }
}
