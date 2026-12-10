//! The offline batch: every shader found goes through the translator, and
//! what it cannot handle yet is tallied (decision 0003).

use std::any::Any;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashSet};
use darner_core::FastHashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::{Context, Result};
use darner_shader::emit::host::{self, Host};
use darner_shader::emit::{self, validator::Validator};
use darner_shader::structure::{self, Atom, LaneExit};
use darner_shader::{
    Container, FourCC, HwStage, NativeProgram, RootType, ShaderError, ir, native_programs,
};
use darner_shader::{io, resource};

use darner_hle::modules::d3d12x::shader_replace;

use crate::shader::{MAX_FILE, Source, sources};

mod stamps;

#[derive(Default)]
struct Tally {
    containers: usize,
    duplicates: usize,
    programs: usize,
    translated: usize,
    instructions: usize,
    structured: usize,
    vector: usize,
    guarded: usize,
    /// Guards that read a mask the pass cannot see into.
    opaque: usize,
    lane_branches: usize,
    uniform_branches: usize,
    tracked: usize,
    loaded: usize,
    built: usize,
    constant: usize,
    /// Descriptors and scalar accesses with a computed address term.
    dynamic: usize,
    scalar: usize,
    used: usize,
    /// Used-resource entries whose root parameter no descriptor traces
    /// to, by resource and root type.
    untraced_used: BTreeMap<String, usize>,
    /// Root parameters descriptors trace to that no used entry names.
    unlisted: usize,
    /// Vertex and pixel programs, and those whose I/O was raised.
    io_programs: usize,
    io_raised: usize,
    interpolated: usize,
    vertex_values: usize,
    /// Exports by target kind.
    exports: BTreeMap<&'static str, usize>,
    /// Exports still packed as f16 pairs after the export patch.
    compressed: usize,
    /// Vertex and pixel programs every earlier stage handled, and how far
    /// emission got with them.
    emit_programs: usize,
    emitted: usize,
    validated: usize,
    pipelines: usize,
    /// The same for compute programs.
    cs_programs: usize,
    cs_emitted: usize,
    cs_validated: usize,
    cs_pipelines: usize,
    /// The same for mesh programs.
    ms_programs: usize,
    ms_emitted: usize,
    ms_validated: usize,
    ms_pipelines: usize,
    /// Programs whose code was replaced by our own (the port source's `shader_replace`,
    /// `DARNER_PORTED_SHADER_REPLACE=1`).
    replaced: usize,
    /// Pixel programs emitted whose killed lanes go on with their quad, their kills (a quad
    /// without a live lane leaves there; every lane goes on), and those translated with
    /// killed lanes leaving at the kill, as before (`structure::without_live_quads`). From the port source.
    live_quads: usize,
    live_quad_kills: [usize; 2],
    live_quads_before: usize,
    /// Compute programs emitted as console waves in two host waves that meet around their LDS
    /// accesses (`emit::HostShader::lds_meetings`), and their meetings made and left out. From the port source.
    lds_split: usize,
    lds_meetings: [usize; 2],
    /// Reason → programs stopped by it, and the first one.
    failed: BTreeMap<String, (usize, String)>,
    /// With `--list`: one line per program and outcome.
    list: bool,
    lines: Vec<String>,
}

impl Tally {
    fn fail(&mut self, reason: String, example: impl FnOnce() -> String) {
        if self.list {
            let e = example();
            self.lines.push(format!("{e}  {reason}"));
            self.failed.entry(reason).or_insert((0, e)).0 += 1;
            return;
        }
        self.failed
            .entry(reason)
            .or_insert_with(|| (0, example()))
            .0 += 1;
    }

    fn merge(&mut self, other: Self) {
        self.containers += other.containers;
        self.duplicates += other.duplicates;
        self.programs += other.programs;
        self.translated += other.translated;
        self.instructions += other.instructions;
        self.structured += other.structured;
        self.vector += other.vector;
        self.guarded += other.guarded;
        self.opaque += other.opaque;
        self.lane_branches += other.lane_branches;
        self.uniform_branches += other.uniform_branches;
        self.tracked += other.tracked;
        self.loaded += other.loaded;
        self.built += other.built;
        self.constant += other.constant;
        self.dynamic += other.dynamic;
        self.scalar += other.scalar;
        self.used += other.used;
        for (k, n) in other.untraced_used {
            *self.untraced_used.entry(k).or_default() += n;
        }
        self.unlisted += other.unlisted;
        self.io_programs += other.io_programs;
        self.io_raised += other.io_raised;
        self.interpolated += other.interpolated;
        self.vertex_values += other.vertex_values;
        self.compressed += other.compressed;
        self.emit_programs += other.emit_programs;
        self.emitted += other.emitted;
        self.validated += other.validated;
        self.pipelines += other.pipelines;
        self.cs_programs += other.cs_programs;
        self.cs_emitted += other.cs_emitted;
        self.cs_validated += other.cs_validated;
        self.cs_pipelines += other.cs_pipelines;
        self.ms_programs += other.ms_programs;
        self.ms_emitted += other.ms_emitted;
        self.ms_validated += other.ms_validated;
        self.ms_pipelines += other.ms_pipelines;
        self.replaced += other.replaced;
        self.live_quads += other.live_quads;
        self.live_quad_kills[0] += other.live_quad_kills[0];
        self.live_quad_kills[1] += other.live_quad_kills[1];
        self.live_quads_before += other.live_quads_before;
        self.lds_split += other.lds_split;
        self.lds_meetings[0] += other.lds_meetings[0];
        self.lds_meetings[1] += other.lds_meetings[1];
        for (k, n) in other.exports {
            *self.exports.entry(k).or_default() += n;
        }
        self.lines.extend(other.lines);
        for (reason, (n, example)) in other.failed {
            self.failed.entry(reason).or_insert((0, example)).0 += n;
        }
    }
}

/// Emitted shaders by label, shared between threads.
type Kept = std::sync::Arc<Mutex<Vec<(String, emit::HostShader, Vec<u8>)>>>;

/// The optional checks after emission, one set per thread.
struct Checks<'a> {
    pairs: &'a [(String, String)],
    /// Shaders named in `DARNER_PAIRS` (`vs+ps,...`, label substrings),
    /// kept to build those pipelines after the walk.
    keep: Option<Kept>,
    validator: Option<Validator>,
    host: Option<(Host, emit::HostShader)>,
}

/// The port source's replacement shaders in the offline translation (`DARNER_PORTED_SHADER_REPLACE=1`, off
/// by default), as the layer applies them: read once; a folder that cannot be read is said and
/// the translation goes on without replacements.
fn replacing() -> bool {
    static OPEN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OPEN.get_or_init(|| {
        if !std::env::var("DARNER_PORTED_SHADER_REPLACE").is_ok_and(|v| v.trim() == "1") {
            return false;
        }
        match shader_replace::open() {
            Ok(()) => true,
            Err(e) => {
                println!("replaced     none: {e}");
                false
            }
        }
    })
}

/// A missing scan root is an input error. Once inside a title folder, keep
/// walking past inaccessible entries so the rest can still be translated.
fn scan_entries(root: &Path) -> impl Iterator<Item = Result<walkdir::DirEntry>> {
    walkdir::WalkDir::new(root).into_iter().filter_map(|entry| match entry {
        Err(e) if e.depth() > 0 => None,
        entry => Some(entry.context("cannot scan shader input")),
    })
}

