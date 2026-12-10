use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use darner_core::FastHashMap;

use crate::Converter;

/// Buffered disk I/O chunk size (128 KiB) for uncompressed cache reads and writes.
const IO_BUFFER_BYTES: usize = 128 << 10;

/// Identifies one conversion result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CacheKey(blake3::Hash);

impl CacheKey {
    pub fn new(converter: &dyn Converter, input: &[u8]) -> Self {
        Self::from_parts(converter, &[input])
    }

    /// Hashes the input parts in order as if they were concatenated.
    pub fn from_parts(converter: &dyn Converter, parts: &[&[u8]]) -> Self {
        let mut h = blake3::Hasher::new();
        h.update(converter.id().as_bytes());
        h.update(&[0]);
        h.update(&converter.version().to_le_bytes());
        for part in parts {
            h.update(part);
        }
        Self(h.finalize())
    }

    #[must_use]
    pub fn to_hex(&self) -> String {
        self.0.to_hex().to_string()
    }

    pub fn from_hex(hex: &str) -> Option<Self> {
        blake3::Hash::from_hex(hex.as_bytes()).ok().map(Self)
    }
}

// Only in-flight keys occupy the registry. A hit never takes this lock.
type Gate = Mutex<()>;
type Gates = FastHashMap<PathBuf, Weak<Gate>>;

fn gates() -> &'static Mutex<Gates> {
    static GATES: OnceLock<Mutex<Gates>> = OnceLock::new();
    GATES.get_or_init(Mutex::default)
}

/// A lease keeps the per-output gate alive while the caller is working or
/// waiting. The registry lock is never held during conversion or file I/O.
struct Flight {
    path: PathBuf,
    gate: Option<Arc<Gate>>,
}

