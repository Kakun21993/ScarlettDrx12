//! The window's backend over the conversion library (`darner-repack`).
//!
//! The library's scan is turned into the window's (`from_library`) and kept whole inside
//! it as the `Plan`, which `convert` hands back to the library. Files whose ranges the
//! scan could not learn are listed as left out with the reason; the library converts the
//! rest. The codec (Microsoft's DirectStorage runtime) is looked for before a conversion is
//! offered (`ready`), in the folder given with `--runtime`, else `DARNER_DSTORAGE_RUNTIME`,
//! else this program's folder, as the library looks.
//!
//! The library reports each file's store totals, earlier runs included; the window counts
//! what this run read and wrote, so `Adapter` sums the library's per-range reports instead.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::backend::{Backend, FileItem, Folders, Plan, Progress, Scan, Totals};

/// Why a file without known ranges is left out, when the library named no other reason.
const NO_RANGES: &str = "needs a request log or an entry table";

pub struct Repack {
    /// The codec runtime's folder given with `--runtime`.
    pub runtime: Option<PathBuf>,
}

/// The window's view of a library scan, which it carries along.
pub fn from_library(scan: darner_repack::Scan) -> Scan {
    let files = (scan.files.iter())
        .map(|f| FileItem {
            relative_path: f.relative_path.clone(),
            archive_bytes: f.archive_bytes,
            ranges: f.ranges,
            compressed_bytes: f.compressed_bytes,
            decoded_bytes: f.decoded_bytes,
            done_ranges: f.done_ranges,
            done_bytes: f.done_bytes,
            known: f.known,
        })
        .collect();
    let skipped = (scan.files.iter().filter(|f| !f.known))
        .map(|f| {
            let named = scan.skipped.iter().find(|(path, _)| *path == f.relative_path);
            let why = named.map_or_else(|| NO_RANGES.to_string(), |(_, why)| why.clone());
            (f.relative_path.clone(), why)
        })
        .collect();
    Scan { files, total_bytes: scan.total_bytes, skipped, plan: Some(Plan(Arc::new(scan))) }
}

fn library_scan(scan: &Scan) -> Option<&darner_repack::Scan> {
    scan.plan.as_ref()?.0.downcast_ref()
}

impl Backend for Repack {
    fn detect(&self, exe_dir: &Path) -> Option<Folders> {
        darner_repack::detect(exe_dir).map(|f| Folders { input: f.input, output: f.output })
    }

    fn scan(&self, input: &Path, output: &Path) -> Result<Scan, String> {
        darner_repack::scan(input, output, None, None).map(from_library).map_err(|e| format!("{e:#}"))
    }

    fn space(&self, output: &Path) -> Result<u64, String> {
        darner_repack::space(output).map_err(|e| format!("{e:#}"))
    }

    fn needed(&self, scan: &Scan) -> (u64, bool) {
        match library_scan(scan) {
            Some(lib) => (darner_repack::needed(lib), lib.measured.is_some()),
            None => (scan.total_bytes, false),
        }
    }

    fn ready(&self) -> Result<(), String> {
        let (place, found) = darner_repack::runtime(self.runtime.as_deref());
        if found {
            return Ok(());
        }
        let source = if self.runtime.is_some() {
            "given with --runtime"
        } else if std::env::var_os("DARNER_DSTORAGE_RUNTIME").is_some() {
            "from DARNER_DSTORAGE_RUNTIME"
        } else {
            "this program's folder"
        };
        let place = place.map_or_else(|| "no folder".to_string(), |p| p.display().to_string());
        Err(format!(
            "No GDeflate codec: dstorage.dll and dstoragecore.dll are looked for in {place} ({source}). \
             Put them there, or start with --runtime <folder>."
        ))
    }

    fn convert(&self, scan: &Scan, input: &Path, output: &Path, progress: &dyn Progress) -> Result<Totals, String> {
        let lib = library_scan(scan).ok_or("the scan was not made by the conversion library")?;
        progress.message(&format!("Converting on {} threads...", darner_repack::threads(0)));
        let adapter = Adapter { to: progress, read: Cell::new(0), written: Cell::new(0) };
        let totals = darner_repack::convert(lib, input, output, self.runtime.as_deref(), &adapter)
            .map_err(|e| format!("{e:#}"))?;
        if totals.refused > 0 {
            progress.message(&format!("{} ranges the CPU decode refused were left out.", totals.refused));
        }
        Ok(Totals { in_bytes: totals.read, out_bytes: totals.written, files: totals.files as usize })
    }
}