/// `translate --warm <file>`: the containers whose hash the file names are
/// translated into the run's shader cache, on `jobs` threads; nothing is
/// made on the GPU. A run of the title then finds them there instead of
/// translating each at its first use.
pub fn warm(paths: Vec<PathBuf>, file: &Path, jobs: Option<usize>) -> Result<()> {
    // `--warm all`: every container found, whatever its hash.
    let all = file.as_os_str() == "all";
    let mut wanted: HashSet<String> = HashSet::new();
    if !all {
        let text = std::fs::read_to_string(file)?;
        for line in text.lines() {
            for word in line.split(|c: char| !c.is_ascii_hexdigit()) {
                if word.len() == 16 {
                    wanted.insert(word.to_ascii_lowercase());
                }
            }
        }
        anyhow::ensure!(!wanted.is_empty(), "no 16-digit shader hash in {}", file.display());
    }
    // `DARNER_WARM_SECONDS=<n>`: stop taking new shaders after n seconds
    // (what is done stays in the cache; the next warm-up goes on from there).
    let limit = std::env::var("DARNER_WARM_SECONDS").ok().and_then(|v| v.trim().parse::<u64>().ok());
    let cfg = darner_core::Config::load()?;
    darner_hle::modules::d3d12x::use_shader_cache(cfg.cache_subdir("shaders")?);
    let paths = crate::default_paths(paths)?;
    let threads = jobs
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, std::num::NonZero::get))
        .max(1);
    let began = std::time::Instant::now();
    // Resolve and validate the optional dump directory once. Doing this inside
    // every worker iteration performs an environment lookup and repository
    // policy check for every shader.
    let shader_save = std::env::var_os("DARNER_SHADER_SAVE").and_then(|dir| {
        let path = PathBuf::from(dir);
        darner_core::ensure_outside_repo(&path).ok().map(|()| path)
    });
    let done = Mutex::new(HashSet::new());
    let counts = [const { AtomicUsize::new(0) }; 5];
    for root in &paths {
        for entry in scan_entries(root) {
            let entry = entry?;
            // Avoid reading common texture, media, audio, and metadata packs.
            // They cannot contain shader containers and are frequent in title dumps.
            if !entry.file_type().is_file()
                || !may_hold_shaders(entry.path())
                || entry.metadata().map_or(0, |m| m.len()) > MAX_FILE
            {
                continue;
            }
            let Ok(data) = std::fs::read(entry.path()) else {
                continue;
            };
            let jobs = sources(&data);
            let next = AtomicUsize::new(0);
            std::thread::scope(|s| {
                for worker_idx in 0..threads.min(jobs.len()) {
                    let _ = std::thread::Builder::new()
                        .name(format!("darner-pipelines-{worker_idx}"))
                        .spawn_scoped(s, || {
                            while let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                                let Some(bytes) = job.bytes() else {
                                    continue;
                                };
                                let hash = blake3::hash(&bytes).to_hex()[..16].to_owned();
                                if limit.is_some_and(|n| began.elapsed().as_secs() >= n) {
                                    counts[3].fetch_add(1, Ordering::Relaxed);
                                    break;
                                }
                                if (!all && !wanted.contains(&hash)) || !lock(&done).insert(hash.clone()) {
                                    continue;
                                }
                                // `DARNER_SHADER_SAVE=<dir>` (outside the repository): each container asked for,
                                // as `<hash>.cdxil`, for `shader-info --disasm` and `translate --list`.
                                if let Some(dir) = shader_save.as_deref() {
                                    let _ = std::fs::write(dir.join(format!("{hash}.cdxil")), &bytes);
                                }
                                let n = counts[4].fetch_add(1, Ordering::Relaxed) + 1;
                                if n.is_multiple_of(1000) {
                                    println!("warm-up      {n} shaders so far, {:.0} s", began.elapsed().as_secs_f64());
                                }
                                let which = match darner_hle::modules::d3d12x::warm_shader(&bytes) {
                                    Ok(true) => 0,
                                    Ok(false) => 1,
                                    Err(_) => 2,
                                };
                                counts[which].fetch_add(1, Ordering::Relaxed);
                            }
                        });
                }
            });
        }
    }
    let [translated, there, failed] = [0, 1, 2].map(|i| counts[i].load(Ordering::Relaxed));
    let asked = if all { "all".to_owned() } else { wanted.len().to_string() };
    let stopped = if counts[3].load(Ordering::Relaxed) > 0 { " (stopped at the time limit)" } else { "" };
    println!(
        "warm-up      {asked} hashes asked, {} found: {translated} translated now, {there} in the cache already, {failed} do not translate; {:.1} s on {threads} threads{stopped}",
        translated + there + failed,
        began.elapsed().as_secs_f64()
    );
    Ok(())
}