impl Flight {
    fn acquire(path: &Path) -> Self {
        let mut entries = gates().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let gate = entries.get(path).and_then(Weak::upgrade).unwrap_or_else(|| {
            let gate = Arc::new(Mutex::new(()));
            entries.insert(path.to_owned(), Arc::downgrade(&gate));
            gate
        });
        Self { path: path.to_owned(), gate: Some(gate) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.gate.as_ref().expect("live lease").lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        // Drop the strong reference while the registry is locked. Otherwise
        // two simultaneous final drops could both observe another owner and
        // leave a dead entry behind.
        let mut entries = gates().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        drop(self.gate.take());
        if entries.get(&self.path).is_some_and(|gate| gate.strong_count() == 0) {
            entries.remove(&self.path);
        }
    }
}

/// Content-addressed store under the user's cache directory.
#[derive(Debug, Clone)]
pub struct Cache {
    root: PathBuf,
    /// Canonical root resolved once on open so miss gates avoid repeated syscalls.
    canonical_root: Arc<PathBuf>,
    /// Known on-disk entries: `(exact_byte_len, marked_used_this_run)`.
    known: Arc<RwLock<FastHashMap<CacheKey, (u64, bool)>>>,
    /// True once `load_index` has scanned the on-disk two-hex-char buckets.
    index_loaded: Arc<AtomicBool>,
}

impl Cache {
    /// Opens (creating) a cache at `root`. Refuses locations inside the repo.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        darner_core::ensure_outside_repo(&root)?;
        std::fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
        let _ = File::create_new(root.join(TOUCHED_SINCE));
        let canonical_root = Arc::new(std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone()));
        Ok(Self {
            root,
            canonical_root,
            known: Arc::new(RwLock::new(FastHashMap::default())),
            index_loaded: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Scans the cache's two-hex-char subdirectories into the in-memory `FastHashMap`
    /// index so warm-boot lookups can skip already-cached entries in `O(1)`.
    #[must_use]
    pub fn load_index(&self) -> usize {
        let mut scanned: FastHashMap<CacheKey, (u64, bool)> = FastHashMap::default();
        let Ok(buckets) = std::fs::read_dir(&self.root) else {
            return 0;
        };
        let mut full_hex = String::with_capacity(64);
        for bucket in buckets.flatten() {
            let prefix_os = bucket.file_name();
            let Some(prefix) = prefix_os.to_str() else {
                continue;
            };
            if prefix.len() != 2 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            if !bucket.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(bucket.path()) else {
                continue;
            };
            for entry in entries.flatten() {
                let tail_os = entry.file_name();
                let Some(tail) = tail_os.to_str() else {
                    continue;
                };
                if tail.starts_with('.') || tail.len() != 62 {
                    continue;
                }
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                full_hex.clear();
                full_hex.push_str(prefix);
                full_hex.push_str(tail);
                if let Some(key) = CacheKey::from_hex(&full_hex) {
                    scanned.insert(key, (meta.len(), false));
                }
            }
        }
        let mut known = self.known.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        known.reserve(scanned.len());
        for (key, meta) in scanned {
            known.entry(key).or_insert(meta);
        }
        known.shrink_to_fit();
        let count = known.len();
        self.index_loaded.store(true, Ordering::Release);
        count
    }

    /// Returns true once `load_index` has populated the in-memory index (unless cleared by `prune`).
    #[must_use]
    pub fn index_loaded(&self) -> bool {
        self.index_loaded.load(Ordering::Acquire)
    }

    /// Returns true if `key` is currently present in the in-memory index.
    #[must_use]
    pub fn contains(&self, key: &CacheKey) -> bool {
        self.known
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(key)
    }

    /// Reads an uncompressed cache entry with a single exact pre-allocated buffer
    /// and a 128 KiB `BufReader`, maintaining the in-memory known-key index so
    /// repeated hits skip redundant `metadata` and `touch` syscalls.
    #[must_use]
    pub fn read_cached(&self, key: &CacheKey) -> Option<Vec<u8>> {
        let indexed = self
            .known
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .copied();
        let path = self.path_for(key);
        let file = if let Ok(file) = File::open(&path) { file } else {
            if indexed.is_some() {
                self.forget(key);
            }
            return None;
        };
        let (cap, already_marked) = if let Some((len, marked)) = indexed { (usize::try_from(len).ok()?, marked) } else {
            let meta = file.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            touch(&path, &meta);
            (usize::try_from(meta.len()).ok()?, true)
        };
        let mut out = Vec::with_capacity(cap);
        let mut reader = BufReader::with_capacity(IO_BUFFER_BYTES.min(cap.max(4096)), file);
        if reader.read_to_end(&mut out).is_err() {
            self.forget(key);
            return None;
        }
        if !already_marked {
            Self::mark_used(&path);
        }
        let len = out.len() as u64;
        if indexed != Some((len, true)) {
            self.known
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(*key, (len, true));
        }
        Some(out)
    }

    /// Evicts `key` from the in-memory known-key index when an entry is removed or invalid.
    pub fn forget(&self, key: &CacheKey) {
        self.known
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(key);
    }

    /// Reclaims excess capacity in the in-memory known-key index after batch passes.
    pub fn trim_index(&self) {
        self.known
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .shrink_to_fit();
    }

    /// Marks an entry read without [`Cache::get_or_convert`] used, for
    /// [`Cache::prune`].
    pub fn mark_used(path: &Path) {
        if let Ok(meta) = std::fs::metadata(path) {
            touch(path, &meta);
        }
    }

    #[must_use]
    pub fn path_for(&self, key: &CacheKey) -> PathBuf {
        let hex = key.to_hex();
        self.root.join(&hex[..2]).join(&hex[2..])
    }

    /// Returns the cached output for `input`, converting it first if needed.
    pub fn get_or_convert(&self, converter: &dyn Converter, input: &[u8]) -> Result<PathBuf> {
        let looking = darner_tracy::zone!("cache: look up");
        let key = CacheKey::new(converter, input);
        let path = self.path_for(&key);
        let found = std::fs::metadata(&path).ok().filter(std::fs::Metadata::is_file);
        // The look-up zone ends here, so it does not cover a conversion.
        drop(looking);
        if let Some(meta) = found {
            tracing::trace!(converter = converter.id(), key = %key.to_hex(), "cache hit");
            touch(&path, &meta);
            let len = meta.len();
            let existing = self
                .known
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&key)
                .copied();
            if existing != Some((len, true)) {
                self.known
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(key, (len, true));
            }
            return Ok(path);
        }
        // Hash-identical misses in the same cache share one conversion using
        // the canonical root resolved once on open.
        let gate_path = self
            .canonical_root
            .join(path.strip_prefix(&self.root).expect("cache key is under root"));
        let flight = Flight::acquire(&gate_path);
        let _guard = flight.lock();
        // A preceding converter may have published while we were waiting.
        if let Ok(meta) = std::fs::metadata(&path)
            && meta.is_file()
        {
            self.known
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key, (meta.len(), true));
            return Ok(path);
        }
        let len = Self::publish(&path, converter, input)?;
        self.known
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, (len, true));
        Ok(path)
    }

    /// Convert and atomically publish without looking for an existing entry.
    pub fn convert_and_store(&self, key: &CacheKey, converter: &dyn Converter, input: &[u8]) -> Result<()> {
        let len = Self::publish(&self.path_for(key), converter, input)?;
        self.known
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(*key, (len, true));
        Ok(())
    }

    fn publish(path: &Path, converter: &dyn Converter, input: &[u8]) -> Result<u64> {
        let mut output = match catch_unwind(AssertUnwindSafe(|| converter.convert(input))) {
            Ok(res) => res.with_context(|| format!("converter {} v{}", converter.id(), converter.version()))?,
            Err(payload) => {
                let msg = payload
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("unknown panic");
                anyhow::bail!("converter {} v{} panicked: {msg}", converter.id(), converter.version());
            }
        };
        output.shrink_to_fit();
        let len = output.len() as u64;
        let _zone = darner_tracy::zone!("cache: write");
        let dir = path.parent().expect("hashed path has a parent");
        std::fs::create_dir_all(dir)?;
        // Write-then-rename so readers never see partial output.
        let (tmp, file) = tempfile_in(dir)?;
        let written = {
            let mut writer = BufWriter::with_capacity(IO_BUFFER_BYTES.min(output.len().max(4096)), file);
            writer.write_all(&output).and_then(|()| writer.flush())
        };
        if let Err(error) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(error.into());
        }
        publish_staging(&tmp, path, |staging, destination| {
            std::fs::rename(staging, destination)
        })?;
        Ok(len)
    }

    /// Removes the entries not used for `max_age`, and returns how many
    /// were kept and removed. Hits mark an entry used ([`touch`]) only since
    /// [`TOUCHED_SINCE`] was made, so nothing goes before that is `max_age`
    /// old. An entry whose age is not known, and one that cannot be removed,
    /// are kept. A staging file (`.tmp-*`) goes by its age too: the shortest
    /// `max_age` in use is a day, and a write takes far less, so one that old
    /// was left by a run that stopped before its rename.
    pub fn prune(&self, max_age: Duration) -> (u64, u64) {
        let (mut kept, mut pruned) = (0, 0);
        let since = self.root.join(TOUCHED_SINCE);
        let age = |path: &Path| {
            std::fs::metadata(path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
        };
        if age(&since).is_none() {
            let _ = File::create_new(&since);
        }
        let ready = age(&since).is_some_and(|a| a >= max_age);
        for dir in std::fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
        {
            if !dir.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            for entry in std::fs::read_dir(dir.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                let old = ready && age(&entry.path()).is_some_and(|a| a > max_age);
                if old && std::fs::remove_file(entry.path()).is_ok() {
                    pruned += 1;
                } else {
                    kept += 1;
                }
            }
        }
        tracing::info!(cache = "<path>", kept, pruned, "cache pruned");
        if pruned > 0 {
            let mut known = self.known.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            known.clear();
            known.shrink_to_fit();
            self.index_loaded.store(false, Ordering::Release);
            drop(known);
            self.mark_pruned();
        }
        (kept, pruned)
    }

    /// The time of the last prune that removed something, as nanoseconds since the epoch in
    /// text; "0" when none did. A list that vouches for entries (the preload's list of finished
    /// files) is void when it was made under another value.
    #[must_use]
    pub fn pruned_at(&self) -> String {
        std::fs::read_to_string(self.root.join(PRUNED_AT))
            .ok()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "0".to_owned())
    }

    /// Writes the time now to [`PRUNED_AT`], through a staging file and a rename as an entry is.
    /// A failure leaves the old value; it is not an error of the prune.
    fn mark_pruned(&self) {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos().max(1));
        let Ok((tmp, mut file)) = tempfile_in(&self.root) else {
            return;
        };
        let written = file.write_all(nanos.to_string().as_bytes());
        drop(file);
        if written.is_err() || std::fs::rename(&tmp, self.root.join(PRUNED_AT)).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// In a cache's folder: when a prune last removed an entry ([`Cache::pruned_at`]).
