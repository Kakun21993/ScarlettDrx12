//! What the converter's window asks of the conversion library, and a stand-in for it.
//!
//! The window knows nothing of archives, ranges or GDeflate: it finds the game (`detect`),
//! lists what can be converted (`scan`), compares the space it needs with what the output
//! volume has (`space`, `needed`), asks whether the codec can be loaded (`ready`) and runs
//! one conversion (`convert`), told how far it got through `Progress`. `repack.rs` is the
//! implementation over the conversion library (`darner-repack`); `Fake` is the stand-in
//! used by the tests and by `--demo`.
//!
//! The window keeps its own types; the library's scan travels inside `Scan::plan`, which
//! only the backend that made it looks into.
//!
//! The originals are never written: a conversion only reads the input folder and writes
//! side files under the output folder.

use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The game's folder and the folder the converted data goes to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Folders {
    pub input: PathBuf,
    pub output: PathBuf,
}

/// One archive of the input folder.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileItem {
    /// Relative to the input folder.
    pub relative_path: PathBuf,
    /// The archive's own size: what the overall bar counts.
    pub archive_bytes: u64,
    /// Compressed ranges inside it that a conversion rewrites.
    pub ranges: usize,
    /// Their summed size as stored now.
    pub compressed_bytes: u64,
    /// Their summed decoded size.
    pub decoded_bytes: u64,
    /// Ranges an earlier conversion already wrote, and their decoded bytes.
    pub done_ranges: usize,
    pub done_bytes: u64,
    /// Whether its ranges are known. A file without is left out (it is in `Scan::skipped`
    /// with the reason) and not converted.
    pub known: bool,
}

/// What the backend that made a scan keeps of it for the conversion.
#[derive(Clone)]
pub struct Plan(pub Arc<dyn Any + Send + Sync>);

impl std::fmt::Debug for Plan {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("Plan")
    }
}

impl PartialEq for Plan {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Plan {}

/// What a scan of the input folder found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scan {
    pub files: Vec<FileItem>,
    /// Sum of `archive_bytes` over the known `files`.
    pub total_bytes: u64,
    /// Files left out, each with the reason.
    pub skipped: Vec<(PathBuf, String)>,
    pub plan: Option<Plan>,
}

/// What a conversion read and wrote in this run, over the files it handled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub in_bytes: u64,
    pub out_bytes: u64,
    pub files: usize,
}

/// How a conversion reports. Called from the conversion's own thread.
pub trait Progress: Sync {
    /// Known file `index` (counted from 0) of `of` is begun; `bytes` is its `archive_bytes`.
    fn file_started(&self, index: usize, of: usize, relative_path: &Path, bytes: u64);
    /// Bytes of the current file handled so far (0 to its `bytes`), work of earlier runs
    /// included.
    fn file_progress(&self, done_bytes: u64);
    /// The current file is finished or stopped: read `in_bytes`, wrote `out_bytes` in this run.
    fn file_done(&self, in_bytes: u64, out_bytes: u64);
    /// A line for the window's status line.
    fn message(&self, text: &str);
    /// Whether the user asked to stop. A conversion that sees it returns soon; the window
    /// shows the run as cancelled with what it read and wrote.
    fn cancelled(&self) -> bool;
}

pub trait Backend: Send + Sync {
    /// The game's folder when `exe_dir` (the tool's own folder) is it, with the output
    /// folder beside it (`output_beside`).
    fn detect(&self, exe_dir: &Path) -> Option<Folders>;
    /// What there is to convert from `input`, and what of it `output` holds already.
    fn scan(&self, input: &Path, output: &Path) -> Result<Scan, String>;
    /// Free bytes on the output folder's volume (of its nearest existing parent when it
    /// does not exist yet).
    fn space(&self, output: &Path) -> Result<u64, String>;
    /// Bytes the conversion of what `scan` has left needs, and whether that is measured by
    /// an earlier conversion (true) or the worst case (false).
    fn needed(&self, scan: &Scan) -> (u64, bool);
    /// Whether a conversion can run at all; the reason when not (the codec is missing).
    fn ready(&self) -> Result<(), String>;
    fn convert(&self, scan: &Scan, input: &Path, output: &Path, progress: &dyn Progress) -> Result<Totals, String>;
}

/// The output folder for a game in `game`: a new folder beside it, named after it with
/// `-GDeflate` (`D:\Game.v1` -> `D:\Game.v1-GDeflate`). None for a drive's root.
pub fn output_beside(game: &Path) -> Option<PathBuf> {
    let name = game.file_name()?;
    let mut out = name.to_os_string();
    out.push("-GDeflate");
    Some(game.parent()?.join(out))
}

/// A stand-in that converts nothing: a fixed list of files, a fixed free space, and a
/// conversion that only waits and reports. Its first conversion "measures" the space
/// needed, as the library does.
pub struct Fake {
    /// What `detect` answers, whatever folder it is asked about.
    pub game: Option<PathBuf>,
    pub files: Vec<FileItem>,
    pub free: u64,
    /// Simulated speed; `None` converts without waiting (tests).
    pub bytes_per_second: Option<u64>,
    /// Bytes written for 100 read.
    pub percent_written: u64,
    measured: Mutex<Option<u64>>,
}

/// Parts a fake file is reported in.
const STEPS: u64 = 16;