pub fn run(
    paths: Vec<PathBuf>,
    validate: bool,
    pipelines: bool,
    list: bool,
    jobs: Option<usize>,
) -> Result<()> {
    // Dumped shaders and validator reports are game-derived (rule #1).
    for dir in ["DARNER_EMIT_DUMP", "DARNER_FAIL_DUMP"].into_iter().filter_map(std::env::var_os) {
        darner_core::ensure_outside_repo(Path::new(&dir))?;
    }
    if let Ok(spec) = std::env::var("DARNER_DUMP_MATCH")
        && let Some((dir, _)) = spec.split_once(';')
    {
        darner_core::ensure_outside_repo(Path::new(dir))?;
    }
    let paths = crate::default_paths(paths)?;
    // As the layer does, with the port source's replacements when asked for (`DARNER_PORTED_SHADER_REPLACE=1`).
    let _ = replacing();
    // `DARNER_HOST_MAX_WAVE=32`: translate as for a host whose waves have
    // at most 32 lanes (as the runtime does on such a card).
    if let Some(n) = std::env::var("DARNER_HOST_MAX_WAVE").ok().and_then(|v| v.parse().ok()) {
        darner_shader::emit::set_host_max_wave(n);
    }
    // `DARNER_HOST_RDNA=1`: as for an AMD RDNA card (`DARNER_RDNA_FLOAT`).
    darner_shader::emit::set_host_rdna(std::env::var_os("DARNER_HOST_RDNA").is_some_and(|v| v == "1"));
    let dll = validate.then(Validator::default_path).flatten();
    if validate {
        Validator::load(dll.as_deref()).map_err(anyhow::Error::msg)?;
        println!(
            "validator    {}",
            dll.as_ref()
                .map_or("dxil.dll".into(), |p| p.display().to_string())
        );
    }
    if pipelines {
        Host::new(false).map_err(anyhow::Error::msg)?;
    }
    let pairs: Vec<(String, String)> = std::env::var("DARNER_PAIRS")
        .unwrap_or_default()
        .split(',')
        .filter_map(|p| p.split_once('+'))
        .map(|(v, p)| (v.trim().to_owned(), p.trim().to_owned()))
        .collect();
    let kept = std::sync::Arc::new(Mutex::new(Vec::new()));
    let threads =
        jobs.unwrap_or_else(|| std::thread::available_parallelism().map_or(4, std::num::NonZero::get));
    let seen = Mutex::new(HashSet::new());
    let total = Mutex::new(Tally::default());
    for root in &paths {
        for entry in scan_entries(root) {
            let entry = entry?;
            if !entry.file_type().is_file()
                || !may_hold_shaders(entry.path())
                || entry.metadata().map_or(0, |m| m.len()) > MAX_FILE
            {
                continue;
            }
            let Ok(data) = std::fs::read(entry.path()) else {
                continue;
            };
            let jobs = sources(&data);
            let next = AtomicUsize::new(0);
            let named = AtomicUsize::new(0);
            std::thread::scope(|s| {
                for _ in 0..threads.min(jobs.len()) {
                    s.spawn(|| {
                        if darner_tracy::ON {
                            let n = named.fetch_add(1, Ordering::Relaxed);
                            darner_tracy::thread_name(&format!("darner-translate-{n}"));
                        }
                        let mut t = Tally {
                            list,
                            ..Tally::default()
                        };
                        let mut checks = Checks {
                            pairs: &pairs,
                            keep: (!pairs.is_empty()).then(|| kept.clone()),
                            validator: validate
                                .then(|| Validator::load(dll.as_deref()).ok())
                                .flatten(),
                            host: pipelines
                                .then(|| Host::new(false).ok().map(|h| (h, host::stub_ps())))
                                .flatten(),
                        };
                        while let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                            translate(job, entry.path(), &seen, &mut t, &mut checks);
                        }
                        lock(&total).merge(t);
                    });
                }
            });
        }
    }
    let t = total.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
    println!(
        "containers   {} ({} duplicates skipped)",
        t.containers, t.duplicates
    );
    println!(
        "programs     {} translated of {} ({} IR instructions)",
        t.translated, t.programs, t.instructions
    );
    println!(
        "structured   {} of {} ({} vector instructions, {} guarded, {} on opaque masks; \
         branches {} per lane, {} uniform)",
        t.structured,
        t.translated,
        t.vector,
        t.guarded,
        t.opaque,
        t.lane_branches,
        t.uniform_branches
    );
    println!(
        "resources    {} of {} tracked (descriptors {} loaded, {} built, {} constant; \
         {} scalar accesses; {} with a computed term)",
        t.tracked, t.translated, t.loaded, t.built, t.constant, t.scalar, t.dynamic
    );
    println!(
        "  used-resource entries {}: {} not traced {:?}; {} traced parameters not listed",
        t.used,
        t.untraced_used.values().sum::<usize>(),
        t.untraced_used,
        t.unlisted
    );
    println!(
        "I/O          {} of {} vertex and pixel programs raised ({} interpolations, \
         {} vertex values; exports {:?}, {} still f16 pairs)",
        t.io_raised, t.io_programs, t.interpolated, t.vertex_values, t.exports, t.compressed
    );
    println!(
        "DXIL         {} emitted of {} vertex and pixel programs; {} validated, {} pipelines",
        t.emitted, t.emit_programs, t.validated, t.pipelines
    );
    println!(
        "             {} emitted of {} compute programs; {} validated, {} pipelines",
        t.cs_emitted, t.cs_programs, t.cs_validated, t.cs_pipelines
    );
    println!(
        "             {} emitted of {} mesh programs; {} validated, {} pipelines",
        t.ms_emitted, t.ms_programs, t.ms_validated, t.ms_pipelines
    );
    println!(
        "live quads   {} pixel programs whose killed lanes go on with their quad ({} kills a quad \
         without a live lane leaves at, {} every lane goes on past; listed with --list); {} \
         translated with them leaving at the kill, as before",
        t.live_quads, t.live_quad_kills[0], t.live_quad_kills[1], t.live_quads_before
    );
    println!(
        "LDS meetings {} compute programs whose console waves are two host waves meeting around their \
         LDS accesses: {} meetings made, {} left out where no LDS write lies since they met (listed with --list)",
        t.lds_split, t.lds_meetings[0], t.lds_meetings[1]
    );
    if replacing() {
        let [_, refused, untranslated] = shader_replace::counts();
        println!(
            "replaced     {} programs by our own code; {refused} replacements refused, {untranslated} for programs that do not translate",
            t.replaced
        );
    }
    if !pairs.is_empty() {
        let host = Host::new(false).map_err(anyhow::Error::msg)?;
        let kept = lock(&kept);
        let find = |name: &str| kept.iter().find(|(l, _, _)| l.contains(name));
        for (v, p) in &pairs {
            let made = match (find(v), find(p)) {
                (Some((_, vs, source)), Some((_, ps, pixel_source))) => if vs.stage == HwStage::Ms
                    && emit::mesh_link_enabled()
                    && emit::mesh_requires_link(&vs.dxil).unwrap_or(false)
                {
                    emit::link_pixel(pixel_source).map_err(|e| e.to_string()).and_then(|mut ps| {
                        let mut ms = emit::link_mesh(source, Some(&ps.dxil)).map_err(|e| e.to_string())?;
                        if validate {
                            let mut validator = Validator::load(dll.as_deref())?;
                            validator.validate(&mut ps.dxil)?;
                            validator.validate(&mut ms.dxil)?;
                        }
                        host.mesh_pipeline(&ms, &ps)
                    })
                } else if vs.stage == HwStage::Ms {
                    host.mesh_pipeline(vs, ps)
                } else {
                    host.pipeline(vs, ps)
                }.map_or_else(|e| e, |_| "pipeline created".to_owned()),
                _ => "not emitted".to_owned(),
            };
            println!("pair {v} + {p}: {made}");
        }
    }
    let mut lines = t.lines;
    lines.sort();
    for l in lines {
        println!("{l}");
    }
    let mut failed: Vec<_> = t.failed.into_iter().collect();
    failed.sort_by_key(|(_, (n, _))| std::cmp::Reverse(*n));
    for (reason, (n, example)) in failed {
        println!("  {n:>7}  {reason}  (e.g. {example})");
    }
    Ok(())
}

/// Skip known texture, media, and metadata packs that cannot contain shader containers.
fn may_hold_shaders(path: &std::path::Path) -> bool {
    match path.extension().and_then(|e| e.to_str()) {
        None => true,
        Some(ext) => !matches!(
            ext.to_ascii_lowercase().as_str(),
            "ttpf"
                | "png"
                | "jpg"
                | "jpeg"
                | "dds"
                | "bik"
                | "bk2"
                | "wem"
                | "bnk"
                | "xml"
                | "pri"
                | "config"
                | "alignmentchunk"
        ),
    }
}

/// Runs one shader's precompile so a panic is recorded as that shader's
/// failure instead of escaping a scoped worker and stopping the whole batch.
fn contain_panic<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(result) => result,
        Err(payload) => Err(format!("translation panicked: {}", panic_text(payload.as_ref()))),
    }
}

/// What a caught panic said, for the failure summary.
fn panic_text(payload: &(dyn Any + Send)) -> &str {
    if let Some(text) = payload.downcast_ref::<&str>() {
        text
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text
    } else {
        "non-string panic"
    }
}

#[cfg(test)]
mod scan_tests {
    use super::may_hold_shaders;
    use std::path::Path;

    #[test]
    fn skips_known_non_shader_assets_case_insensitively() {
        for extension in [
            "ttpf", "png", "jpg", "jpeg", "dds", "bik", "bk2", "wem", "bnk", "xml", "pri",
            "config", "alignmentchunk",
        ] {
            assert!(!may_hold_shaders(Path::new(&format!("asset.{extension}"))));
            assert!(!may_hold_shaders(Path::new(&format!(
                "asset.{}",
                extension.to_ascii_uppercase()
            ))));
        }
    }

    #[test]
    fn keeps_unknown_and_extensionless_files() {
        for path in [
            "game_scarlett_master.exe",
            "chunk.bin",
            "shader.pack",
            "no-extension",
        ] {
            assert!(may_hold_shaders(Path::new(path)));
        }
    }
}

/// One file at a time. A single worker cannot overlap another file here,
/// so use the caller rather than spawning a thread and immediately joining it.
fn for_sources<T: Sync>(jobs: &[T], threads: usize, work: impl Fn(&T) + Sync) {
    match threads.min(jobs.len()) {
        0 => (),
        1 => jobs.iter().for_each(|job| {
            crate::preload_gate::wait_turn(0, 1);
            work(job);
        }),
        n => {
            let (next, slots) = (AtomicUsize::new(0), AtomicUsize::new(0));
            std::thread::scope(|s| {
                for worker_idx in 0..n {
                    let _ = std::thread::Builder::new()
                        .name(format!("darner-pipelines-{worker_idx}"))
                        .spawn_scoped(s, || {
                            let slot = slots.fetch_add(1, Ordering::Relaxed);
                            // Parked here while paused or over the preload's limit (off unless
                            // DARNER_PRELOAD_CONTROLS=1), before a shader is taken.
                            while let Some(job) = {
                                crate::preload_gate::wait_turn(slot, n);
                                jobs.get(next.fetch_add(1, Ordering::Relaxed))
                            } {
                                work(job);
                            }
                        });
                }
            });
        }
    }
}

