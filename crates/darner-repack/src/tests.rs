//! The library's tests, on synthetic data only. The conversion test needs the
//! DirectStorage runtime (`DARNER_DSTORAGE_RUNTIME`, or beside the test
//! program) and passes without testing anything where it is absent.

use std::cell::RefCell;

use super::*;
use store::{Entry, Stat};

fn entry(offset: u64, at: u64, len: u32) -> Entry {
    Entry {
        range: Range { offset, source: 100, destination: 4096, options: ZLIB | (7 << 1) },
        intermediate: 300,
        decoded: 4096,
        at,
        len,
        sum: 0x0123_4567_89ab_cdef,
    }
}

#[test]
fn index_round_trips_and_drops_torn_lines() {
    let header = Header { size: 1 << 30, time: 133_000_000_000_000_000, path: "a\\b.pack".into() };
    assert_eq!(Header::parse(header.line().trim_end()), Some(header.clone()));
    let entries = [entry(0, 0, 50), entry(4096, 50, 70)];
    let mut text = header.line();
    for e in &entries {
        assert_eq!(Entry::parse(e.line().trim_end()), Some(*e));
        text.push_str(&e.line());
    }
    assert_eq!(store::read_index(&text, &header, 120).unwrap(), entries);
    // A stream not wholly in `streams.bin` and its line are dropped.
    assert_eq!(store::read_index(&text, &header, 119).unwrap(), entries[..1]);
    // A line without its end is torn.
    let torn = format!("{text}8192\t1\t2");
    assert_eq!(store::read_index(&torn, &header, 120).unwrap(), entries);
    // Another archive's size or time starts the store over.
    let other = Header { size: header.size + 1, ..header.clone() };
    assert_eq!(store::read_index(&text, &other, 120), None);
}

#[test]
fn too_little_free_space_is_refused_with_both_figures() {
    let dir = tempfile::tempdir().unwrap();
    let free = check_space(dir.path(), 0).unwrap();
    let error = check_space(dir.path(), u64::MAX).unwrap_err().to_string();
    assert!(error.contains(&u64::MAX.to_string()), "{error}");
    assert!(error.contains("free"), "{error}");
    assert!(free > 0);
    // A folder not made yet is measured on its volume.
    assert!(space(&dir.path().join("not\\yet")).unwrap() > 0);
}

#[test]
fn detect_takes_a_folder_holding_the_game_and_names_its_sibling() {
    let root = tempfile::tempdir().unwrap();
    let by_archive = root.path().join("Some Game");
    std::fs::create_dir(&by_archive).unwrap();
    std::fs::write(by_archive.join("first.RPF"), b"").unwrap();
    let folders = detect(&by_archive).unwrap();
    assert_eq!(folders.input, by_archive);
    assert_eq!(folders.output, root.path().join("Some Game-GDeflate"));

    let by_exe = root.path().join("other");
    std::fs::create_dir(&by_exe).unwrap();
    std::fs::write(by_exe.join(GAME), b"").unwrap();
    assert_eq!(detect(&by_exe).unwrap().output, root.path().join("other-GDeflate"));

    // Archives only deeper down, or other files, are not the game.
    let not = root.path().join("not");
    std::fs::create_dir_all(not.join("deeper")).unwrap();
    std::fs::write(not.join("deeper\\x.rpf"), b"").unwrap();
    std::fs::write(not.join("x.ttpf.txt"), b"").unwrap();
    assert_eq!(detect(&not), None);
}