/// The library's reports as the window's: per file, this run's read and written bytes.
struct Adapter<'a> {
    to: &'a dyn Progress,
    read: Cell<u64>,
    written: Cell<u64>,
}

impl darner_repack::Progress for Adapter<'_> {
    fn file_started(&self, index: usize, of: usize, relative_path: &Path, bytes: u64) {
        self.read.set(0);
        self.written.set(0);
        self.to.file_started(index, of, relative_path, bytes);
    }
    fn file_progress(&self, done_bytes: u64) {
        self.to.file_progress(done_bytes);
    }
    fn file_done(&self, _store_in: u64, _store_out: u64) {
        self.to.file_done(self.read.get(), self.written.get());
    }
    fn message(&self, text: &str) {
        self.to.message(text);
    }
    fn cancelled(&self) -> bool {
        self.to.cancelled()
    }
    fn range_done(&self, source_bytes: u64, written_bytes: u64) {
        self.read.set(self.read.get() + source_bytes);
        self.written.set(self.written.get() + written_bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Found;

    #[test]
    fn space_of_a_folder_not_made_yet_is_its_volumes() {
        let root = tempfile::tempdir().unwrap();
        let backend = Repack { runtime: None };
        let later = root.path().join("not").join("yet-GDeflate");
        let free = backend.space(&later).unwrap();
        assert!(free > 0);
        assert!(!later.exists(), "asking does not make it");
        let here = backend.space(root.path()).unwrap();
        // The same volume; other programs may write in between.
        assert!(free.abs_diff(here) < 1 << 30, "{free} against {here}");
    }

    /// A game folder with one archive whose two ranges a request log beside the output
    /// names, and one archive nothing names. Made-up names and bytes.
    fn game(root: &Path) -> (PathBuf, PathBuf) {
        let input = root.join("game");
        let output = root.join("game-GDeflate");
        std::fs::create_dir_all(input.join("data")).unwrap();
        std::fs::write(input.join("data\\one.rpf"), vec![0u8; 4096]).unwrap();
        std::fs::write(input.join("two.rpf"), b"no ranges known").unwrap();
        let log = "F\t10\tQ:\\Game\\Data\\one.rpf\n\
                   R\t0\t0\t10\t256\t1000\t3000\t1\t1\t2\t3\t4\t0\t0\n\
                   R\t0\t1\t10\t1256\t500\t2000\t1\t1\t2\t3\t4\t0\t0\n";
        std::fs::write(root.join("requests.log"), log).unwrap();
        (input, output)
    }

    #[test]
    fn a_library_scan_maps_to_what_the_window_shows() {
        let root = tempfile::tempdir().unwrap();
        let (input, output) = game(root.path());
        let backend = Repack { runtime: None };
        let scan = backend.scan(&input, &output).unwrap();
        let rows: Vec<_> = scan.files.iter().map(|f| (f.relative_path.clone(), f.known, f.ranges)).collect();
        assert_eq!(rows, [(PathBuf::from("data\\one.rpf"), true, 2), (PathBuf::from("two.rpf"), false, 0)]);
        assert_eq!(scan.files[0].compressed_bytes, 1500);
        assert_eq!(scan.files[0].decoded_bytes, 5000);
        assert_eq!(scan.total_bytes, 4096);
        assert_eq!(scan.skipped, [(PathBuf::from("two.rpf"), NO_RANGES.to_string())]);
        assert!(library_scan(&scan).is_some());
        // Nothing converted yet, no stats: the worst case.
        assert_eq!(backend.needed(&scan), (5000, false));
        let found = Found::of(&scan);
        assert_eq!((found.files, found.total_bytes, found.skipped), (1, 4096, 1));
        assert_eq!(found.skipped_why.as_deref(), Some(NO_RANGES));
        assert_eq!(found.earlier, [(0, false)]);
    }

    #[test]
    fn a_missing_codec_says_where_it_is_looked_for() {
        let root = tempfile::tempdir().unwrap();
        let backend = Repack { runtime: Some(root.path().to_path_buf()) };
        let why = backend.ready().unwrap_err();
        assert!(why.contains(&root.path().display().to_string()), "{why}");
        assert!(why.contains("--runtime"), "{why}");
    }
}