#[test]
fn precompile_visits_each_source_once_and_singletons_stay_on_the_caller() {
    let caller = std::thread::current().id();
    for (n, threads) in [(0, 8), (1, 8), (7, 1), (137, 6)] {
        let jobs: Vec<_> = (0..n).map(|_| AtomicUsize::new(0)).collect();
        for_sources(&jobs, threads, |seen| {
            if n.min(threads) == 1 { assert_eq!(caller, std::thread::current().id()); }
            seen.fetch_add(1, Ordering::Relaxed);
        });
        assert!(jobs.into_iter().all(|s| s.into_inner() == 1));
    }
}

/// `precompile`'s progress: the file being worked on out of all of them, and the bytes of
/// the files before it out of all their bytes.
pub fn progress_line(shaders: usize, at: (usize, usize, u64, u64), secs: f64) -> String {
    let (file, files, bytes_before, total_bytes) = at;
    format!(
        "{shaders} shaders in the cache, file {file} of {files} ({} %, {} % of bytes), {secs:.0} s",
        file * 100 / files.max(1),
        bytes_before * 100 / total_bytes.max(1),
    )
}

/// What the files of a `precompile` share.
struct Run {
    threads: usize,
    /// Every shader seen so far, and whether it came out clean (translated and stored). A
    /// shader a file saw before is not translated again, so a failure must follow it.
    seen: Mutex<FastHashMap<blake3::Hash, bool>>,
    failed: Mutex<BTreeMap<String, (usize, String)>>,
    /// Shaders in the cache, of them those translated now.
    done: AtomicUsize,
    new: AtomicUsize,
}

/// One title file's shaders, translated with `translate` (whether it was in the cache
/// already, or why not); `unstored` counts the translations that were not kept. Returns
/// whether the file came out clean: no shader of it failed or panicked, none it shares with
/// an earlier file failed there, and every translation was stored.
fn precompile_file(
    run: &Run,
    data: &[u8],
    translate: impl Fn(&[u8]) -> Result<bool, String> + Sync,
    unstored: impl Fn() -> u64,
    progress: impl Fn(usize) + Sync,
) -> bool {
    let clean = AtomicBool::new(true);
    // The shaders this file saw first: if a translation was not kept, which one it was is
    // not known (they run at once), so all of them count as not stored for later files.
    let fresh = Mutex::new(Vec::new());
    let unstored_before = unstored();
    let jobs = sources(data);
    for_sources(&jobs, run.threads, |job| {
        // Not a shader: not a failure either.
        let Some(bytes) = job.bytes() else { return };
        let hash = blake3::hash(&bytes);
        match lock(&run.seen).entry(hash) {
            Entry::Occupied(seen) => {
                if !*seen.get() {
                    clean.store(false, Ordering::Relaxed);
                }
                return;
            }
            Entry::Vacant(slot) => {
                slot.insert(true);
            }
        }
        lock(&fresh).push(hash);
        match contain_panic(|| translate(&bytes)) {
            Ok(was_there) => {
                if !was_there {
                    run.new.fetch_add(1, Ordering::Relaxed);
                }
                progress(run.done.fetch_add(1, Ordering::Relaxed) + 1);
            }
            Err(why) => {
                clean.store(false, Ordering::Relaxed);
                lock(&run.seen).insert(hash, false);
                let mut failed = lock(&run.failed);
                failed.entry(why).or_insert_with(|| (0, hash.to_hex()[..16].to_owned())).0 += 1;
            }
        }
    });
    // Files run one at a time, so the counter changed only for this file's translations.
    if unstored() != unstored_before {
        clean.store(false, Ordering::Relaxed);
        let mut seen = lock(&run.seen);
        for hash in lock(&fresh).iter() {
            seen.insert(*hash, false);
        }
    }
    clean.load(Ordering::Relaxed)
}

/// Every shader found into the cache runs translate from.
///
/// `DARNER_PRECOMPILE_SKIP_DONE=1` (off by default): a title file this finished cleanly before,
/// under the same translator, switches, host and cache generation, and unchanged since (same
/// size and modification time), is not read or scanned again; `stamps` keeps the list in the
/// shader cache's folder. A file with a shader that failed, panicked or was not stored is not
/// listed and is read again every run. A restarted preload then goes straight to what was
/// not done. A concurrent preload skips, in its current run, files it read from the list
/// before another process pruned the cache; the next run reads them again.
pub fn precompile(paths: Vec<PathBuf>, jobs: Option<usize>) -> Result<()> {
    use darner_hle::modules::d3d12x;
    let cfg = darner_core::Config::load()?;
    let shaders = cfg.cache_subdir("shaders")?;
    d3d12x::use_shader_cache(shaders.clone());
    // The generation is read after the prune that `DARNER_SHADER_CACHE_DAYS` starts is over.
    let mut stamps = stamps::asked_for()
        .then(|| {
            d3d12x::shader_wait_for_prune();
            Some((d3d12x::shader_build_key()?, d3d12x::shader_cache_generation()?))
        })
        .flatten()
        .map(|(key, generation)| stamps::Stamps::open(&shaders, &key, &generation));
    let (mut skipped, mut unlisted) = (0, 0);
    let paths = crate::default_paths(paths)?;
    let threads =
        jobs.unwrap_or_else(|| std::thread::available_parallelism().map_or(4, std::num::NonZero::get));
    let started = std::time::Instant::now();
    let run = Run {
        threads,
        seen: Mutex::new(FastHashMap::default()),
        failed: Mutex::new(BTreeMap::new()),
        done: AtomicUsize::new(0),
        new: AtomicUsize::new(0),
    };
    // Counted first, from metadata alone, so progress has a total to print against.
    let mut files = Vec::new();
    for root in &paths {
        for entry in scan_entries(root) {
            let entry = entry?;
            if !entry.file_type().is_file() || !may_hold_shaders(entry.path()) {
                continue;
            }
            let meta = entry.metadata().ok();
            let len = meta.as_ref().map_or(0, std::fs::Metadata::len);
            if len <= MAX_FILE {
                let stamp = meta.as_ref().and_then(stamps::identity);
                files.push((entry.into_path(), len, stamp));
            }
        }
    }
    let pending_files = files
        .iter()
        .filter(|(path, _, stamp)| {
            !matches!((&stamps, stamp), (Some(stamps), Some((size, nanos))) if stamps.is_done(path, *size, *nanos))
        })
        .count();
    if pending_files == 0 && !files.is_empty() {
        println!(
            "shader cache is already warm ({} of {} archive files unchanged, 0 delta); skipping shader worker spin-up",
            files.len(),
            files.len()
        );
        return Ok(());
    }
    let indexed = d3d12x::shader_warm_index();
    if indexed > 0 {
        println!("indexed {indexed} cached shaders on disk for delta check");
    }
    let total_bytes: u64 = files.iter().map(|f| f.1).sum();
    let mut bytes_before = 0;
    for (index, (path, len, stamp)) in files.iter().enumerate() {
        let at = (index + 1, files.len(), bytes_before, total_bytes);
        bytes_before += len;
        // A finished file prints nothing and is not read.
        if let (Some(stamps), Some((size, nanos))) = (&stamps, stamp)
            && stamps.is_done(path, *size, *nanos)
        {
            skipped += 1;
            continue;
        }
        // Before the read: the first files hold no shaders, so the count of shaders alone
        // printed nothing for the first 15 to 20 s and the preload window looked stuck.
        println!("{}", progress_line(run.done.load(Ordering::Relaxed), at, started.elapsed().as_secs_f64()));
        let Ok(data) = std::fs::read(path) else {
            continue;
        };
        let clean = precompile_file(
            &run,
            &data,
            d3d12x::precompile,
            d3d12x::shader_cache_unstored,
            |n| {
                if n.is_multiple_of(1000) {
                    println!("{}", progress_line(n, at, started.elapsed().as_secs_f64()));
                }
            },
        );
        drop(data);
        if let (Some(stamps), Some((size, nanos))) = (&mut stamps, stamp) {
            if clean {
                stamps.record(path, *size, *nanos);
            } else {
                unlisted += 1;
            }
        }
    }
    if skipped > 0 || unlisted > 0 {
        println!(
            "{skipped} of {} files skipped: finished by an earlier run; {unlisted} not listed: a shader failed or was not stored (DARNER_PRECOMPILE_SKIP_DONE)",
            files.len()
        );
    }
    let failed = run.failed.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (done, new) = (run.done.load(Ordering::Relaxed), run.new.load(Ordering::Relaxed));
    println!(
        "{done} shaders in the cache ({new} new, {} from the cache), {} do not translate, {:.0} s",
        done.saturating_sub(new),
        failed.values().map(|f| f.0).sum::<usize>(),
        started.elapsed().as_secs_f64()
    );
    for (why, (n, hash)) in failed {
        println!("  {n:>5}  {why}  (e.g. {hash})");
    }
    Ok(())
}