const PRUNED_AT: &str = "pruned-at";

/// Made in a cache's folder when a build that marks hits ([`touch`]) first
/// opens it.
const TOUCHED_SINCE: &str = "touched-since";

/// Marks a hit entry used, for [`Cache::prune`]. Once a day at most.
fn touch(path: &Path, meta: &std::fs::Metadata) {
    const DAY: Duration = Duration::from_hours(24);
    if meta
        .modified()
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|a| a > DAY)
        && let Ok(file) = File::options().write(true).open(path)
    {
        let _ = file.set_modified(SystemTime::now());
    }
}

fn publish_staging(
    staging: &Path,
    destination: &Path,
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    if let Err(error) = rename(staging, destination) {
        let _ = std::fs::remove_file(staging);
        // Another publisher may have won the rename race (notably on Windows).
        // Return its file to the existing decode validation, but do not hide
        // the rename error when no regular file was published.
        if destination.is_file() {
            return Ok(());
        }
        return Err(error);
    }
    Ok(())
}

fn tempfile_in(dir: &Path) -> io::Result<(PathBuf, File)> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    create_tempfile_in(dir, &COUNTER)
}

fn create_tempfile_in(dir: &Path, counter: &AtomicU64) -> io::Result<(PathBuf, File)> {
    // An interrupted writer can leave a file behind, and process IDs are
    // reused. Keep it intact and try a new name rather than failing a miss.
    for _ in 0..128 {
        let n = counter.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(".tmp-{}-{n}", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a unique cache staging file after 128 attempts",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Upper {
        version: u32,
        runs: AtomicUsize,
    }

    impl Converter for Upper {
        fn id(&self) -> &'static str {
            "test.upper"
        }
        fn version(&self) -> u32 {
            self.version
        }
        fn convert(&self, input: &[u8]) -> Result<Vec<u8>> {
            self.runs.fetch_add(1, Ordering::Relaxed);
            Ok(input.to_ascii_uppercase())
        }
    }

    #[test]
    fn converts_once_then_hits() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = Cache::open(tmp.path().join("cache")).unwrap();
        let conv = Upper {
            version: 1,
            runs: AtomicUsize::new(0),
        };
        let a = cache.get_or_convert(&conv, b"abc").unwrap();
        let b = cache.get_or_convert(&conv, b"abc").unwrap();
        assert_eq!(a, b);
        assert_eq!(std::fs::read(&a).unwrap(), b"ABC");
        assert_eq!(conv.runs.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn concurrent_identical_misses_share_one_conversion() {
        struct SlowUpper(AtomicUsize);
        impl Converter for SlowUpper {
            fn id(&self) -> &'static str { "test.slow-upper" }
            fn version(&self) -> u32 { 1 }
            fn convert(&self, input: &[u8]) -> Result<Vec<u8>> {
                self.0.fetch_add(1, Ordering::Relaxed);
                std::thread::sleep(std::time::Duration::from_millis(40));
                Ok(input.to_ascii_uppercase())
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("cache");
        let cache = Cache::open(&root).unwrap();
        let converter = SlowUpper(AtomicUsize::new(0));
        let input = vec![b'a'; 1 << 20];
        const WORKERS: usize = 32;
        let start = std::sync::Barrier::new(WORKERS);
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..WORKERS).map(|_| {
                let cache = Cache::open(&root).unwrap();
                let (start, converter, input) = (&start, &converter, &input);
                scope.spawn(move || {
                    start.wait();
                    cache.get_or_convert(converter, input).unwrap()
                })
            }).collect();
            let expected = cache.path_for(&CacheKey::new(&converter, &input));
            for worker in workers {
                assert_eq!(worker.join().unwrap(), expected);
            }
            assert_eq!(std::fs::read(&expected).unwrap(), vec![b'A'; input.len()]);
            let gate_path = std::fs::canonicalize(&root).unwrap().join(expected.strip_prefix(&root).unwrap());
            assert!(!gates().lock().unwrap().contains_key(&gate_path));
        });
        assert_eq!(converter.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn independent_keys_do_not_share_a_gate_and_registry_drains() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        let first = Flight::acquire(&a);
        let same = Flight::acquire(&a);
        let other = Flight::acquire(&b);
        assert!(Arc::ptr_eq(first.gate.as_ref().unwrap(), same.gate.as_ref().unwrap()));
        assert!(!Arc::ptr_eq(first.gate.as_ref().unwrap(), other.gate.as_ref().unwrap()));
        let held = first.lock();
        assert!(other.gate.as_ref().unwrap().try_lock().is_ok());
        assert!(same.gate.as_ref().unwrap().try_lock().is_err());
        drop(held);
        drop(first);
        drop(same);
        drop(other);
        let entries = gates().lock().unwrap();
        assert!(!entries.contains_key(&a));
        assert!(!entries.contains_key(&b));
    }

    #[test]
    fn failed_conversion_releases_gate_for_retry() {
        struct Retry(AtomicUsize);
        impl Converter for Retry {
            fn id(&self) -> &'static str { "test.retry" }
            fn version(&self) -> u32 { 1 }
            fn convert(&self, input: &[u8]) -> Result<Vec<u8>> {
                if self.0.fetch_add(1, Ordering::Relaxed) == 0 {
                    anyhow::bail!("first conversion failed");
                }
                Ok(input.to_vec())
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let cache = Cache::open(tmp.path().join("cache")).unwrap();
        let converter = Retry(AtomicUsize::new(0));
        assert!(cache.get_or_convert(&converter, b"retry").is_err());
        let path = cache.get_or_convert(&converter, b"retry").unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"retry");
        assert_eq!(converter.0.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn failed_publication_removes_the_staging_file() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = Cache::open(tmp.path().join("cache")).unwrap();
        let conv = Upper {
            version: 1,
            runs: AtomicUsize::new(0),
        };
        let path = cache.path_for(&CacheKey::new(&conv, b"abc"));
        std::fs::create_dir_all(&path).unwrap();

        assert!(cache.get_or_convert(&conv, b"abc").is_err());
        assert!(path.is_dir());
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[cfg(windows)]
    #[test]
    fn accepts_entry_published_concurrently_while_open() {
        use std::os::windows::fs::OpenOptionsExt;

        struct RacingUpper {
            cache: Cache,
            held: std::sync::Mutex<Option<std::fs::File>>,
        }

        impl Converter for RacingUpper {
            fn id(&self) -> &'static str {
                "test.upper"
            }
            fn version(&self) -> u32 {
                1
            }
            fn convert(&self, input: &[u8]) -> Result<Vec<u8>> {
                let output = input.to_ascii_uppercase();
                let key = CacheKey::new(self, input);
                let path = self.cache.path_for(&key);
                let dir = path.parent().unwrap();
                std::fs::create_dir_all(dir)?;
                std::fs::write(&path, &output)?;
                // FILE_SHARE_READ permits readers but prevents replacement while held.
                *self.held.lock().unwrap() = Some(
                    std::fs::OpenOptions::new()
                        .read(true)
                        .share_mode(1)
                        .open(&path)?,
                );
                let (probe, mut probe_file) = tempfile_in(dir)?;
                probe_file.write_all(&output)?;
                drop(probe_file);
                assert!(
                    std::fs::rename(&probe, &path).is_err(),
                    "the open reader must prevent replacing the published entry"
                );
                std::fs::remove_file(probe)?;
                Ok(output)
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let cache = Cache::open(tmp.path().join("cache")).unwrap();
        let conv = RacingUpper {
            cache: cache.clone(),
            held: std::sync::Mutex::new(None),
        };
        let path = cache.get_or_convert(&conv, b"abc").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"ABC");
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn rename_race_returns_the_other_publishers_file() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let destination = dir.path().join("destination");
        std::fs::write(&staging, b"local output").unwrap();

        publish_staging(&staging, &destination, |_, _| {
            std::fs::write(&destination, b"other publisher output").unwrap();
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "destination was published first",
            ))
        })
        .unwrap();

        assert_eq!(
            std::fs::read(&destination).unwrap(),
            b"other publisher output"
        );
        assert!(!staging.exists());
    }

    #[test]
    fn failed_rename_without_a_destination_returns_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let destination = dir.path().join("destination");
        std::fs::write(&staging, b"local output").unwrap();

        let error = publish_staging(&staging, &destination, |_, _| {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "rename failed",
            ))
        })
        .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(!destination.exists());
        assert!(!staging.exists());
    }

    #[test]
    fn staging_retries_collisions_without_changing_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let counter = AtomicU64::new(0);
        for n in 0..2 {
            std::fs::write(
                dir.path().join(format!(".tmp-{}-{n}", std::process::id())),
                b"stale",
            )
            .unwrap();
        }

        let (path, mut file) = create_tempfile_in(dir.path(), &counter).unwrap();
        file.write_all(b"fresh").unwrap();
        drop(file);
        assert_eq!(
            path.file_name().unwrap(),
            format!(".tmp-{}-2", std::process::id()).as_str()
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"fresh");
        for n in 0..2 {
            assert_eq!(
                std::fs::read(dir.path().join(format!(".tmp-{}-{n}", std::process::id()))).unwrap(),
                b"stale"
            );
        }
        assert_eq!(counter.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn staging_collision_retries_are_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let counter = AtomicU64::new(0);
        for n in 0..128 {
            std::fs::write(
                dir.path().join(format!(".tmp-{}-{n}", std::process::id())),
                b"stale",
            )
            .unwrap();
        }

        let error = create_tempfile_in(dir.path(), &counter).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(counter.load(Ordering::Relaxed), 128);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 128);
    }

    #[test]
    fn staging_does_not_retry_other_io_errors() {
        let dir = tempfile::tempdir().unwrap();
        let counter = AtomicU64::new(0);
        let missing = dir.path().join("missing");

        let error = create_tempfile_in(&missing, &counter).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        assert!(!missing.exists());
    }

    #[test]
    fn prune_removes_old_entries_only_once_hits_are_marked() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = Cache::open(tmp.path()).unwrap();
        let conv = Upper {
            version: 1,
            runs: AtomicUsize::new(0),
        };
        let entry = cache.get_or_convert(&conv, b"old").unwrap();
        let staging = entry.with_file_name(".tmp-1-0");
        std::fs::write(&staging, b"").unwrap();
        let writing = entry.with_file_name(".tmp-2-0");
        std::fs::write(&writing, b"").unwrap();
        let hour = Duration::from_secs(3600);
        let past = SystemTime::now() - 2 * hour;
        for path in [&entry, &staging] {
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(past)
                .unwrap();
        }
        assert_eq!(cache.prune(hour), (3, 0), "hits not marked for an hour yet");
        let since = tmp.path().join(TOUCHED_SINCE);
        File::options()
            .write(true)
            .open(&since)
            .unwrap()
            .set_modified(past)
            .unwrap();
        assert_eq!(cache.prune(hour), (1, 2));
        assert!(!entry.exists() && !staging.exists(), "a staging file left behind goes too");
        assert!(writing.exists(), "a fresh staging file, maybe still being written, stays");
    }

    #[test]
    fn prune_that_removes_writes_pruned_at() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = Cache::open(tmp.path()).unwrap();
        let conv = Upper {
            version: 1,
            runs: AtomicUsize::new(0),
        };
        assert_eq!(cache.pruned_at(), "0");
        let entry = cache.get_or_convert(&conv, b"old").unwrap();
        let hour = Duration::from_secs(3600);
        let past = SystemTime::now() - 2 * hour;
        for path in [&entry, &tmp.path().join(TOUCHED_SINCE)] {
            File::options().write(true).open(path).unwrap().set_modified(past).unwrap();
        }
        // A prune that finds nothing old leaves no marker.
        assert_eq!(cache.prune(3 * hour), (1, 0));
        assert_eq!(cache.pruned_at(), "0");
        assert_eq!(cache.prune(hour), (0, 1));
        let first = cache.pruned_at();
        assert_ne!(first, "0");
        // Another handle on the folder reads the same value.
        assert_eq!(Cache::open(tmp.path()).unwrap().pruned_at(), first);
        // The next removing prune moves it on.
        let entry = cache.get_or_convert(&conv, b"older").unwrap();
        File::options().write(true).open(&entry).unwrap().set_modified(past).unwrap();
        assert_eq!(cache.prune(hour), (0, 1));
        assert_ne!(cache.pruned_at(), first);
    }

    #[test]
    fn a_hit_marks_an_old_entry_used() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = Cache::open(tmp.path()).unwrap();
        let conv = Upper {
            version: 1,
            runs: AtomicUsize::new(0),
        };
        let entry = cache.get_or_convert(&conv, b"used").unwrap();
        let past = SystemTime::now() - Duration::from_hours(72);
        File::options()
            .write(true)
            .open(&entry)
            .unwrap()
            .set_modified(past)
            .unwrap();
        cache.get_or_convert(&conv, b"used").unwrap();
        let age = std::fs::metadata(&entry)
            .unwrap()
            .modified()
            .unwrap()
            .elapsed()
            .unwrap();
        assert!(age < Duration::from_secs(3600));
    }

    #[test]
    fn version_bump_invalidates() {
        let v1 = Upper {
            version: 1,
            runs: AtomicUsize::new(0),
        };
        let v2 = Upper {
            version: 2,
            runs: AtomicUsize::new(0),
        };
        assert_ne!(CacheKey::new(&v1, b"x"), CacheKey::new(&v2, b"x"));
    }

    #[test]
    fn refuses_cache_inside_repo() {
        let inside = Path::new(env!("CARGO_MANIFEST_DIR")).join("cache");
        assert!(Cache::open(inside).is_err());
    }

    #[test]
    fn load_index_populates_fast_lookup_and_ignores_staging_files() {
        let tmp = tempfile::tempdir().unwrap();
        let conv = Upper {
            version: 1,
            runs: AtomicUsize::new(0),
        };
        let first = Cache::open(tmp.path()).unwrap();
        let entry_path = first.get_or_convert(&conv, b"warm-entry").unwrap();
        let key = CacheKey::new(&conv, b"warm-entry");
        let bucket = entry_path.parent().unwrap();
        std::fs::write(bucket.join(".tmp-stale-123"), b"partial").unwrap();

        let second = Cache::open(tmp.path()).unwrap();
        assert!(!second.index_loaded());
        assert!(!second.contains(&key));
        let count = second.load_index();
        assert_eq!(count, 1);
        assert!(second.index_loaded());
        assert!(second.contains(&key));
    }

    #[test]
    fn panicking_converter_returns_error_without_poisoning_or_leaving_temp_files() {
        struct Boom;
        impl Converter for Boom {
            fn id(&self) -> &'static str {
                "test.boom"
            }
            fn version(&self) -> u32 {
                1
            }
            fn convert(&self, _: &[u8]) -> Result<Vec<u8>> {
                panic!("simulated compiler bug");
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let cache = Cache::open(tmp.path()).unwrap();
        let err = cache.get_or_convert(&Boom, b"bad-shader").unwrap_err();
        assert!(err.to_string().contains("panicked"));
        let key = CacheKey::new(&Boom, b"bad-shader");
        assert!(!cache.contains(&key));
        assert!(!cache.path_for(&key).exists());
    }
}