impl Fake {
    pub fn new(game: Option<PathBuf>, files: Vec<FileItem>, free: u64) -> Self {
        Self { game, files, free, bytes_per_second: None, percent_written: 55, measured: Mutex::new(None) }
    }

    /// The `--demo` set: 24 made-up archives of 6.6 GB in all (three of them left out),
    /// converted in about 12 seconds; `short` leaves the output volume too little room.
    pub fn demo(short: bool) -> Self {
        let files = (0..24u64)
            .map(|i| {
                let archive_bytes = (60 + (i * 37) % 500) * 1_000_000;
                let known = i % 7 != 3;
                FileItem {
                    relative_path: PathBuf::from(format!("data\\pack-{:02}.bin", i + 1)),
                    archive_bytes,
                    ranges: if known { 200 + (i as usize * 13) % 900 } else { 0 },
                    compressed_bytes: if known { archive_bytes * 9 / 10 } else { 0 },
                    decoded_bytes: if known { archive_bytes * 2 } else { 0 },
                    known,
                    ..FileItem::default()
                }
            })
            .collect();
        let game = PathBuf::from(r"C:\Games\Example.v1");
        let free = if short { 2_500_000_000 } else { 180_000_000_000 };
        let mut fake = Self::new(Some(game), files, free);
        fake.bytes_per_second = Some(500_000_000);
        fake
    }

    fn wait(&self, bytes: u64) {
        if let Some(speed) = self.bytes_per_second.filter(|s| *s > 0) {
            std::thread::sleep(Duration::from_secs_f64(bytes as f64 / speed as f64));
        }
    }
}

impl Backend for Fake {
    fn detect(&self, _exe_dir: &Path) -> Option<Folders> {
        let game = self.game.clone()?;
        let output = output_beside(&game)?;
        Some(Folders { input: game, output })
    }

    fn scan(&self, input: &Path, _output: &Path) -> Result<Scan, String> {
        if input.as_os_str().is_empty() {
            return Err("no input folder".into());
        }
        let total_bytes = self.files.iter().filter(|f| f.known).map(|f| f.archive_bytes).sum();
        let skipped = (self.files.iter().filter(|f| !f.known))
            .map(|f| (f.relative_path.clone(), "needs a request log or an entry table".to_string()))
            .collect();
        Ok(Scan { files: self.files.clone(), total_bytes, skipped, plan: None })
    }

    fn space(&self, _output: &Path) -> Result<u64, String> {
        Ok(self.free)
    }

    fn needed(&self, scan: &Scan) -> (u64, bool) {
        match *self.measured.lock().unwrap_or_else(|e| e.into_inner()) {
            Some(bytes) => (bytes, true),
            None => (scan.total_bytes, false),
        }
    }

    fn ready(&self) -> Result<(), String> {
        Ok(())
    }

    fn convert(&self, scan: &Scan, _input: &Path, _output: &Path, progress: &dyn Progress) -> Result<Totals, String> {
        let mut totals = Totals::default();
        let files: Vec<&FileItem> = scan.files.iter().filter(|f| f.known).collect();
        progress.message("Converting (demo: nothing is read or written).");
        for (index, file) in files.iter().enumerate() {
            progress.file_started(index, files.len(), &file.relative_path, file.archive_bytes);
            let step = file.archive_bytes.div_ceil(STEPS).max(1);
            let mut done = 0;
            while done < file.archive_bytes {
                if progress.cancelled() {
                    return Err("cancelled".into());
                }
                let part = step.min(file.archive_bytes - done);
                self.wait(part);
                done += part;
                progress.file_progress(done);
            }
            let written = file.archive_bytes * self.percent_written / 100;
            progress.file_done(file.archive_bytes, written);
            totals.in_bytes += file.archive_bytes;
            totals.out_bytes += written;
            totals.files += 1;
        }
        *self.measured.lock().unwrap_or_else(|e| e.into_inner()) = Some(totals.out_bytes);
        progress.message("Demo conversion finished.");
        Ok(totals)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn output_folder_sits_beside_the_game_with_gdeflate_added() {
        assert_eq!(output_beside(Path::new(r"D:\Game.v1")), Some(PathBuf::from(r"D:\Game.v1-GDeflate")));
        assert_eq!(
            output_beside(Path::new(r"E:\Games\Some Game")),
            Some(PathBuf::from(r"E:\Games\Some Game-GDeflate"))
        );
        assert_eq!(output_beside(Path::new(r"D:\")), None);
    }

    struct Count(AtomicUsize);
    impl Progress for Count {
        fn file_started(&self, _: usize, _: usize, _: &Path, _: u64) {}
        fn file_progress(&self, _: u64) {}
        fn file_done(&self, _: u64, _: u64) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
        fn message(&self, _: &str) {}
        fn cancelled(&self) -> bool {
            false
        }
    }

    #[test]
    fn fake_measures_the_space_at_its_first_conversion() {
        let mut fake = Fake::demo(false);
        fake.bytes_per_second = None;
        let scan = fake.scan(Path::new("in"), Path::new("out")).unwrap();
        assert_eq!(fake.needed(&scan), (scan.total_bytes, false));
        let count = Count(AtomicUsize::new(0));
        let totals = fake.convert(&scan, Path::new("in"), Path::new("out"), &count).unwrap();
        assert_eq!(count.0.load(Ordering::Relaxed), scan.files.len() - scan.skipped.len());
        assert_eq!(fake.needed(&scan), (totals.out_bytes, true));
    }
}