fn translate(
    source: &Source,
    path: &Path,
    seen: &Mutex<HashSet<blake3::Hash>>,
    t: &mut Tally,
    checks: &mut Checks,
) {
    let example = || format!("{}{}", path.display(), source.label());
    let Some(bytes) = source.bytes() else {
        return t.fail("corrupt record".into(), example);
    };
    // The hash a run's log names the shader by (`hash=` in "first bind",
    // "shader does not translate", "host pipeline refused").
    let hash = blake3::hash(&bytes).to_hex()[..16].to_owned();
    let _zone = darner_tracy::zone!("translate (offline)", "{hash}");
    // Diagnostics: `DARNER_TRANSLATE_ONLY=<hash prefix>,...` translates
    // those containers alone.
    static ONLY: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    let only = ONLY.get_or_init(|| {
        std::env::var("DARNER_TRANSLATE_ONLY")
            .unwrap_or_default()
            .split(',')
            .map(|h| h.trim().to_lowercase())
            .filter(|h| !h.is_empty())
            .collect()
    });
    if !only.is_empty() && !only.iter().any(|o| hash.starts_with(o.as_str())) {
        return;
    }
    let example = || format!("{}{} #{hash}", path.display(), source.label());
    t.containers += 1;
    let Ok(container) = Container::parse(&bytes) else {
        return t.fail("no DXIL part (SM5 or older)".into(), example);
    };
    let Some(dxil) = container.part(FourCC::DXIL).or(container.part(FourCC::ACCC)).map(|p| p.data) else {
        return t.fail("no DXIL part (SM5 or older)".into(), example);
    };
    // `~`: the hash of the code alone; containers that differ only around
    // it are translated once, the others listed as duplicates of it.
    let code = blake3::hash(dxil);
    let code8 = code.to_hex()[..8].to_owned();
    let example = || format!("{} ~{code8}", example());
    // `DARNER_DUMP_MATCH=<dir>;<text>|<text>...`: the containers whose
    // line holds one of the texts (a name, `#hash`), as the title has them.
    if let Ok(spec) = std::env::var("DARNER_DUMP_MATCH")
        && let Some((dir, texts)) = spec.split_once(';')
    {
        let line = example();
        if texts.split('|').any(|text| !text.is_empty() && line.contains(text)) {
            let name: String = source
                .label()
                .chars()
                .skip_while(|c| *c != ' ')
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                .take(70)
                .collect();
            let _ = std::fs::create_dir_all(dir);
            let _ = std::fs::write(std::path::Path::new(dir).join(format!("{name}.{hash}.cdxil")), &bytes[..]);
        }
    }
    if !lock(seen).insert(code) {
        t.duplicates += 1;
        if t.list {
            t.lines.push(format!("{}  duplicate", example()));
        }
        return;
    }
    let programs = match native_programs(dxil) {
        Ok(p) => p,
        Err(e) => return t.fail(e.to_string(), example),
    };
    // `DARNER_FAIL_DUMP=<dir>`: the first 3 containers of each failure reason, as the title
    // has them (`.cdxil`), to work on a translator gap offline
    let dump = std::env::var_os("DARNER_FAIL_DUMP");
    let before: Option<BTreeMap<String, usize>> = dump.as_ref().map(|_| t.failed.iter().map(|(k, v)| (k.clone(), v.0)).collect());
    // (with the loop limit `DARNER_SHADER_LOOP_LIMIT_OF` names for the program, as a run has it)
    emit::with_program_loop_limit(&bytes, || translate_programs(&container, &bytes, &hash, programs, &example, t, checks));
    if let (Some(dir), Some(before)) = (dump, before) {
        for (reason, (n, _)) in &t.failed {
            let was = before.get(reason).copied().unwrap_or(0);
            if *n > was && was < 3 {
                let stem: String = reason.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).take(60).collect();
                let _ = std::fs::create_dir_all(&dir);
                let _ = std::fs::write(std::path::Path::new(&dir).join(format!("{stem}_{was}.cdxil")), &bytes[..]);
            }
        }
    }
}

fn translate_programs(
    container: &Container,
    bytes: &[u8],
    hash: &str,
    programs: Vec<NativeProgram>,
    example: &dyn Fn() -> String,
    t: &mut Tally,
    checks: &mut Checks,
) {
    for p in programs {
        // A pixel program whose killed lanes go on with their quad and does not translate so:
        // once more with them leaving at the kill, as `emit::translate` does
        // (`structure::without_live_quads`; from the port source).
        let mut first = Tally { list: t.list, ..Tally::default() };
        let emitted = translate_program(container, bytes, hash, &p, example, &mut first, checks);
        let quads = || {
            darner_shader::spill::build(&p).is_ok_and(|q| !structure::live_quad_sources(&q).is_empty())
        };
        if emitted || !quads() {
            t.merge(first);
            continue;
        }
        let mut again = Tally { list: t.list, ..Tally::default() };
        if structure::without_live_quads(|| translate_program(container, bytes, hash, &p, example, &mut again, checks)) {
            again.live_quads_before += 1;
            if again.list {
                // (the reason, and where: the example's offset)
                let why = first.failed.iter().next().map_or(String::new(), |(why, (_, e))| {
                    format!("{why}{}", e.rfind(" at 0x").map_or("", |at| &e[at..]))
                });
                again.lines.push(format!(
                    "{} {:?}  killed lanes leave at the kill, as before (going on with their quad: {why})",
                    example(),
                    p.stage
                ));
            }
        }
        t.merge(again);
    }
}

