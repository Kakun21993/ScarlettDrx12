//! `darner repack`: the console front end of `darner-repack` (the game's
//! compressed streaming ranges re-encoded as GDeflate side stores; its crate
//! documentation describes the stores and where ranges come from). The input
//! folder is only read.

use std::cell::Cell;
use std::path::Path;

use anyhow::Result;
use darner_repack::Progress;

/// Lines on the console, and a stop once `limit` GDeflate bytes are written.
struct Console {
    limit: u64,
    written: Cell<u64>,
    bytes: Cell<u64>,
    shown: Cell<std::time::Instant>,
}

impl Progress for Console {
    fn file_started(&self, index: usize, of: usize, relative_path: &Path, bytes: u64) {
        self.bytes.set(bytes);
        println!("[{}/{of}] {} ({:.1} MB)", index + 1, relative_path.display(), bytes as f64 / 1e6);
    }

    fn file_progress(&self, done_bytes: u64) {
        if self.shown.get().elapsed().as_secs() >= 5 {
            self.shown.set(std::time::Instant::now());
            println!("  {:.0} %", done_bytes as f64 * 100.0 / self.bytes.get().max(1) as f64);
        }
    }

    fn file_done(&self, in_bytes: u64, out_bytes: u64) {
        println!("  store: {:.1} MB decoded as {:.1} MB of GDeflate", in_bytes as f64 / 1e6, out_bytes as f64 / 1e6);
    }

    fn message(&self, text: &str) {
        println!("  {text}");
    }

    fn cancelled(&self) -> bool {
        self.written.get() >= self.limit
    }

    fn range_done(&self, _source_bytes: u64, written_bytes: u64) {
        self.written.set(self.written.get() + written_bytes);
    }
}

pub(crate) fn run(
    input: &Path,
    output: &Path,
    requests: Option<&Path>,
    entries: Option<&Path>,
    limit_gb: Option<f64>,
    runtime: Option<&Path>,
    threads: usize,
) -> Result<()> {
    let limit = limit_gb.map(|gb| (gb * 1e9) as u64).unwrap_or(u64::MAX);
    let scan = darner_repack::scan(input, output, requests, entries)?;
    let known: Vec<_> = scan.files.iter().filter(|f| f.known).collect();
    println!(
        "{} files with {} ranges known ({:.2} GB of archives), {} archives without; request log {}, entry table {}",
        known.len(),
        known.iter().map(|f| f.ranges).sum::<usize>(),
        scan.total_bytes as f64 / 1e9,
        scan.files.len() - known.len(),
        scan.requests.as_ref().map_or("none".into(), |p| p.display().to_string()),
        scan.entries.as_ref().map_or("none".into(), |p| p.display().to_string()),
    );
    if scan.skipped_requests > 0 || scan.skipped_chunks > 0 {
        println!(
            "left out: {} requests (from memory, not decoded, failed or no file), {} chunks (not zlib, or encrypted)",
            scan.skipped_requests, scan.skipped_chunks
        );
    }
    for (path, why) in &scan.skipped {
        println!("skipped: {}: {why}", path.display());
    }
    let needed = darner_repack::needed(&scan).min(limit);
    let free = darner_repack::check_space(output, needed)?;
    println!(
        "free space: {:.2} GB on the output's volume, {:.2} GB needed ({})",
        free as f64 / 1e9,
        needed as f64 / 1e9,
        if scan.measured.is_some() { "by the measured ratio" } else { "at worst" }
    );
    let console = Console { limit, written: Cell::new(0), bytes: Cell::new(0), shown: Cell::new(std::time::Instant::now()) };
    let options = darner_repack::Options { threads };
    println!("{} threads", darner_repack::threads(threads));
    let totals = darner_repack::convert_with(&scan, input, output, runtime, &options, &console)?;
    if totals.cancelled {
        println!("limit reached: stopped");
    }
    println!(
        "repacked {} ranges: {:.1} MB read, {:.1} MB decoded, {:.1} MB of GDeflate written; {} refused by the CPU decode",
        totals.ranges,
        totals.read as f64 / 1e6,
        totals.decoded as f64 / 1e6,
        totals.written as f64 / 1e6,
        totals.refused
    );
    println!(
        "{:.1} s on {} threads: {:.1} MB of input a second",
        totals.elapsed.as_secs_f64(),
        totals.threads,
        totals.read_per_second() / 1e6
    );
    Ok(())
}