/// A zlib stream holding `raw` in stored blocks.
fn zlib_stored(raw: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(65_535).collect();
    for (i, block) in blocks.iter().enumerate() {
        out.push(u8::from(i + 1 == blocks.len()));
        let len = block.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(block);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in raw {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    out.extend_from_slice(&(b << 16 | a).to_be_bytes());
    out
}

/// Bytes that compress a little.
fn raw(n: usize, seed: u32) -> Vec<u8> {
    (0..n as u32).map(|i| ((i.wrapping_mul(2_654_435_761) ^ seed) >> 29) as u8 + (i / 512) as u8).collect()
}

/// A game folder with one archive of two zlib ranges and one archive with no
/// known ranges, and a request log naming the first archive's ranges (one
/// line in the older form without the intermediate column), a path that is
/// not there and a failed request. Returns the folders and the ranges'
/// decoded bytes.
fn game(root: &Path) -> (PathBuf, PathBuf, Vec<Vec<u8>>) {
    let input = root.join("game");
    let output = root.join("game-GDeflate");
    std::fs::create_dir_all(input.join("data")).unwrap();
    std::fs::create_dir_all(&output).unwrap();
    let decoded = vec![raw(70_000, 1), raw(5_000, 2)];
    let mut archive = vec![0u8; 256];
    let mut lines = String::from("F\t10\tQ:\\Game\\Data\\one.rpf\nF\t20\tQ:\\Game\\gone.rpf\n");
    for (n, d) in decoded.iter().enumerate() {
        let packed = zlib_stored(d);
        let tail = if n == 0 { "" } else { "\t0" };
        lines.push_str(&format!("R\t0\t{n}\t10\t{}\t{}\t{}\t1\t1\t2\t3\t4\t0{tail}\n", archive.len(), packed.len(), d.len()));
        archive.extend_from_slice(&packed);
    }
    lines.push_str("R\t0\t9\t20\t0\t10\t10\t1\t1\t2\t3\t4\t0\n");
    lines.push_str("R\t0\t9\t10\t0\t10\t10\t1\t1\t2\t3\t4\t80070057\n");
    std::fs::write(input.join("data\\one.rpf"), &archive).unwrap();
    std::fs::write(input.join("two.rpf"), b"no ranges known").unwrap();
    std::fs::write(input.join("game.txt"), b"not an archive").unwrap();
    std::fs::write(output.join("requests.log"), lines).unwrap();
    (input, output, decoded)
}

#[test]
fn scan_finds_ranges_from_a_log_beside_the_output() {
    let root = tempfile::tempdir().unwrap();
    let (input, output, decoded) = game(root.path());
    let scan = scan(&input, &output, None, None).unwrap();
    assert_eq!(scan.requests, Some(output.join("requests.log")));
    assert_eq!(scan.skipped_requests, 1);
    assert_eq!(scan.skipped.len(), 1, "{:?}", scan.skipped);
    assert!(scan.skipped[0].0.ends_with("gone.rpf"));
    let names: Vec<_> = scan.files.iter().map(|f| (f.relative_path.clone(), f.known, f.ranges)).collect();
    assert_eq!(names, [(PathBuf::from("data\\one.rpf"), true, 2), (PathBuf::from("two.rpf"), false, 0)]);
    let one = &scan.files[0];
    assert_eq!(scan.total_bytes, one.archive_bytes);
    assert_eq!(one.decoded_bytes, decoded.iter().map(|d| d.len() as u64).sum::<u64>());
    assert_eq!(one.compressed_bytes, one.archive_bytes - 256);
    assert_eq!((one.done_ranges, one.done_bytes), (0, 0));
}

#[test]
fn needed_is_the_worst_case_until_stats_measure_a_ratio() {
    let root = tempfile::tempdir().unwrap();
    let (input, output, decoded) = game(root.path());
    let worst: u64 = decoded.iter().map(|d| d.len() as u64).sum();
    assert_eq!(needed(&scan(&input, &output, None, None).unwrap()), worst);
    // Earlier conversions wrote a third of their destination bytes.
    store::write_stat(&output, "x\\earlier.rpf", Stat { ranges: 4, source: 900, destination: 3000, written: 1000 }).unwrap();
    store::write_stat(&output, "y.rpf", Stat { ranges: 1, source: 10, destination: 3000, written: 1000 }).unwrap();
    let scan = scan(&input, &output, None, None).unwrap();
    assert_eq!(scan.measured, Some(Measured { destination: 6000, written: 2000 }));
    assert_eq!(needed(&scan), worst.div_ceil(3));
}

/// Everything a conversion told.
#[derive(Default)]
struct Recorder {
    events: RefCell<Vec<String>>,
    /// Ranges after which `cancelled` answers `true`.
    stop_after: Option<usize>,
    ranges: RefCell<usize>,
}

impl Progress for Recorder {
    fn file_started(&self, index: usize, of: usize, relative_path: &Path, bytes: u64) {
        self.events.borrow_mut().push(format!("start {index}/{of} {} {bytes}", relative_path.display()));
    }
    fn file_progress(&self, done_bytes: u64) {
        self.events.borrow_mut().push(format!("at {done_bytes}"));
    }
    fn file_done(&self, in_bytes: u64, out_bytes: u64) {
        self.events.borrow_mut().push(format!("done {in_bytes} {}", out_bytes > 0));
    }
    fn message(&self, _text: &str) {}
    fn cancelled(&self) -> bool {
        self.stop_after.is_some_and(|n| *self.ranges.borrow() >= n)
    }
    fn range_done(&self, _source_bytes: u64, _written_bytes: u64) {
        *self.ranges.borrow_mut() += 1;
    }
}

#[test]
fn conversion_tells_progress_stops_when_asked_and_resumes() {
    if codec::runtime_dir(None).is_none() {
        eprintln!("skipped: no DirectStorage runtime");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (input, output, decoded) = game(root.path());
    let scan = scan(&input, &output, None, None).unwrap();
    let size = scan.files[0].archive_bytes;
    let first_end = 256 + zlib_stored(&decoded[0]).len() as u64;

    // Stopped after the first range.
    let stopped = Recorder { stop_after: Some(1), ..Recorder::default() };
    let totals = convert(&scan, &input, &output, None, &stopped).unwrap();
    assert!(totals.cancelled);
    assert_eq!((totals.ranges, totals.files), (1, 0));
    assert_eq!(
        *stopped.events.borrow(),
        [format!("start 0/1 data\\one.rpf {size}"), format!("at {first_end}"), format!("done {} true", decoded[0].len())]
    );

    // Resumed: the second range only, then the file's whole store.
    let rest = Recorder::default();
    let totals = convert(&scan, &input, &output, None, &rest).unwrap();
    assert!(!totals.cancelled);
    assert_eq!((totals.ranges, totals.files, totals.refused), (1, 1, 0));
    let all: u64 = decoded.iter().map(|d| d.len() as u64).sum();
    assert_eq!(
        *rest.events.borrow(),
        [format!("start 0/1 data\\one.rpf {size}"), format!("at {size}"), format!("at {size}"), format!("done {all} true")]
    );

    // The store holds both, and the stats a ratio for the next scan.
    let dir = output.join("data\\one.rpf.gdeflate");
    let (header, _) = Header::of(&input.canonicalize().unwrap(), Path::new("data\\one.rpf")).unwrap();
    let kept = store::kept(&dir, &header).unwrap();
    assert_eq!(kept.iter().map(|e| e.decoded as usize).collect::<Vec<_>>(), decoded.iter().map(Vec::len).collect::<Vec<_>>());
    let again = super::scan(&input, &output, None, None).unwrap();
    assert_eq!((again.files[0].done_ranges, again.files[0].done_bytes), (2, all));
    assert_eq!(needed(&again), 0);
    assert!(again.measured.is_some_and(|m| m.destination == all && m.written > 0));
}