/// [`translate_programs`] of one program: whether it was emitted.
#[allow(clippy::too_many_arguments)]
fn translate_program(
    container: &Container,
    bytes: &[u8],
    hash: &str,
    p: &NativeProgram,
    example: &dyn Fn() -> String,
    t: &mut Tally,
    checks: &mut Checks,
) -> bool {
    let _zone = darner_tracy::zone!("translate program", "{:?}", p.stage);
    let mut emitted = false;
    t.programs += 1;
    match darner_shader::spill::build(p) {
        Ok(program) => {
            // Listed structure walks as host ray queries, as the layer translates them (from the port source).
            let program = emit::sites::substituted(container, p, &program).unwrap_or(program);
            t.translated += 1;
            t.instructions += program.blocks.iter().map(|b| b.insts.len()).sum::<usize>();
            // Per-lane descriptors are traced on the per-lane form; its
            // failure is listed after the resources' and I/O's.
            let structured = structure::structure(&program);
            let lanes = structured.as_ref().ok();
            let res = match resource::track(&program, &p.layout, p.stage, lanes) {
                Ok(r) => {
                    tally_resources(p, &r, t);
                    Some(r)
                }
                Err(ShaderError::Unsupported { offset, what }) => {
                    t.fail(format!("resources: {what}"), || {
                        format!("{} {:?} at {offset:#x}", example(), p.stage)
                    });
                    None
                }
                Err(e) => {
                    t.fail(e.to_string(), || format!("{} {:?}", example(), p.stage));
                    None
                }
            };
            let graphics = matches!(p.stage, HwStage::Vs | HwStage::Ps);
            let compute = p.stage == HwStage::Cs;
            let mut raised = None;
            if graphics || compute || p.stage == HwStage::Ms {
                t.io_programs += usize::from(graphics);
                match io::raise(&program, p) {
                    Ok(r) => {
                        if graphics {
                            tally_io(&r, t);
                        }
                        raised = Some(r);
                    }
                    Err(ShaderError::Unsupported { offset, what }) => t
                        .fail(format!("I/O: {what}"), || {
                            format!("{} {:?} at {offset:#x}", example(), p.stage)
                        }),
                    Err(e) => t.fail(e.to_string(), || format!("{} {:?}", example(), p.stage)),
                }
            }
            let structured = match structured {
                Ok(s) => {
                    tally_structured(&program, &s, t);
                    Some(s)
                }
                Err(e) => {
                    let reason = match e {
                        ShaderError::Unsupported { what, .. } => format!("structure: {what}"),
                        ShaderError::Isa { reason, .. } => format!("structure: {reason}"),
                        e => e.to_string(),
                    };
                    t.fail(reason, || format!("{} {:?}", example(), p.stage));
                    None
                }
            };
            if let (Some(r), Some(i), Some(s)) = (res, raised, structured) {
                let label = || format!("{} {:?}", example(), p.stage);
                *counter(t, p.stage, 0) += 1;
                match emit::emit(container, p, &program, &s, &i, &r) {
                    Ok(mut shader) => {
                        emitted = true;
                        census_line(&label(), p, &program, &shader);
                        // Kills whose killed lanes go on with their quad (from the port source).
                        let [by_quad, on] = emit::live_quads_lowered();
                        if by_quad + on > 0 {
                            t.live_quads += 1;
                            t.live_quad_kills[0] += by_quad as usize;
                            t.live_quad_kills[1] += on as usize;
                            if t.list {
                                t.lines.push(format!(
                                    "{}  killed lanes go on with their quad: {by_quad} kills a quad without a live lane leaves at, {on} every lane goes on past",
                                    label()
                                ));
                            }
                        }
                        let [made, left] = shader.lds_meetings;
                        if made + left > 0 {
                            t.lds_split += 1;
                            t.lds_meetings[0] += made as usize;
                            t.lds_meetings[1] += left as usize;
                            if t.list {
                                t.lines.push(format!("{}  LDS meetings: {made} made, {left} left out", label()));
                            }
                        }
                        // The port source's replacement in place of the translation's code, as the layer
                        // does (`DARNER_PORTED_SHADER_REPLACE=1`); the checks below are then of it.
                        if replacing()
                            && let Some(file) = shader_replace::stage_name(shader.stage)
                                .and_then(|stage| shader_replace::apply(hash, stage, &mut shader))
                        {
                            t.replaced += 1;
                            if t.list {
                                t.lines.push(format!("{}  replaced by {}", label(), file.display()));
                            }
                        }
                        // `DARNER_EMIT_OUT=<dir>`: each emitted shader's DXIL, to read with `dxc -dumpbin`
                        if let Some(dir) = std::env::var_os("DARNER_EMIT_OUT") {
                            let name: String = label().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
                            let _ = std::fs::create_dir_all(&dir);
                            let _ = std::fs::write(std::path::Path::new(&dir).join(format!("{name}.dxil")), &shader.dxil);
                        }
                        *counter(t, p.stage, 1) += 1;
                        check(shader, bytes, t, checks, label);
                    }
                    Err(ShaderError::Unsupported { offset, what }) => t
                        .fail(format!("emit: {what}"), || {
                            format!("{} at {offset:#x}", label())
                        }),
                    Err(e) => t.fail(format!("emit: {e}"), label),
                }
            }
        }
        Err(e) => {
            let reason = match e {
                ShaderError::Unsupported { what, .. } => format!("unsupported: {what}"),
                e => e.to_string(),
            };
            t.fail(reason, || format!("{} {:?}", example(), p.stage));
        }
    }
    if !emitted
        && replacing()
        && let Some(stage) = shader_replace::stage_name(p.stage)
    {
        // As the layer does: a replacement with an interface of its own made from the layout.
        let replaced = shader_replace::without_translation(hash, stage, p).and_then(|mut shader| {
            shader_replace::apply(hash, stage, &mut shader).map(|file| (shader, file))
        });
        match replaced {
            Some((shader, file)) => {
                t.replaced += 1;
                let label = || format!("{} {:?}", example(), p.stage);
                if t.list {
                    t.lines.push(format!("{}  replaced without a translation by {}", label(), file.display()));
                }
                check(shader, bytes, t, checks, label);
            }
            None => shader_replace::untranslated(hash, stage),
        }
    }
    emitted
}

/// `DARNER_SHADER_CENSUS=<file>`: one line per emitted program, appended:
/// its label, the console program's instructions by encoding class (a
/// static count of the whole program, not of one thread's path), and the
/// host module's instructions by kind (`emit::census::KINDS`).
fn census_line(label: &str, native: &NativeProgram, p: &ir::Program, shader: &emit::HostShader) {
    use std::io::Write;
    use darner_shader::gfx10::Fields;
    static OUT: std::sync::OnceLock<Option<Mutex<std::fs::File>>> = std::sync::OnceLock::new();
    let Some(out) = OUT.get_or_init(|| {
        let path = std::env::var_os("DARNER_SHADER_CENSUS")?;
        let file = std::fs::OpenOptions::new().create(true).append(true).open(path).ok()?;
        Some(Mutex::new(file))
    }) else {
        return;
    };
    let Some(census) = emit::census::take(&shader.dxil) else {
        return;
    };
    // total, vector, scalar, descriptor loads, buffer and memory, image, LDS, control, other
    let mut console = [0u32; 9];
    for inst in p.blocks.iter().flat_map(|b| &b.insts) {
        console[0] += 1;
        let k = match &inst.fields {
            Fields::Valu(_) => 1,
            Fields::Sop { .. } => 2,
            Fields::Smem { .. } => 3,
            Fields::Buffer { .. } | Fields::Flat { .. } => 4,
            Fields::Image { .. } => 5,
            Fields::Ds { .. } => 6,
            Fields::Sopp { .. } => 7,
            _ => 8,
        };
        console[k] += 1;
    }
    let mut line = format!("{label}\twave64={}", u8::from(native.wave64));
    for (name, n) in ["c_total", "c_valu", "c_sop", "c_smem", "c_buffer", "c_image", "c_ds", "c_sopp", "c_other"].iter().zip(console) {
        line.push_str(&format!("\t{name}={n}"));
    }
    for (name, n) in emit::census::KINDS.iter().zip(census.counts) {
        line.push_str(&format!("\t{name}={n}"));
    }
    line.push_str("\tcalls=");
    for (i, (name, n)) in census.calls.iter().enumerate() {
        line.push_str(&format!("{}{name}:{n}", if i == 0 { "" } else { "," }));
    }
    line.push('\n');
    let _ = lock(out).write_all(line.as_bytes());
}

/// Validates an emitted shader if asked to.
fn check(
    mut shader: emit::HostShader,
    source: &[u8],
    t: &mut Tally,
    checks: &mut Checks,
    label: impl Fn() -> String,
) {
    if t.list && !shader.half_views.is_empty() {
        t.lines.push(format!(
            "{}  moves halves as unsigned integers through table places {:?} ({} accesses)",
            label(),
            shader.half_views,
            shader.half_accesses
        ));
    }
    if t.list && !shader.slot_views.is_empty() {
        t.lines.push(format!(
            "{}  takes as a view's slot alone the table entries (table, entry) {:?}",
            label(),
            shader.slot_views
        ));
    }
    if t.list && shader.root_srvs.contains(&emit::SLOT_SHIFTS) {
        t.lines.push(format!("{}  adds raw view shifts (t253)", label()));
    }
    let oversized = shader.stage == HwStage::Ms
        && emit::mesh_link_enabled()
        && emit::mesh_requires_link(&shader.dxil).unwrap_or(false);
    if let Some(keep) = &checks.keep {
        let name = label();
        if checks.pairs.iter().any(|(vs, ps)| name.contains(vs) || name.contains(ps)) {
            lock(keep).push((name, shader.clone(), source.to_vec()));
        }
    }
    if oversized && (checks.validator.is_some() || checks.host.is_some()) {
        // The standalone check pairs the mesh with a pixel shader reading no
        // varyings. DARNER_PAIRS above checks the material-specific link.
        match emit::link_mesh(source, None) {
            Ok(linked) => shader = linked,
            Err(e) => return t.fail(format!("mesh link: {e}"), label),
        }
        if t.list {
            t.lines.push(format!("{}  linked (no pixel inputs)", label()));
        }
    }
    // With `--list`: a hash of the module and of what the host binds for it,
    // to show which shaders a change to the translator touches.
    if t.list {
        let hash = blake3::hash(format!("{shader:?}").as_bytes()).to_hex();
        t.lines.push(format!("{}  emitted {}", label(), &hash[..16]));
    }
    // `DARNER_EMIT_DUMP` with `--list`: every emitted shader as a file.
    if t.list
        && let Ok(dir) = std::env::var("DARNER_EMIT_DUMP")
    {
        let name: String = label()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let _ = std::fs::write(
            format!("{dir}/{}.dxil", &name[name.len().saturating_sub(100)..]),
            &shader.dxil,
        );
    }
    if let Some((h, stub_ps)) = &checks.host {
        let made = match shader.stage {
            HwStage::Vs => h.pipeline(&shader, stub_ps).map(drop),
            HwStage::Cs => h.compute_pipeline(&shader).map(drop),
            HwStage::Ms => h.mesh_pipeline(&shader, stub_ps).map(drop),
            _ => host::stub_vs(&shader).and_then(|vs| h.pipeline(&vs, &shader).map(drop)),
        };
        match made {
            Ok(()) => {
                *counter(t, shader.stage, 3) += 1;
                if t.list {
                    t.lines.push(format!("{}  pipeline created", label()));
                }
            }
            Err(e) => t.fail(format!("pipeline: {e}"), &label),
        }
    }
    let Some(v) = checks.validator.as_mut() else {
        if t.list && checks.host.is_none() {
            t.lines.push(format!("{}  emitted", label()));
        }
        return;
    };
    match v.validate(&mut shader.dxil) {
        Ok(()) => {
            *counter(t, shader.stage, 2) += 1;
            if t.list {
                t.lines.push(format!("{}  validated", label()));
            }
        }
        Err(text) => {
            let first = text
                .lines()
                .find(|l| l.contains("error"))
                .unwrap_or(text.lines().next().unwrap_or(""))
                .to_owned();
            if let Ok(dir) = std::env::var("DARNER_EMIT_DUMP") {
                let n = t
                    .failed
                    .get(&format!("validator: {first}"))
                    .map_or(0, |f| f.0);
                if n < 3 {
                    let name = format!(
                        "{dir}/{}_{n}",
                        first
                            .chars()
                            .filter(char::is_ascii_alphanumeric)
                            .take(40)
                            .collect::<String>()
                    );
                    let _ = std::fs::write(format!("{name}.dxil"), &shader.dxil);
                    let _ = std::fs::write(format!("{name}.txt"), format!("{}\n{text}", label()));
                }
            }
            t.fail(format!("validator: {first}"), label);
        }
    }
}

/// Emission counts of `stage`'s kind: 0 programs, 1 emitted, 2 validated,
/// 3 pipelines.
fn counter(t: &mut Tally, stage: HwStage, k: usize) -> &mut usize {
    let [a, b, c, d] = match stage {
        HwStage::Cs => [
            &mut t.cs_programs,
            &mut t.cs_emitted,
            &mut t.cs_validated,
            &mut t.cs_pipelines,
        ],
        HwStage::Ms => [
            &mut t.ms_programs,
            &mut t.ms_emitted,
            &mut t.ms_validated,
            &mut t.ms_pipelines,
        ],
        _ => [
            &mut t.emit_programs,
            &mut t.emitted,
            &mut t.validated,
            &mut t.pipelines,
        ],
    };
    [a, b, c, d].into_iter().nth(k).expect("0 to 3")
}

fn tally_io(r: &io::Io, t: &mut Tally) {
    t.io_raised += 1;
    for (_, i) in &r.interps {
        match i {
            io::Interp::Interpolated { .. } => t.interpolated += 1,
            io::Interp::Vertex { .. } => t.vertex_values += 1,
            io::Interp::Weighted { .. } => t.interpolated += 1,
        }
    }
    for e in &r.exports {
        let kind = match e.target {
            io::Target::Color(_) => "color",
            io::Target::Depth => "depth",
            io::Target::Null => "null",
            io::Target::Position(_) => "position",
            io::Target::Param { .. } => "param",
            io::Target::Unread => "unread param",
            io::Target::Primitive => "primitive",
            io::Target::PrimitiveParam { .. } => "primitive param",
        };
        *t.exports.entry(kind).or_default() += 1;
        t.compressed += usize::from(e.compressed);
    }
}

fn tally_resources(p: &NativeProgram, r: &resource::Resources, t: &mut Tally) {
    t.tracked += 1;
    t.scalar += r.scalar.len();
    t.dynamic += r.scalar.iter().filter(|s| s.1.dynamic.is_some()).count();
    let address = |load| r.scalar.iter().find(|s| s.0 == load).map(|s| s.1);
    let mut traced = HashSet::new();
    for leaf in r.descriptors.iter().flat_map(|d| d.source.leaves()) {
        let a = match *leaf {
            resource::Source::Loaded { load, .. } | resource::Source::Fetched { load, .. } => {
                t.loaded += 1;
                address(load)
            }
            resource::Source::Built { address, .. } => {
                t.built += 1;
                t.dynamic += usize::from(address.dynamic.is_some());
                Some(address)
            }
            resource::Source::Constant(_) => {
                t.constant += 1;
                None
            }
            resource::Source::Phi { .. }
            | resource::Source::Select { .. }
            | resource::Source::Lanes { .. }
            | resource::Source::LanePhi { .. } => {
                unreachable!("leaves are no phis, selects or per-lane choices")
            }
        };
        // Heaps have no used entry; code tables and raw memory are not root parameters.
        if let Some(param) = a.and_then(|a| p.layout.get(a.param))
            && !matches!(param.root, RootType::ResourceHeap | RootType::SamplerHeap)
        {
            traced.insert(param.user_data);
        }
    }
    // Root constants are listed as a CBV, read straight from the SGPRs.
    traced.extend(
        r.params
            .iter()
            .map(|&(_, param, _)| &p.layout[param])
            .filter(|l| l.root == RootType::Constants)
            .map(|l| l.user_data),
    );
    let listed: HashSet<u8> = p.used.iter().map(|u| u.user_data).collect();
    t.used += p.used.len();
    // Immediate samplers are literals in the code: the distinct sampler
    // values (decoded) are matched against the listed entries, which do not
    // say which value is whose.
    let mut values: Vec<emit::StaticSampler> = Vec::new();
    for d in r
        .descriptors
        .iter()
        .filter(|d| d.role == resource::Role::Sampler)
    {
        for leaf in d.source.leaves() {
            if let resource::Source::Constant(words) = leaf
                && let Ok(w) = <[u32; 4]>::try_from(&words[..words.len().min(4)])
            {
                let s = emit::StaticSampler::from_words(w);
                if !values.contains(&s) {
                    values.push(s);
                }
            }
        }
    }
    // Engines often declare equal samplers at several registers, so equal
    // values may stand for several entries, but never more values than
    // entries.
    let immediate = p
        .used
        .iter()
        .filter(|u| u.root == RootType::ImmediateSampler)
        .count();
    let samplers_match = !values.is_empty() && values.len() <= immediate;
    let matched = |u: &&darner_shader::UsedResource| {
        if u.root == RootType::ImmediateSampler {
            samplers_match
        } else {
            traced.contains(&u.user_data)
        }
    };
    for u in p.used.iter().filter(|u| !matched(u)) {
        *t.untraced_used
            .entry(format!("{:?} via {:?}", u.kind, u.root))
            .or_default() += 1;
    }
    t.unlisted += traced.difference(&listed).count();
}

fn tally_structured(program: &ir::Program, s: &structure::Structured, t: &mut Tally) {
    t.structured += 1;
    for (block, guards) in program.blocks.iter().zip(&s.guards) {
        t.vector += block
            .insts
            .iter()
            .filter(|i| i.read(ir::Reg::S(ir::EXEC)).is_some())
            .count();
        for &g in guards.iter().flatten() {
            t.guarded += 1;
            let support = s.bools.support(g);
            t.opaque += usize::from(support.iter().any(|a| matches!(a, Atom::Opaque(..))));
        }
    }
    for exit in &s.exits {
        if let LaneExit::Branch { when, .. } = *exit {
            if s.bools
                .support(when)
                .iter()
                .all(|a| matches!(a, Atom::Uniform(_)))
            {
                t.uniform_branches += 1;
            } else {
                t.lane_branches += 1;
            }
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    /// One shader's panic is a failed shader; the next job still runs.
    #[test]
    fn a_shader_panic_does_not_escape_the_precompile_job() {
        let failed: Result<(), String> = super::contain_panic(|| panic!("bad shader"));
        assert_eq!(failed, Err("translation panicked: bad shader".to_owned()));
        assert_eq!(super::contain_panic(|| Ok::<_, String>(7)), Ok(7));
        let unknown: Result<(), String> =
            super::contain_panic(|| std::panic::panic_any(17_u32));
        assert_eq!(unknown, Err("translation panicked: non-string panic".to_owned()));
    }

    /// A file of empty 32-byte containers, one for each of `ids`, that differ in their digest.
    fn file_of(ids: &[u8]) -> Vec<u8> {
        let mut data = b"carrier".to_vec();
        for id in ids {
            let mut shader = *b"DXBC\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x01\0\0\0\x20\0\0\0\0\0\0\0";
            shader[8] = *id;
            data.extend_from_slice(&shader);
        }
        data
    }

    fn a_run(threads: usize) -> super::Run {
        super::Run {
            threads,
            seen: Default::default(),
            failed: Default::default(),
            done: Default::default(),
            new: Default::default(),
        }
    }

    /// Runs `file` through `precompile_file`; shader `id` fails when `fails(id)`, panics when
    /// `panics(id)`, and is not stored when `unkept(id)`.
    fn run_file(
        run: &super::Run,
        file: &[u8],
        fails: impl Fn(u8) -> bool + Sync,
        panics: impl Fn(u8) -> bool + Sync,
        unkept: impl Fn(u8) -> bool + Sync,
    ) -> bool {
        let unstored = std::sync::atomic::AtomicU64::new(0);
        super::precompile_file(
            run,
            file,
            |bytes| {
                let id = bytes[8];
                assert!(!panics(id), "bad shader {id}");
                if fails(id) {
                    return Err(format!("does not translate {id}"));
                }
                if unkept(id) {
                    unstored.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                Ok(false)
            },
            || unstored.load(std::sync::atomic::Ordering::Relaxed),
            |_| (),
        )
    }

    #[test]
    fn a_failed_or_panicking_shader_leaves_its_file_unstamped() {
        for threads in [1, 3] {
            let run = a_run(threads);
            assert!(run_file(&run, &file_of(&[1, 2, 3]), |_| false, |_| false, |_| false), "all well");
            assert!(!run_file(&run, &file_of(&[4, 5]), |id| id == 5, |_| false, |_| false), "one failed");
            assert!(!run_file(&run, &file_of(&[6, 7]), |_| false, |id| id == 7, |_| false), "one panicked");
            assert!(run_file(&run, &file_of(&[8]), |_| false, |_| false, |_| false), "the next file is not hurt");
            assert_eq!(run.done.load(std::sync::atomic::Ordering::Relaxed), 3 + 1 + 1 + 1);
            assert_eq!(run.new.load(std::sync::atomic::Ordering::Relaxed), 6);
            assert_eq!(run.failed.lock().unwrap().len(), 2);
        }
        // A file with no shader in it is clean.
        assert!(run_file(&a_run(2), b"no shaders", |_| true, |_| true, |_| true));
    }

    #[test]
    fn a_failure_seen_in_an_earlier_file_taints_a_later_one() {
        let run = a_run(2);
        assert!(!run_file(&run, &file_of(&[1, 2]), |id| id == 2, |_| false, |_| false));
        // Shader 2 is not translated again here, so the earlier failure must follow it.
        assert!(!run_file(&run, &file_of(&[2, 3]), |_| false, |_| false, |_| false));
        // A file that shares only a good shader is clean.
        assert!(run_file(&run, &file_of(&[1, 4]), |_| false, |_| false, |_| false));
    }

    #[test]
    fn an_unstored_translation_is_not_clean() {
        let run = a_run(2);
        assert!(!run_file(&run, &file_of(&[1, 2]), |_| false, |_| false, |id| id == 2));
        // Which one was not kept is not known, so a later file with either is not clean.
        assert!(!run_file(&run, &file_of(&[1]), |_| false, |_| false, |_| false));
        assert!(!run_file(&run, &file_of(&[2]), |_| false, |_| false, |_| false));
        assert!(run_file(&run, &file_of(&[3]), |_| false, |_| false, |_| false));
        assert_eq!(run.failed.lock().unwrap().len(), 0, "not a failure to translate");
    }

    #[test]
    fn progress_line_prints_against_the_totals() {
        assert_eq!(
            super::progress_line(25000, (812, 2410, 41, 100), 173.2),
            "25000 shaders in the cache, file 812 of 2410 (33 %, 41 % of bytes), 173 s"
        );
        assert_eq!(
            super::progress_line(1000, (1, 1, 0, 0), 0.0),
            "1000 shaders in the cache, file 1 of 1 (100 %, 0 % of bytes), 0 s"
        );
    }

    /// Shader dumps are game-derived, so a dump directory in the repo is refused, by
    /// `translate` and by `shader-info`, before either reads anything.
    #[test]
    fn dump_inside_repo_is_refused() {
        let repo = env!("CARGO_MANIFEST_DIR");
        let missing = std::env::temp_dir().join("darner-translate-no-such-dir");
        for (switch, value, shader_info) in [
            ("DARNER_EMIT_DUMP", repo.to_owned(), false),
            ("DARNER_FAIL_DUMP", repo.to_owned(), false),
            ("DARNER_DUMP_MATCH", format!("{repo};#"), false),
            ("DARNER_SHADER_SAVE", repo.to_owned(), true),
        ] {
            // SAFETY: no other test in this binary touches the environment, and this one
            // sets one switch at a time.
            unsafe { std::env::set_var(switch, &value) };
            let err = if shader_info {
                crate::shader::run(vec![missing.clone()], false, false)
            } else {
                super::run(vec![missing.clone()], false, false, false, Some(1))
            }
            .unwrap_err();
            // SAFETY: as above; unset so a later run is not refused.
            unsafe { std::env::remove_var(switch) };
            assert!(
                matches!(
                    err.downcast_ref(),
                    Some(darner_core::PolicyError::InsideRepo { .. })
                ),
                "{switch}: {err}"
            );
        }
    }
}
