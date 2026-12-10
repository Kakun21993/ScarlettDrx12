//! Pipeline states. Both descriptions start as on PC: the root signature,
//! then the shader stages (five for graphics, one for compute); streams
//! carry the rest of the graphics state as subobjects of the standard
//! types.
//!
//! Host pipelines are made on a pipeline's first draw, not at creation:
//! The title creates some 60,000 pipelines in its first 20
//! seconds and draws with a few dozen (decision 0007, step 3). Shader
//! containers are shared by content hash and translated once, on first
//! use (decision 0003).
//!
//! shortcut: only vertex plus pixel pipelines from streams and compute
//! pipelines get host pipelines; mesh, tessellation and geometry stages,
//! and the plain graphics description, keep their containers only. The 32-byte
//! packet after the header stays zero: titles only copy it inline, which
//! our null command-list limits keep from running.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use darner_core::FastHashMap;
use std::mem::offset_of;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, PIPELINE, Table, This, guid};
use crate::resource::PAGEABLE_IIDS;

const PIPELINE_IIDS: [Iid; 4] = [
    guid(
        0x765a30f3,
        0xf624,
        0x4c6f,
        [0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
pub(crate) struct Bytecode {
    code: *const u8,
    size: usize,
}

#[repr(C)]
pub(crate) struct GraphicsHead {
    root: This,
    /// Vertex, pixel, domain, hull, geometry.
    stages: [Bytecode; 5],
}

#[repr(C)]
pub(crate) struct ComputeHead {
    root: This,
    stage: Bytecode,
}

/// A shader container a title passed, shared by every pipeline with the
/// same bytes.
pub(crate) struct Shader {
    pub(crate) stage: &'static str,
    /// The first 8 bytes of its BLAKE3, as logged.
    pub(crate) hash: String,
    /// Full 32-byte BLAKE3 hash of [`Self::container`].
    pub(crate) full_hash: [u8; 32],
    container: Vec<u8>,
    /// Its part in the stand-in for the indirect light.
    #[cfg(windows)]
    pub(crate) ambient: Option<crate::ambient::Role>,
    /// A pixel program's part in a mirror's view ([`crate::mirror`]).
    #[cfg(windows)]
    pub(crate) mirror: Option<crate::mirror::Part>,
    #[cfg(windows)]
    translated: OnceLock<Option<Translated>>,
    /// A pixel shader translated for draws under the console's sample mask
    /// ([`Shader::masked`]).
    #[cfg(windows)]
    masked: bool,
    #[cfg(windows)]
    masked_twin: OnceLock<Arc<Shader>>,
}

impl std::fmt::Debug for Shader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.stage, self.hash)
    }
}

/// Every container seen, by full content hash.
static SHADERS: RwLock<Option<FastHashMap<[u8; 32], Arc<Shader>>>> = RwLock::new(None);

/// For the memory lines: containers kept and their bytes, translations
/// kept and the bytes of their host code. None of them is ever let go.
static KEPT: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// What the shader table and the pipeline library keep in memory:
/// containers and their bytes, translations and their bytes, the bytes of
/// the library's file (kept whole while the library lives) and what its
/// last save wrote.
#[cfg(windows)]
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn kept() -> [u64; 7] {
    use std::sync::atomic::Ordering::Relaxed;
    [
        KEPT[0].load(Relaxed),
        KEPT[1].load(Relaxed),
        KEPT[2].load(Relaxed),
        KEPT[3].load(Relaxed),
        library::BLOB.load(Relaxed),
        library::SAVED.load(Relaxed),
        library::TRIMMED_BYTES.load(Relaxed),
    ]
}

/// The shared container for `bytes`.
fn shader(stage: &'static str, bytes: &[u8]) -> Arc<Shader> {
    shader_hashed(stage, bytes, blake3::hash(bytes))
}

/// [`shader`] with `full` already computed from these bytes (not from a
/// pipeline's short recorded name). From the port source.
fn shader_hashed(stage: &'static str, bytes: &[u8], full: blake3::Hash) -> Arc<Shader> {
    let key = *full.as_bytes();
    if let Some(existing) = SHADERS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|map| map.get(&key))
        .cloned()
    {
        return existing;
    }
    let short = full.to_hex()[..16].to_owned();
    #[cfg(windows)]
    let ambient = (stage == "compute").then(|| crate::ambient::role(bytes)).flatten();
    #[cfg(windows)]
    let mirror = (stage == "pixel").then(|| crate::mirror::part(bytes)).flatten();
    let candidate = Arc::new(Shader {
        stage,
        hash: short,
        full_hash: key,
        container: bytes.to_vec(),
        #[cfg(windows)]
        ambient,
        #[cfg(windows)]
        mirror,
        #[cfg(windows)]
        translated: OnceLock::new(),
        #[cfg(windows)]
        masked: false,
        #[cfg(windows)]
        masked_twin: OnceLock::new(),
    });
    let mut shaders = SHADERS.write().unwrap_or_else(|e| e.into_inner());
    match shaders.get_or_insert_with(FastHashMap::default).entry(key) {
        std::collections::hash_map::Entry::Occupied(existing) => existing.get().clone(),
        std::collections::hash_map::Entry::Vacant(slot) => {
            KEPT[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            KEPT[1].fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
            #[cfg(windows)]
            crate::cardmeter::name_shader(&candidate.hash, bytes);
            slot.insert(candidate).clone()
        }
    }
}

#[cfg(windows)]
fn shader_save_dir() -> Option<&'static std::path::Path> {
    static DIR: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| std::env::var_os("DARNER_SHADER_SAVE").filter(|v| !v.is_empty()).map(std::path::PathBuf::from))
        .as_deref()
}

/// A translated shader and the console resources its code reads.
#[cfg(windows)]
pub(crate) struct Translated {
    pub(crate) host: darner_shader::emit::HostShader,
    /// Oversized mesh templates are linked to a pixel signature at PSO creation.
    mesh_requires_link: bool,
    /// A compute program's threads in a group.
    pub(crate) threads: Option<[u32; 3]>,
    pub(crate) used: Vec<darner_shader::UsedResource>,
    pub(crate) tables: crate::draw::TablePlan,
    /// Whether the shader's code can store to buffer memory ([`stores`]);
    /// true when its code is not known.
    pub(crate) stores: bool,
    /// Whether it can store through raw addresses ([`stores_by_address`]).
    pub(crate) stores_by_address: bool,
    /// Whether it can store anywhere a later command may read, textures
    /// included ([`writes`]).
    pub(crate) writes: bool,
    /// Whether it stores through a view it picks from the heap by an index,
    /// once asked (`crate::picked`).
    pub(crate) picks: std::sync::atomic::AtomicU8,
    /// Its code is a replacement's (`DARNER_SHADER_REPLACE`, [`replace`]): it has no
    /// conservative translation for the retry after a refusal (`host::retry_conservative`).
    pub(crate) replaced: bool,
}

#[cfg(windows)]
impl Shader {
    /// The translation, made on first use; a shader that does not
    /// translate is logged once.
    pub(crate) fn translated(&self) -> Option<&Translated> {
        timed(&self.translated, || {
                // Time spent here is part of a slow pipeline's time
                // (`slow-pipelines.txt`); this tells it from the driver's.
                let began = std::time::Instant::now();
                let mut done = translate(&self.container, self.masked);
                let ms = began.elapsed().as_millis() as u64;
                // `DARNER_PORTED_SHADER_REPLACE=1` (the port source's replacements, `crate::shader_replace`,
                // in place of `replace`): a program that does not translate, with a replacement
                // whose interface is made from the console layout
                // (`shader_replace::without_translation`), runs that replacement.
                let mut without = false;
                if !self.masked
                    && ported_shader_replace()
                    && let Err(e) = &done
                    && let Some(t) = untranslated(&self.container, &self.hash, self.stage)
                {
                    tracing::debug!(
                        stage = self.stage,
                        hash = %self.hash,
                        error = %e,
                        "shader does not translate; its replacement is used without a translation"
                    );
                    done = Ok(t);
                    without = true;
                }
                // `DARNER_SHADER_SAVE=<dir>`: each shader as the title gave it (`.cdxil`) and as
                // translated (`.dxil`), by the hash crash reports name it with
                if let Some(dir) = shader_save_dir() {
                    let _ = std::fs::create_dir_all(dir);
                    let stem = format!("{}.{}", self.hash, self.stage);
                    let _ = std::fs::write(dir.join(format!("{stem}.cdxil")), &self.container);
                    if let Ok(t) = &done {
                        let _ = std::fs::write(dir.join(format!("{stem}.dxil")), &t.host.dxil);
                    }
                }
                // `DARNER_SHADER_REPLACE=<dir>`: our own code for the program in place of the
                // translation's, with the translation's bindings (`replace`). After the save, so
                // the save keeps the translator's output. A masked twin keeps its translation: a
                // replacement does not read the sample mask the twin is translated for.
                if !self.masked && ported_shader_replace() {
                    match &mut done {
                        Ok(t) => {
                            let applied = crate::shader_replace::apply(&self.hash, self.stage, &mut t.host);
                            if without && applied.is_none() {
                                done = Err("it does not translate, and its replacement was refused".to_owned());
                            }
                        }
                        Err(_) => crate::shader_replace::untranslated(&self.hash, self.stage),
                    }
                } else if !self.masked
                    && let Ok(t) = &mut done
                {
                    t.replaced = replace::apply(&self.hash, self.stage, &mut t.host);
                }
                // A program that does not translate, with a `.interface` beside its replacement in
                // `DARNER_SHADER_REPLACE`'s folder, runs that replacement (not with the ported
                // replacements on: those take the place of `replace` as a whole, above).
                if !self.masked
                    && !ported_shader_replace()
                    && done.is_err()
                    && let Some(replacement) = replace::without_translation(self)
                {
                    done = Ok(replacement);
                }
                if let Ok(t) = &done {
                    crate::halves::translated(&self.hash, self.stage, &t.host);
                    #[cfg(feature = "diagnostics")]
                    if let [made, left] = t.host.lds_meetings
                        && made + left > 0
                    {
                        use std::sync::atomic::Ordering::Relaxed;
                        LDS_MEETINGS[0].fetch_add(1, Relaxed);
                        LDS_MEETINGS[1].fetch_add(u64::from(made), Relaxed);
                        LDS_MEETINGS[2].fetch_add(u64::from(left), Relaxed);
                        tracing::debug!(
                            hash = %self.hash,
                            made,
                            left,
                            "console waves in two host waves: LDS meetings made, and left out where no LDS write lies \
                             since they met"
                        );
                    }
                    KEPT[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    KEPT[3].fetch_add(t.host.dxil.len() as u64, std::sync::atomic::Ordering::Relaxed);
                }
                if let Ok(t) = &done
                    && t.host.root_uavs.contains(&darner_shader::emit::SLOT_PAIR_MISSES)
                {
                    crate::pairmiss::name(&self.container, &self.hash);
                }
                match &done {
                    Ok(t) => tracing::info!(
                        stage = self.stage,
                        hash = %self.hash,
                        user_data = t.host.user_data.len(),
                        samplers = t.host.samplers.len(),
                        ms,
                        "shader translated"
                    ),
                    Err(e) => {
                        refused::untranslated(&self.hash);
                        tracing::warn!(
                            stage = self.stage,
                            hash = %self.hash,
                            error = %e,
                            ms,
                            "shader does not translate; its pipelines' draws are dropped"
                        )
                    }
                }
                if let Some(e) = darner_shader::emit::live_quads_fell_back() {
                    tracing::debug!(
                        hash = %self.hash,
                        error = %e,
                        "killed lanes: leave at the kill in this program, which does not translate with them going on \
                         with their quad"
                    );
                }
                #[cfg(feature = "diagnostics")]
                if done.is_ok() && self.stage == "pixel" {
                    let kills = darner_shader::emit::live_quad_kills(&self.container);
                    if kills > 0 {
                        use std::sync::atomic::Ordering::Relaxed;
                        LIVE_QUADS[0].fetch_add(1, Relaxed);
                        LIVE_QUADS[1].fetch_add(kills as u64, Relaxed);
                        tracing::trace!(hash = %self.hash, kills, "killed lanes go on with their quad");
                    }
                }
                #[cfg(feature = "diagnostics")]
                if done.is_ok() {
                    use std::sync::atomic::Ordering::Relaxed;
                    for (k, n) in darner_shader::emit::lane_reads(&self.container).into_iter().enumerate() {
                        if n > 0 {
                            LANE_READS[2 * k].fetch_add(1, Relaxed);
                            LANE_READS[2 * k + 1].fetch_add(n as u64, Relaxed);
                        }
                    }
                }
                done.ok()
            })
    }
}

/// `DARNER_PORTED_SHADER_REPLACE=1`: replacements come from the port source's
/// `crate::shader_replace` (with its replacements for programs that do not
/// translate) instead of Darner's `replace`. Off by default.
#[cfg(windows)]
fn ported_shader_replace() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_PORTED_SHADER_REPLACE").is_some_and(|v| v == "1"))
}

/// The time taken to have a shader's translation, in ns since the start: by
/// the thread that made it (with the cache's read and the console program's
/// parse), and by threads that waited for another's to be made. Said in the
/// "host pipelines all made" line (`make::drained`). From the port source.
#[cfg(windows)]
pub(crate) static TRANSLATION_NS: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// `cell`'s translation, made by `init` on first use, its time counted in
/// [`TRANSLATION_NS`] unless it was there already.
#[cfg(windows)]
fn timed(cell: &OnceLock<Option<Translated>>, init: impl FnOnce() -> Option<Translated>) -> Option<&Translated> {
    if let Some(t) = cell.get() {
        return t.as_ref();
    }
    let began = std::time::Instant::now();
    let mut made_here = false;
    let t = cell.get_or_init(|| {
        made_here = true;
        init()
    });
    let ns = u64::try_from(began.elapsed().as_nanos()).unwrap_or(u64::MAX);
    TRANSLATION_NS[usize::from(!made_here)].fetch_add(ns, std::sync::atomic::Ordering::Relaxed);
    t.as_ref()
}

/// For a program that does not translate, what its replacement binds when
/// The port source's replacement folder has one with an interface
/// (`shader_replace::without_translation`), and the console resources its
/// code reads, as [`translate`] gives them.
#[cfg(windows)]
fn untranslated(container: &[u8], hash: &str, stage: &str) -> Option<Translated> {
    use darner_shader::{Container, FourCC, HwStage};
    let c = Container::parse(container).ok()?;
    let part = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC))?;
    let programs = darner_shader::native_programs(part.data).ok()?;
    let native = programs.iter().find(|p| matches!(p.stage, HwStage::Vs | HwStage::Ps | HwStage::Ms | HwStage::Cs))?;
    let host = crate::shader_replace::without_translation(hash, stage, native)?;
    translated_of(container, host, programs).ok()
}

#[cfg(windows)]
impl Shader {
    /// This pixel shader as translated for draws under the console's sample
    /// mask (`darner_shader::emit::with_pixel_mask`): another shader to
    /// pipelines and the pipeline library (its hash ends in "-mask").
    pub(crate) fn masked(&self) -> Arc<Shader> {
        self.masked_twin
            .get_or_init(|| {
                Arc::new(Shader {
                    stage: self.stage,
                    hash: format!("{}-mask", self.hash),
                    full_hash: self.full_hash,
                    container: self.container.clone(),
                    ambient: None,
                    mirror: self.mirror,
                    translated: OnceLock::new(),
                    masked: true,
                    masked_twin: OnceLock::new(),
                })
            })
            .clone()
    }

    /// The console programs of the container; `None` if they are not known.
    pub(crate) fn programs(&self) -> Option<Vec<darner_shader::NativeProgram>> {
        use darner_shader::{Container, FourCC};
        let c = Container::parse(&self.container).ok()?;
        let part = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC))?;
        darner_shader::native_programs(part.data).ok()
    }
}

#[cfg(windows)]
fn translate(container: &[u8], masked: bool) -> Result<Translated, String> {
    use darner_shader::{Container, FourCC};
    // The translation depends on it (a view index past a capped heap).
    crate::descriptor::host::probe_view_limit();
    let c = Container::parse(container).map_err(|e| e.to_string())?;
    let programs = match c.part(FourCC::DXIL).or(c.part(FourCC::ACCC)) {
        Some(part) => darner_shader::native_programs(part.data).map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    let host = if masked {
        crate::shader_cache::host_shader_masked(container)?
    } else {
        crate::shader_cache::host_shader(container)?
    };
    translated_of(container, host, programs)
}

/// [`Translated`] of `host` and the console programs of its `container`.
#[cfg(windows)]
fn translated_of(
    container: &[u8],
    host: darner_shader::emit::HostShader,
    programs: Vec<darner_shader::NativeProgram>,
) -> Result<Translated, String> {
    use darner_shader::HwStage;
    let write_kind = shader_writes(&programs);
    let threads = programs.iter().find_map(|p| match &p.io {
        darner_shader::native::StageIo::Cs(cs) if cs.threads.iter().all(|&n| n > 0) => Some(cs.threads),
        _ => None,
    });
    let used = programs
        .into_iter()
        .find(|p| {
            matches!(
                p.stage,
                HwStage::Vs | HwStage::Ps | HwStage::Ms | HwStage::Cs
            )
        })
        .map(|p| p.used)
        .unwrap_or_default();
    let tables = crate::draw::TablePlan::new(&used, &host.root_indexed_views, &host.table_cbvs);
    crate::hwrt::note_program(container, host.stage, &host.ray_queries);
    let mesh_requires_link = host.stage == HwStage::Ms
        && darner_shader::emit::mesh_link_enabled()
        && darner_shader::emit::mesh_requires_link(&host.dxil).map_err(|e| e.to_string())?;
    Ok(Translated {
        mesh_requires_link,
        host,
        threads,
        used,
        tables,
        stores: write_kind >= ShaderWrites::Buffer,
        stores_by_address: write_kind == ShaderWrites::RawAddress,
        writes: write_kind != ShaderWrites::None,
        picks: Default::default(),
        replaced: false,
    })
}

/// The compute pipelines of the console's ray-tracing structure builder
/// (`XboxBvhBuilder.dll`; its programs are the ones with a spilled
/// user-data table) run **all or none**. Its stages feed each other
/// through memory: a stage that runs on what a dropped stage never wrote
/// computes its store offsets from garbage. The structures lie in plain
/// title memory, between the title's own objects, and a root view has no
/// size, so those stores land on the neighbours (run 98, with 14 of 35
/// stages translated: the title died within a second of the first builder
/// submission, on pointers that had become bounding-box bit patterns).
///
/// So a builder dispatch runs only while every builder pipeline the title
/// has created has a host pipeline; the first builder dispatch makes them
/// all on the spot instead of over the next frames (a stage "still being
/// made" would be a dropped stage). While one cannot be made the builder
/// is off; it is looked at again when the title creates another. A stage
/// that could not be bound stops the stages after it for the rest of that
/// frame and the next ([`builder_rests`]); it turned the builder off for the
/// rest of the run at first.
///
/// shortcut: and only with `DARNER_BVH_BUILDER=1`, until a run has shown
/// the whole builder and the host side of title memory by address
/// (`memory.rs`) working on a card; nothing reads the structures before
/// the programs that walk them translate.
#[cfg(windows)]
struct Builder {
    pipelines: Vec<Arc<make::Pending>>,
    /// Every one of `pipelines` has a host pipeline.
    whole: bool,
    /// One could not be made, of so many (0: none).
    off: usize,
    /// No stage runs before this frame.
    rests: u64,
}

#[cfg(windows)]
static BUILDER: Mutex<Builder> = Mutex::new(Builder {
    pipelines: Vec::new(),
    whole: false,
    off: 0,
    rests: 0,
});

/// Whether `shaders` are a pipeline of the structure builder.
#[cfg(windows)]
fn of_builder(shaders: &[Arc<Shader>]) -> bool {
    use darner_shader::{Container, FourCC};
    let [shader] = shaders else { return false };
    if shader.stage != "compute" {
        return false;
    }
    let Ok(c) = Container::parse(&shader.container) else {
        return false;
    };
    c.part(FourCC::DXIL)
        .and_then(|part| darner_shader::native_programs(part.data).ok())
        .is_some_and(|programs| programs.iter().any(darner_shader::spill::is_spilled))
}

/// `DARNER_BVH_QUARANTINE=1`: what the structure builder's stages store
/// stays in the host's copies and is not copied back into title memory. A
/// check for a first run of the whole builder: a stage that stores where
/// it should not can then not reach the title's own objects (run 98), and
/// the programs that walk the structures read the host's copies anyway.
/// shortcut: not a way to run: the title also reads results back (sizes,
/// counters) and gets none, and a copy's pages are overwritten from title
/// memory when the title writes them.
#[cfg(windows)]
pub(crate) fn builder_quarantined(this: This) -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    is_builder(this) && *ON.get_or_init(|| std::env::var_os("DARNER_BVH_QUARANTINE").is_some_and(|v| v == "1"))
}

/// Whether the title's pipeline `this` is one of the structure builder's.
#[cfg(windows)]
pub(crate) fn is_builder(this: This) -> bool {
    !this.is_null() && pipeline(this).builder
}

/// A stage of the builder was dropped after all: none runs for the rest of
/// this frame and the next (what it fed is not there).
#[cfg(windows)]
pub(crate) fn builder_rests(why: &'static str) {
    let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
    b.rests = crate::frame::current() + 2;
    static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 20 {
        tracing::warn!(why, "the ray-tracing structure builder rests for this frame and the next: its stages run all or none");
    }
}

/// `DARNER_BVH_BUILDER=1`.
#[cfg(windows)]
pub(crate) fn builder_allowed() -> bool {
    static ALLOWED: OnceLock<bool> = OnceLock::new();
    *ALLOWED.get_or_init(|| std::env::var_os("DARNER_BVH_BUILDER").is_some_and(|v| v == "1"))
}

/// Whether the title's rays find what is there this frame: its structure
/// builder runs, or hardware ray tracing (`DARNER_HW_RT=1`, [`crate::hwrt`])
/// builds the structures. The stand-ins for traced light
/// (`crate::ambient`, `crate::mirror`) stand aside then.
#[cfg(windows)]
pub(crate) fn rays_found() -> bool {
    builder_runs() || crate::hwrt::active()
}

/// At a dispatch of a builder pipeline: whether the builder runs (see
/// [`Builder`]).
#[cfg(windows)]
pub(crate) fn builder_runs() -> bool {
    if !builder_allowed() {
        return false;
    }
    let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
    if b.off == b.pipelines.len() || crate::frame::current() < b.rests {
        return false;
    }
    if b.whole {
        return true;
    }
    let missing: Vec<String> = b.pipelines.iter().filter(|p| !make::now(p)).map(|p| make::hashes(p)).collect();
    if !missing.is_empty() {
        b.off = b.pipelines.len();
        tracing::warn!(
            missing = missing.len(),
            of = b.pipelines.len(),
            which = ?missing,
            "the ray-tracing structure builder stays off: not all of its programs have a host pipeline, and its stages run all or none"
        );
        return false;
    }
    b.off = 0;
    tracing::info!(
        pipelines = b.pipelines.len(),
        "the ray-tracing structure builder runs: all of its programs have host pipelines"
    );
    b.whole = true;
    true
}

/// Ordered by the hazards a later command must consider. Raw addresses also
/// imply a buffer write, and either buffer or texture writes set the write flag.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ShaderWrites {
    None,
    Texture,
    Buffer,
    RawAddress,
}

/// Classify all stages during the same instruction decode. Missing or
/// undecodable programs conservatively allow every kind of write.
#[cfg(windows)]
fn shader_writes(programs: &[darner_shader::NativeProgram]) -> ShaderWrites {
    use darner_shader::gfx10::{Encoding, decode};
    if programs.is_empty() {
        return ShaderWrites::RawAddress;
    }
    let mut kind = ShaderWrites::None;
    for program in programs {
        let Ok(code) = decode(&program.code) else {
            return ShaderWrites::RawAddress;
        };
        for inst in code {
            match inst.encoding {
                Encoding::Mubuf | Encoding::Mtbuf | Encoding::Smem | Encoding::Flat | Encoding::Global
                    if inst.name().is_none_or(|n| {
                        (n.contains("store") || n.contains("atomic")) && !n.contains("scratch")
                    }) =>
                {
                    if matches!(inst.encoding, Encoding::Flat | Encoding::Global) {
                        return ShaderWrites::RawAddress;
                    }
                    kind = ShaderWrites::Buffer;
                }
                Encoding::Sop1
                    if inst.name().is_none_or(|n| matches!(n, "s_setpc_b64" | "s_swappc_b64")) =>
                {
                    kind = ShaderWrites::Buffer;
                }
                Encoding::Mimg
                    if kind == ShaderWrites::None
                        && inst.name().is_none_or(|n| n.contains("store") || n.contains("atomic")) =>
                {
                    kind = ShaderWrites::Texture;
                }
                _ => {}
            }
        }
    }
    kind
}

#[repr(C)]
struct Pipeline {
    object: Object,
    packet: [u32; 8],
    /// Each used stage's container.
    shaders: Vec<Arc<Shader>>,
    /// Whether a list has bound it yet (its shaders are logged then).
    bound: std::sync::atomic::AtomicBool,
    /// What its host pipeline is made from, and the host pipeline once made
    /// (by a worker: the title may release the pipeline meanwhile).
    #[cfg(windows)]
    host: Arc<make::Pending>,
    /// The host pipeline with its pixel shader translated for the console's
    /// sample mask, made on the first draw under one ([`host_pipeline_masked`]);
    /// `None` without a pixel shader.
    #[cfg(windows)]
    masked: OnceLock<Option<Arc<make::Pending>>>,
    /// A draw asked for the masked variant (noted for the next run once).
    #[cfg(windows)]
    masked_noted: std::sync::atomic::AtomicBool,
    /// One of the ray-tracing structure builder's ([`Builder`]).
    #[cfg(windows)]
    builder: bool,
    /// Process-local creation ID for correlating a trace across pointer reuse.
    #[cfg(windows)]
    trace_creation: u64,
    /// Its render stage for `DARNER_GPU_SKIP` (`crate::gpuskip::Class` as a byte), from its
    /// programs' names when the switch is on.
    #[cfg(windows)]
    skip_stage: u8,
}
const _: () = assert!(offset_of!(Pipeline, packet) == 0x10);

/// Stage names, in description order.
const GRAPHICS_STAGES: [&str; 5] = ["vertex", "pixel", "domain", "hull", "geometry"];

fn pipeline<'a>(this: This) -> &'a Pipeline {
    // SAFETY: the title passes one of our pipelines.
    unsafe { &*this.cast::<Pipeline>() }
}

/// List method: logs each pipeline's shaders the first time a list binds
/// it, so a run lists the shaders its frames need first.
pub(crate) fn bound(this: This) {
    if this.is_null() {
        return;
    }
    let p = pipeline(this);
    if p.bound.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let frame = crate::frame::current();
    for shader in &p.shaders {
        tracing::info!(pipeline = ?this, frame, stage = shader.stage, size = shader.container.len(), hash = %shader.hash, "first bind");
    }
    // In the trail a device removal reports: a pipeline first drawn with just before a removal
    // is the first suspect (#297: two mesh shaders first bound 13 s before it).
    #[cfg(windows)]
    crate::host::trail(|| {
        let shaders: Vec<String> = p.shaders.iter().map(|s| format!("{} {}", s.stage, s.hash)).collect();
        format!("first bind, frame {frame}: [{}]", shaders.join(", "))
    });
    #[cfg(windows)]
    loose_trace::first_bind(this, p.trace_creation, &p.shaders);
}

/// The host pipeline of a title pipeline; `None` if one of its shaders does
/// not translate, the host refuses it, or it is still being made (its first
/// use starts that, see [`make`]).
#[cfg(windows)]
/// Whether the title pipeline `this` is left out on purpose (`make::left_out`).
pub(crate) fn is_left_out(this: This) -> bool {
    !this.is_null() && make::is_left_out(&pipeline(this).host)
}

/// Whether the draws of title pipeline `this` may write depth or stencil
/// ([`host::GraphicsState::may_write_depth`]); `None` without a pipeline or
/// its graphics state.
#[cfg(windows)]
pub(crate) fn may_write_depth(this: This) -> Option<bool> {
    if this.is_null() {
        return None;
    }
    pipeline(this).host.graphics.as_deref().map(host::GraphicsState::may_write_depth)
}

/// The render stage of the title's pipeline `this` for `DARNER_GPU_SKIP` (`crate::gpuskip`); with
/// none, the other draws or dispatches by `compute`.
#[cfg(windows)]
pub(crate) fn skip_stage(this: This, compute: bool) -> crate::gpuskip::Class {
    use crate::gpuskip::Class;
    let other = if compute { Class::OtherCompute } else { Class::OtherDraws };
    if this.is_null() {
        return other;
    }
    match Class::from_u8(pipeline(this).skip_stage) {
        // A pipeline made while the switch was off, or of the other kind.
        Class::OtherDraws | Class::OtherCompute => other,
        stage => stage,
    }
}

pub(crate) fn host_pipeline<'a>(this: This) -> Option<&'a host::HostPipeline> {
    if this.is_null() {
        return None;
    }
    make::ready(&pipeline(this).host)
}

/// When the host refused the title's pipeline `this` for good (no host pipeline will be made):
/// its shaders, by stage, hash and the title's name (`crate::indirect::direct::guard`; after
/// the port source, 2026-12-06e).
#[cfg(windows)]
pub(crate) fn refused(this: This) -> Option<String> {
    if this.is_null() || !make::refused(&pipeline(this).host) {
        return None;
    }
    let named: Vec<String> = pipeline(this)
        .shaders
        .iter()
        .map(|s| {
            let name = crate::cardmeter::program_name(&s.container).unwrap_or_else(|| "?".to_owned());
            format!("{} {} {name}", s.stage, s.hash)
        })
        .collect();
    Some(named.join(", "))
}

/// The host pipeline of a title pipeline for a draw under the console's
/// sample mask: its pixel shader discards the pixels the mask leaves out
/// (`darner_shader::emit::with_pixel_mask`). `None` while it is being made
/// (its first use starts that) or when there is none; the draw then takes
/// [`host_pipeline`].
#[cfg(windows)]
pub(crate) fn host_pipeline_masked<'a>(this: This) -> Option<&'a host::HostPipeline> {
    if this.is_null() {
        return None;
    }
    let p = pipeline(this);
    let masked = p.masked_pending(true)?;
    make::made_or_start(masked)
}

#[cfg(windows)]
impl Pipeline {
    /// The sample-mask variant's pending host pipeline (`None` without a pixel shader). `drawn`:
    /// asked for by a draw, which notes it for the next run ([`make::masked_drawn`]).
    fn masked_pending(&self, drawn: bool) -> Option<&Arc<make::Pending>> {
        let masked = self
            .masked
            .get_or_init(|| {
                let ps = self.shaders.iter().position(|s| s.stage == "pixel")?;
                let mut shaders = self.shaders.clone();
                shaders[ps] = shaders[ps].masked();
                let graphics = self.host.graphics.as_deref().map(|g| Box::new(g.clone()));
                Some(Arc::new(make::Pending::new(shaders, graphics)))
            })
            .as_ref();
        if drawn && masked.is_some() && !self.masked_noted.swap(true, std::sync::atomic::Ordering::Relaxed) {
            make::masked_drawn(&self.host);
        }
        masked
    }
}

/// Whether one of the containers of the title pipeline `this` is one `f`
/// picks (false for none bound). Known at the call, before any host
/// pipeline is made.
#[cfg(windows)]
pub(crate) fn shaders_any(this: This, f: impl Fn(&Shader) -> bool) -> bool {
    !this.is_null() && pipeline(this).shaders.iter().any(|s| f(s))
}

/// A frame reached our window (`DARNER_HELD_FRAME_MS`).
#[cfg(windows)]
pub(crate) fn presented() {
    make::presented();
}

/// Host pipelines queued and not made yet.
#[cfg(windows)]
pub(crate) fn making() -> u64 {
    make::waiting()
}

/// Host pipelines created or loaded from the library since the start: each
/// is the display driver at its cache of compiled programs (for
/// `crate::ramtrim`'s pipeline gate; from a contributor's fork).
#[cfg(windows)]
pub(crate) fn made_so_far() -> u64 {
    use std::sync::atomic::Ordering::Relaxed;
    library::MADE.load(Relaxed) + library::LOADED.load(Relaxed)
}

/// Whether the display driver is making pipelines now: host pipelines wait
/// to be made, or a pipeline library call (load, make, store, serialise)
/// runs on some thread. Takes the library's call list lock briefly.
#[cfg(windows)]
pub(crate) fn driver_busy() -> bool {
    making() > 0 || library::calls_running()
}

/// The pipeline library's counters since the start, for the benchmark
/// record: host pipelines created and their µs, loaded from the library and
/// their µs.
#[cfg(windows)]
pub(crate) fn library_counts() -> [u64; 4] {
    use std::sync::atomic::Ordering::Relaxed;
    [&library::MADE, &library::MAKE_US, &library::LOADED, &library::LOAD_US]
        .map(|c| c.load(Relaxed))
}

/// Host pipelines, for the performance panel (the port source's): made (compiled by the
/// driver) and loaded from the library since the start; being made now, and
/// queued and not made yet.
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn host_counts() -> [u64; 4] {
    use std::sync::atomic::Ordering::Relaxed;
    [library::MADE.load(Relaxed), library::LOADED.load(Relaxed), make::making_now(), make::waiting()]
}

/// The port source's name for [`host_pipeline_masked`]: the host pipeline for a draw
/// under the console's sample mask. The port source makes a quad mask variant
/// (`translate_quad_masked`, depth-tested after the program, with a pixel
/// stage of its own where the pipeline has none); Darner's masked twin
/// (`with_pixel_mask`) does that job here, and a pipeline without a pixel
/// shader has none (`None`: the draw takes [`host_pipeline`]).
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn quad_pipeline<'a>(this: This) -> Option<&'a host::HostPipeline> {
    host_pipeline_masked(this)
}

/// Draws and dispatches asked of pipelines left out on purpose since the last
/// call (ray-tracing passes without the structure builder).
#[cfg(windows)]
pub(crate) fn take_left_out() -> u64 {
    make::take_left_out()
}

/// Draws and dispatches dropped since the last [`take_drops`], by reason
/// (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
static DROPS: Mutex<Option<FastHashMap<String, u64>>> = Mutex::new(None);

/// Shader hashes as printed in the pipeline diagnostics.
#[cfg(all(windows, feature = "diagnostics"))]
fn parse_skip_hashes(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|hash| !hash.is_empty())
        .filter_map(|hash| {
            if hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                Some(hash.to_ascii_lowercase())
            } else {
                tracing::warn!(
                    hash,
                    "DARNER_SKIP_PIPELINES expects 16-digit shader hashes"
                );
                None
            }
        })
        .collect()
}

#[cfg(all(windows, feature = "diagnostics"))]
fn skipped_shader(p: &Pipeline) -> Option<&str> {
    static HASHES: OnceLock<Vec<String>> = OnceLock::new();
    let hashes = HASHES.get_or_init(|| {
        let value = std::env::var("DARNER_SKIP_PIPELINES").unwrap_or_default();
        parse_skip_hashes(&value)
    });
    if hashes.is_empty() {
        return None;
    }
    p.shaders
        .iter()
        .find(|shader| hashes.contains(&shader.hash))
        .map(|shader| shader.hash.as_str())
}

#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn is_skipped(this: This) -> bool {
    !this.is_null() && skipped_shader(pipeline(this)).is_some()
}

/// Counts a draw or dispatch of `this` intentionally skipped or dropped
/// for want of a host pipeline (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn note_drop(this: This) {
    let why = if this.is_null() {
        Some("no pipeline set".to_owned())
    } else {
        let p = pipeline(this);
        skipped_shader(p)
            .map(|hash| format!("skipped shader {hash}"))
            .or_else(|| make::missing(&p.host))
    };
    if let Some(why) = why {
        note_why_of(this, why);
    }
}

/// Counts a draw or dispatch dropped for `why` (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn note_why(why: String) {
    note_why_of(std::ptr::null(), why);
}

/// [`note_why`] for a draw or dispatch of `this`: its listing line names
/// the pipeline's programs (and whether they are the structure builder's).
/// From the port source.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn note_why_of(this: This, why: String) {
    crate::capture::op(0, || {
        let mut line = format!("DROPPED {why}");
        if !this.is_null() {
            let p = pipeline(this);
            for shader in &p.shaders {
                line.push_str(" | ");
                line.push_str(&shader.hash);
                if p.builder {
                    line.push_str(" (the structure builder's)");
                }
            }
        }
        line
    });
    let mut drops = DROPS.lock().unwrap_or_else(|e| e.into_inner());
    *drops.get_or_insert_with(FastHashMap::default).entry(why).or_default() += 1;
}

/// The drops counted since the last call, most first (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn take_drops() -> Vec<(String, u64)> {
    let drops = DROPS.lock().unwrap_or_else(|e| e.into_inner()).take();
    let mut drops: Vec<(String, u64)> = drops.into_iter().flatten().collect();
    // Frame reports only show the first 40 reasons. Keep ties ordered so
    // a HashMap iteration order change cannot change which reasons appear.
    drops.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    drops
}

/// The stage's container, if it has one.
fn copy(stage: &'static str, code: &Bytecode) -> Option<Arc<Shader>> {
    if code.code.is_null() || code.size == 0 {
        return None;
    }
    // SAFETY: the title passes `size` bytes of shader code.
    Some(shader(stage, unsafe {
        std::slice::from_raw_parts(code.code, code.size)
    }))
}

fn hand_out(
    shaders: Vec<Arc<Shader>>,
    #[cfg(windows)] graphics: Option<Box<host::GraphicsState>>,
    #[cfg(windows)] trace: Option<loose_trace::Created>,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    tracing::trace!(?shaders, "pipeline state");
    #[cfg(windows)]
    let host = make::adopt(make::Pending::new(shaders.clone(), graphics));
    #[cfg(windows)]
    known::note(host.key(), &shaders, host.graphics.as_deref());
    #[cfg(windows)]
    make::early(&host);
    #[cfg(windows)]
    let builder = of_builder(&shaders);
    #[cfg(windows)]
    if builder {
        // Another stage: the group is looked at again at its next dispatch.
        let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
        b.pipelines.push(host.clone());
        b.whole = false;
    }
    #[cfg(windows)]
    let skip_stage = if crate::gpuskip::on() {
        crate::gpuskip::stage_class(shaders.iter().map(|s| (s.stage, s.container.as_slice())))
    } else {
        crate::gpuskip::Class::OtherDraws as u8
    };
    let pipeline = Box::new(Pipeline {
        object: Object::new(&FUNCTIONS),
        packet: [0; 8],
        #[cfg(windows)]
        host,
        #[cfg(windows)]
        masked: OnceLock::new(),
        #[cfg(windows)]
        masked_noted: std::sync::atomic::AtomicBool::new(false),
        #[cfg(windows)]
        builder,
        shaders,
        bound: std::sync::atomic::AtomicBool::new(false),
        #[cfg(windows)]
        trace_creation: trace.as_ref().map_or(0, loose_trace::Created::seq),
        #[cfg(windows)]
        skip_stage,
    });
    // Drawn under a sample mask in an earlier run: its masked variant is started now too.
    #[cfg(windows)]
    if make::masked_wanted(&pipeline.host)
        && let Some(masked) = pipeline.masked_pending(false)
    {
        make::early(masked);
    }
    #[cfg(windows)]
    let pointer = std::ptr::from_ref(&*pipeline) as usize;
    let result = object::hand_out(PIPELINE, pipeline, iid, &PIPELINE_IIDS, out);
    #[cfg(windows)]
    if let Some(trace) = trace {
        trace.record(if result == crate::object::S_OK { pointer } else { 0 }, result);
    }
    result
}

/// Device method.
pub(crate) extern "system" fn create_graphics(
    _: This,
    desc: *const GraphicsHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let stages = GRAPHICS_STAGES.iter().zip(&desc.stages);
    let shaders: Vec<_> = stages.filter_map(|(s, c)| copy(s, c)).collect();
    #[cfg(windows)]
    let trace = loose_trace::begin(loose_trace::Operation::Graphics)
        .map(|event| loose_trace::Created::new(event, desc.root as usize, &shaders));
    hand_out(
        shaders,
        #[cfg(windows)]
        None,
        #[cfg(windows)]
        trace,
        iid,
        out,
    )
}

/// Device method.
pub(crate) extern "system" fn create_compute(
    _: This,
    desc: *const ComputeHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    compute(desc, iid, out, false)
}

fn compute(desc: *const ComputeHead, iid: *const Iid, out: *mut This, _extended: bool) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let shaders: Vec<_> = copy("compute", &desc.stage).into_iter().collect();
    #[cfg(windows)]
    let trace = if _extended {
        loose_trace::begin(loose_trace::Operation::ComputeX)
            .map(|event| loose_trace::Created::new(event, desc.root as usize, &shaders))
    } else {
        None
    };
    hand_out(
        shaders,
        #[cfg(windows)]
        None,
        #[cfg(windows)]
        trace,
        iid,
        out,
    )
}

/// Device method 0x1f0: the plain compute description plus console
/// extensions `(desc, extension count, extensions, iid, out)`.
/// shortcut: the extensions (console shader settings) are ignored, as is
/// the rest of the description.
pub(crate) extern "system" fn create_compute_x(
    _: This,
    desc: *const ComputeHead,
    _extensions: u32,
    _extended: *const u8,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    compute(desc, iid, out, true)
}

/// A container holding one `ACCC` part: an `FSPX` of `entries` (kind, data), as
/// the console compiler stores a compute program that another compiler made
/// (`darner_shader::native::fspx_program` reads it back).
#[allow(dead_code)]
fn fspx_container(entries: &[(u32, &[u8])]) -> Vec<u8> {
    let mut fspx = b"FSPX".to_vec();
    fspx.extend(1u32.to_le_bytes());
    fspx.extend((entries.len() as u32).to_le_bytes());
    fspx.extend(0u32.to_le_bytes());
    let mut at = 0x10 + 16 * entries.len();
    for (kind, data) in entries {
        for word in [*kind, at as u32, data.len() as u32, 0] {
            fspx.extend(word.to_le_bytes());
        }
        at += data.len();
    }
    for (_, data) in entries {
        fspx.extend_from_slice(data);
    }
    let size = fspx.len() as u32;
    fspx[12..16].copy_from_slice(&size.to_le_bytes());
    // The container: header, one part offset, the part.
    let total = 0x20 + 4 + 8 + fspx.len();
    let mut out = b"DXBC".to_vec();
    out.extend([0u8; 16]);
    out.extend(1u16.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out.extend((total as u32).to_le_bytes());
    out.extend(1u32.to_le_bytes());
    out.extend(0x24u32.to_le_bytes());
    out.extend(b"ACCC");
    out.extend(size.to_le_bytes());
    out.extend(fspx);
    out
}

/// One stage of a deserialize description: the native code and its
/// metadata, each a pointer and a byte count.
#[repr(C)]
pub(crate) struct DeserializedStage {
    code: *const u8,
    code_size: usize,
    metadata: *const u8,
    metadata_size: usize,
}

/// What device method 0x218 (`DeserializeComputePipelineStateX`) takes: the
/// root signature, the pipeline's register packet and metadata, then the
/// compute stage.
#[repr(C)]
pub(crate) struct DeserializeCompute {
    root: This,
    packet: *const u8,
    packet_size: usize,
    metadata: *const u8,
    metadata_size: usize,
    cs: DeserializedStage,
}

/// The kinds of an `FSPX` blob's entries that a compute pipeline has: the
/// register packet, the pipeline metadata, the code and its metadata.
const FSPX_KINDS: [u32; 4] = [0, 1, 6, 7];

/// The parts of a pipeline the console serialized, put back the way its
/// compiler stores them in a shader container: an `FSPX` blob (the four
/// parts, kinds [`FSPX_KINDS`], each 16-byte aligned) as the data of an
/// `ACCC` part, alone in a `DXBC` container. The translator reads that as
/// it reads the FidelityFX shaders that come as such containers
/// (`darner_shader::native::fspx_program`). The container's digest is the
/// blob's BLAKE3, cut to 16 bytes: no console compiler computed it.
pub(crate) fn fspx_container_parts(parts: [&[u8]; 4]) -> Vec<u8> {
    const HEADER: usize = 16;
    let align = |n: usize| n.next_multiple_of(16);
    let mut blob = vec![0u8; align(HEADER + 16 * parts.len())];
    let mut entries = Vec::with_capacity(parts.len());
    for (kind, part) in FSPX_KINDS.into_iter().zip(parts) {
        entries.push((kind, blob.len(), part.len()));
        blob.extend_from_slice(part);
        blob.resize(align(blob.len()), 0);
    }
    let total = blob.len();
    blob[0..4].copy_from_slice(b"FSPX");
    blob[4..8].copy_from_slice(&1u32.to_le_bytes());
    blob[8..12].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    blob[12..16].copy_from_slice(&(total as u32).to_le_bytes());
    for (i, (kind, offset, size)) in entries.into_iter().enumerate() {
        let at = HEADER + 16 * i;
        blob[at..at + 4].copy_from_slice(&kind.to_le_bytes());
        blob[at + 4..at + 8].copy_from_slice(&(offset as u32).to_le_bytes());
        blob[at + 8..at + 12].copy_from_slice(&(size as u32).to_le_bytes());
    }
    // DXBC: magic, digest, version 1.0, total size, one part at 0x24.
    const PART: usize = 0x24;
    let size = PART + 8 + blob.len();
    let mut container = Vec::with_capacity(size);
    container.extend_from_slice(b"DXBC");
    container.extend_from_slice(&blake3::hash(&blob).as_bytes()[..16]);
    container.extend_from_slice(&1u16.to_le_bytes());
    container.extend_from_slice(&0u16.to_le_bytes());
    container.extend_from_slice(&(size as u32).to_le_bytes());
    container.extend_from_slice(&1u32.to_le_bytes());
    container.extend_from_slice(&(PART as u32).to_le_bytes());
    container.extend_from_slice(b"ACCC");
    container.extend_from_slice(&(blob.len() as u32).to_le_bytes());
    container.extend_from_slice(&blob);
    container
}

/// Whether compute pipelines the console serialized are loaded
/// (`DARNER_DESERIALIZE_COMPUTE=1`). Off by default: refused, the title
/// builds those pipelines itself, from shaders that translate. Loaded, many
/// of its own compute pipelines (not only FidelityFX's) came from console
/// code the translator does not take, and their dispatches were dropped:
/// the scene stayed grey behind the interface (2026-11-28).
fn deserialize_compute_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_DESERIALIZE_COMPUTE").is_some_and(|v| v == "1"))
}

/// Device method 0x218 `DeserializeComputePipelineStateX(desc, iid, out)`:
/// a compute pipeline from the parts `SerializeComputePipelineStateX` gave
/// on a console. The title's FidelityFX upscaler loads its pipelines this
/// way, from the same `FSPX` parts its shader containers carry, so they
/// become such a container ([`fspx_container`]) and a pipeline like any
/// other. Like [`create_compute`], the root signature is the one the list
/// binds. Only with [`deserialize_compute_on`]; otherwise refused as an
/// unloaded pipeline is ([`crate::device::unknown_pipeline`]).
pub(crate) extern "system" fn deserialize_compute(
    this: This,
    desc: *const DeserializeCompute,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    if !out.is_null() {
        // SAFETY: the title's out pointer.
        unsafe { *out = std::ptr::null() };
    }
    if !deserialize_compute_on() {
        return crate::device::unknown_pipeline::<0x218>(this, desc.cast(), iid, out);
    }
    load_compute(desc, iid, out)
}

/// [`deserialize_compute`]'s loading. A description with a part missing,
/// or whose program does not read, fails as a bad argument with `out` null.
fn load_compute(desc: *const DeserializeCompute, iid: *const Iid, out: *mut This) -> HRESULT {
    if !out.is_null() {
        // SAFETY: the title's out pointer.
        unsafe { *out = std::ptr::null() };
    }
    // SAFETY: the title passes a description (null is tolerated).
    let Some(d) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let part = |at: *const u8, size: usize| -> Option<&[u8]> {
        // SAFETY: the title passes `size` bytes at each part.
        (!at.is_null() && size > 0).then(|| unsafe { std::slice::from_raw_parts(at, size) })
    };
    let parts = [
        part(d.packet, d.packet_size),
        part(d.metadata, d.metadata_size),
        part(d.cs.code, d.cs.code_size),
        part(d.cs.metadata, d.cs.metadata_size),
    ];
    let [
        Some(packet),
        Some(metadata),
        Some(code),
        Some(code_metadata),
    ] = parts
    else {
        tracing::warn!("DeserializeComputePipelineStateX: a part is missing");
        return E_INVALIDARG;
    };
    let container = fspx_container_parts([packet, metadata, code, code_metadata]);
    if let Err(e) = darner_shader::native::fspx_program(&container[0x2c..]) {
        tracing::warn!(%e, "DeserializeComputePipelineStateX: the program does not read");
        return E_INVALIDARG;
    }
    hand_out(
        vec![shader("compute", &container)],
        #[cfg(windows)]
        None,
        #[cfg(windows)]
        None,
        iid,
        out,
    )
}

/// A pipeline described as a stream: its size and the subobjects, each a
/// type then its data, padded to 8 bytes before the next subobject.
#[repr(C)]
pub(crate) struct StreamDesc {
    size: usize,
    stream: *const u8,
}

/// A subobject type's size (type included), and the stage it is if it is a
/// shader. The console numbers amplification and mesh shaders 23 and 24
/// (PC: 24 and 25); its own types from 25 on are not sized yet.
fn subobject(kind: u32) -> Option<(usize, Option<&'static str>)> {
    let stage = |name| Some((24, Some(name)));
    match kind {
        1 => stage("vertex"),
        2 => stage("pixel"),
        3 => stage("domain"),
        4 => stage("hull"),
        5 => stage("geometry"),
        6 => stage("compute"),
        23 => stage("amplification"),
        24 => stage("mesh"),
        0 => Some((16, None)),
        12 | 19 => Some((24, None)),
        7 | 15 => Some((40, None)),
        8 => Some((336, None)),
        10 => Some((48, None)),
        11 => Some((56, None)),
        17 => Some((16, None)),
        21 => Some((64, None)),
        22 => Some((32, None)),
        9 | 13 | 14 | 16 | 18 | 20 => Some((8, None)),
        _ => None,
    }
}

/// Bytes of a subobject the reader uses, excluding its trailing alignment.
/// Blend and sample-description subobjects are padded to 8 bytes for the next
/// subobject, but the final subobject need not include that padding: the
/// type, then `D3D12_BLEND_DESC` (328 bytes) or `DXGI_SAMPLE_DESC` (8).
/// From the port source, commit bd86052.
fn subobject_data_size(kind: u32, padded_size: usize) -> usize {
    let data_size = match kind {
        // `D3D12_BLEND_DESC`: two BOOLs and eight 40-byte target blends.
        8 => 8 + 8 * 40,
        // `DXGI_SAMPLE_DESC`: count and quality.
        17 => 8,
        _ => return padded_size,
    };
    4 + data_size
}

/// The exclusive end of a subobject. A missing alignment tail is allowed
/// only when the subobject's data ends exactly at the end of the stream.
/// From the port source.
fn subobject_end(at: usize, padded_size: usize, data_size: usize, total: usize) -> Option<usize> {
    let data_end = at.checked_add(data_size)?;
    let padded_end = at.checked_add(padded_size)?;
    if padded_end <= total {
        Some(padded_end)
    } else {
        (data_end == total).then_some(data_end)
    }
}

/// `DARNER_PORTED_STREAM_REJECT=1`: a stream with a truncated subobject fails
/// as a bad argument, as the port source does, instead of keeping what came before it.
fn reject_truncated_streams() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_PORTED_STREAM_REJECT").is_some_and(|v| v == "1"))
}

/// Device method: a pipeline from a stream; the shaders are kept, and the
/// graphics state for the host pipeline.
pub(crate) extern "system" fn create_stream(
    _: This,
    desc: *const StreamDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if desc.stream.is_null() {
        return E_INVALIDARG;
    }
    let mut shaders = Vec::new();
    #[cfg(windows)]
    let mut graphics = host::GraphicsState::default();
    #[cfg(windows)]
    let mut has_depth_stencil = false;
    #[cfg(windows)]
    let event = loose_trace::begin(loose_trace::Operation::Stream);
    #[cfg(windows)]
    let mut root = 0;
    let mut at = 0;
    while desc.size.saturating_sub(at) >= 8 {
        // SAFETY: inside the stream the title passes.
        let kind = unsafe { desc.stream.add(at).cast::<u32>().read_unaligned() };
        let Some((size, stage)) = subobject(kind) else {
            tracing::warn!(
                kind,
                at,
                "pipeline subobject of unknown size; the rest is ignored"
            );
            break;
        };
        // The final subobject may leave out its alignment tail (the port source's bounds).
        let data_size = subobject_data_size(kind, size);
        let Some(end) = subobject_end(at, size, data_size, desc.size) else {
            if reject_truncated_streams() {
                tracing::warn!(
                    kind,
                    at,
                    size,
                    data_size,
                    stream = desc.size,
                    "truncated pipeline subobject; the description is rejected (DARNER_PORTED_STREAM_REJECT=1)"
                );
                return E_INVALIDARG;
            }
            tracing::warn!(
                kind,
                at,
                size,
                data_size,
                stream = desc.size,
                "truncated pipeline subobject; the rest is ignored"
            );
            break;
        };
        if let Some(stage) = stage {
            // SAFETY: a shader subobject has its bytecode at +8 (may be unaligned).
            let code = unsafe { desc.stream.add(at + 8).cast::<Bytecode>().read_unaligned() };
            shaders.extend(copy(stage, &code));
        }
        #[cfg(windows)]
        if kind == 0 && event.is_some() && size <= desc.size - at {
            root = loose_trace::stream_root(desc.stream, at + 8);
        }
        #[cfg(windows)]
        {
            // SAFETY: the subobject's data bytes (`data_size`) lie at `at`,
            // checked above.
            let _took = unsafe { graphics.read(kind, desc.stream.add(at)) };
            has_depth_stencil |= matches!(kind, 11 | 21);
        }
        at = end;
    }
    #[cfg(windows)]
    graphics.apply_stream_defaults(has_depth_stencil);
    #[cfg(windows)]
    let trace = event.map(|event| loose_trace::Created::new(event, root, &shaders));
    hand_out(
        shaders,
        #[cfg(windows)]
        Some(Box::new(graphics)),
        #[cfg(windows)]
        trace,
        iid,
        out,
    )
}

#[cfg(all(test, windows))]
pub(super) fn read_stream_graphics(stream: &[u8]) -> host::GraphicsState {
    let desc = StreamDesc {
        size: stream.len(),
        stream: stream.as_ptr(),
    };
    let mut out = std::ptr::null();
    assert_eq!(create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut out), object::S_OK);
    // SAFETY: `create_stream` returned one of our `Pipeline` objects.
    let g = unsafe { &*out.cast::<Pipeline>() }
        .host
        .graphics
        .as_deref()
        .expect("stream pipeline has graphics state")
        .clone();
    assert_eq!(release(out), 0);
    g
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &PIPELINE_IIDS).then_some(this);
    object::answer(PIPELINE, iid, found, out)
}
extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<Pipeline>(this)
}

/// `GetInformationX(type, options, blob)` (0x58): the console
/// driver's facts about the pipeline's own native shader, its scratch size
/// per wave (type 0) or its symbol table (type 1). The host's translated
/// shaders have neither, so this fails with the blob null, as `_Out_`
/// asks (the generic stub left it as the caller had it); each type is
/// logged once. AMD's upscaler asks on Series S.
extern "system" fn information_x(
    _: This,
    kind: u32,
    _options: u64,
    out: *mut *mut std::ffi::c_void,
) -> HRESULT {
    use std::sync::atomic::{AtomicU32, Ordering};
    static ASKED: AtomicU32 = AtomicU32::new(0);
    if !out.is_null() {
        // SAFETY: the caller's out pointer.
        unsafe { out.write(std::ptr::null_mut()) };
    }
    if kind < 32 && ASKED.fetch_or(1 << kind, Ordering::Relaxed) & (1 << kind) == 0 {
        tracing::info!(
            kind,
            "GetInformationX: the console shader's information is not known here"
        );
    }
    object::E_NOTIMPL
}

/// IUnknown 3, object 4, device child 1, pipeline 3.
static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<PIPELINE, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[11] = information_x as *const (); // 0x58
    Table(f)
};
const _: () = assert!(object::slots(&FUNCTIONS) >= object::console_slots::PIPELINE);

#[cfg(windows)]
pub(crate) mod held;
#[cfg(windows)]
pub(crate) mod host;
#[cfg(windows)]
pub mod known;
#[cfg(windows)]
mod library;

/// Saves the host pipeline library now (a process that is about to end at
/// once, as the settings menu's save and close or restart ends it, would
/// otherwise lose every pipeline made since the last save).
pub(crate) fn save_library_now() {
    #[cfg(windows)]
    library::save(true);
}
#[cfg(windows)]
pub(crate) mod loose_trace;
#[cfg(windows)]
mod make;
#[cfg(windows)]
pub(crate) mod samplers;
#[cfg(windows)]
pub(crate) mod refused;
#[cfg(windows)]
mod replace;

/// Lets the pipeline library's mapped file go from memory when no pipeline
/// has loaded for a while (`library::trim`); called by the host's sweep.
#[cfg(windows)]
pub(crate) fn trim_library() {
    library::trim();
}

/// For a crash report: the pipeline library calls running (the crashing thread's
/// marked), or nothing. A driver's compiler that faults names no pipeline itself.
#[cfg(windows)]
pub fn running_calls_at_crash() -> String {
    library::running_calls_at_crash()
}

/// The pipeline library's part of the report when the host device is
/// removed (`library::removal_note`).
#[cfg(windows)]
pub(crate) fn library_removal_note() -> String {
    library::removal_note()
}

/// Keeps compiled host pipelines, and the list of title pipelines to start
/// early, in `dir` (a folder of the cache) across runs.
#[cfg(windows)]
pub fn use_pipeline_cache(dir: std::path::PathBuf) {
    // A title can change the working directory after the cache is configured.
    library::use_pipeline_cache(std::path::absolute(&dir).unwrap_or(dir));
}

/// The configured cache root shared by the pipelines and shaders.
#[cfg(windows)]
pub(crate) fn cache_root() -> Option<std::path::PathBuf> {
    let dir = library::folder()?;
    dir.parent().filter(|root| root.is_absolute()).map(std::path::Path::to_path_buf)
}

/// Saves the pipeline cache now if anything was added (at the end of a
/// title's run: a library grown too large is rebuilt with the pipelines the
/// run used, `library::finish`).
#[cfg(windows)]
pub fn save_pipeline_cache() {
    refused::summary(true);
    held::at_exit();
    library::finish();
}

/// `dump` prints every thread's stack (`darner_loader::dump_stacks`); the
/// stall observer calls it once a run, at its second report of a stall
/// (`crate::stall`). From the port source.
#[cfg(windows)]
pub fn stacks_at_stall(dump: fn()) {
    crate::stall::stacks_with(dump);
}

/// Whether graphics pipelines made ahead are kept for the run
/// (`make::configure_graphics_pipeline_residency`). From the port source.
#[cfg(windows)]
pub use make::configure_graphics_pipeline_residency;

/// The title's watchdog heartbeat is at `at` (`darner_loader::watchdog_heartbeat`):
/// with `DARNER_PORTED_WATCHDOG_FEED=1` it is fed while pipelines are queued
/// (`make::feed_watchdog_at`). From the port source.
#[cfg(windows)]
pub fn feed_watchdog_at(at: usize) {
    make::feed_watchdog_at(at);
}

/// Whether the title is kept at its menu while its pipelines are made
/// (`make::holding_input`; `DARNER_PORTED_HOLD=1`, else never). From the port source.
#[cfg(windows)]
pub fn holding_input() -> bool {
    make::holding_input()
}

/// Holds the calling title thread until every queued pipeline is made
/// (`make::wait_until_all_made`; `DARNER_PORTED_WAIT_ALL_MADE=1`, else it
/// returns at once). From the port source.
#[cfg(windows)]
pub fn wait_until_all_made() {
    make::wait_until_all_made();
}

/// The diagnostics report's line of the pipeline library (the port source's line of
/// its pipeline blobs; Darner keeps one library, `library`).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn blobs_report() {
    use std::sync::atomic::Ordering::Relaxed;
    tracing::debug!(
        "host pipelines since the start: {} made by the driver ({} ms), {} loaded from the library ({} ms), \
         {} started early, {} being made now, {} queued",
        library::MADE.load(Relaxed),
        library::MAKE_US.load(Relaxed) / 1000,
        library::LOADED.load(Relaxed),
        library::LOAD_US.load(Relaxed) / 1000,
        library::EARLY.load(Relaxed),
        make::making_now(),
        make::waiting()
    );
}

/// Pixel programs translated (or taken from the cache) whose killed lanes go on with their
/// quad, and their kills (`darner_shader::emit::live_quad_kills`). From the port source.
#[cfg(all(windows, feature = "diagnostics"))]
static LIVE_QUADS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Compute programs translated (or taken from the cache), not replaced, whose console waves run
/// as two host waves that meet around their LDS accesses, with their meetings made and left out
/// (`darner_shader::emit::HostShader::lds_meetings`). From the port source.
#[cfg(all(windows, feature = "diagnostics"))]
static LDS_MEETINGS: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// The diagnostics report's line of [`LDS_MEETINGS`].
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn lds_meetings_report() {
    use std::sync::atomic::Ordering::Relaxed;
    tracing::debug!(
        "compute programs whose console waves are two host waves meeting around their LDS accesses: {} \
         translated since the start, {} meetings made in them and {} left out where no LDS write lies since \
         they met (each named in a line \"console waves in two host waves\")",
        LDS_MEETINGS[0].load(Relaxed),
        LDS_MEETINGS[1].load(Relaxed),
        LDS_MEETINGS[2].load(Relaxed)
    );
}

/// Programs translated (or taken from the cache) that read other lanes as the console's lanes, and
/// those instructions, by kind (`darner_shader::emit::lane_reads`): pixel reads within a quad,
/// compute samples with implicit derivatives, `ds_bpermute_b32` in a compute wave of 64. From the port source.
#[cfg(all(windows, feature = "diagnostics"))]
static LANE_READS: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// The diagnostics report's line of [`LANE_READS`].
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn lane_reads_report() {
    use std::sync::atomic::Ordering::Relaxed;
    let n = |k: usize| LANE_READS[k].load(Relaxed);
    tracing::debug!(
        "cross-lane reads as the console's, translated since the start: pixel programs reading within their \
         quads through quad operations (helper lanes included) {} ({} reads); compute programs sampling by \
         gradients from their quads {} ({} samples); compute programs permuting within each half of a wave of \
         64 {} ({} permutes)",
        n(0),
        n(1),
        n(2),
        n(3),
        n(4),
        n(5)
    );
}

/// The diagnostics report's line of [`LIVE_QUADS`].
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn live_quads_report() {
    use std::sync::atomic::Ordering::Relaxed;
    tracing::debug!(
        "pixel programs whose killed lanes go on with their quad (structure::live_quad_sources): {} \
         translated since the start, {} kills in them (each named in a line \"killed lanes go on \
         with their quad\")",
        LIVE_QUADS[0].load(Relaxed),
        LIVE_QUADS[1].load(Relaxed)
    );
}

#[cfg(test)]
mod tests {
    /// `GetInformationX` (slot 0x58) fails for both of its types and leaves
    /// the blob null, whatever the caller's pointer held.
    #[test]
    fn information_is_refused_with_a_null_blob() {
        type Info =
            extern "system" fn(super::This, u32, u64, *mut *mut std::ffi::c_void) -> super::HRESULT;
        // SAFETY: slot 0x58 holds `information_x`, of this signature.
        let info: Info = unsafe { std::mem::transmute(super::FUNCTIONS.0[0x58 / 8]) };
        for kind in [0, 1] {
            let mut blob = std::ptr::dangling_mut::<std::ffi::c_void>();
            assert_eq!(
                info(std::ptr::null(), kind, 0, &mut blob),
                crate::object::E_NOTIMPL
            );
            assert!(blob.is_null());
        }
        assert_eq!(
            info(std::ptr::null(), 0, 0, std::ptr::null_mut()),
            crate::object::E_NOTIMPL
        );
    }

    #[cfg(all(windows, feature = "diagnostics"))]
    #[test]
    fn skip_hashes_accepts_full_hashes_only() {
        assert!(super::parse_skip_hashes(" , ").is_empty());
        assert_eq!(
            super::parse_skip_hashes(" 0123456789ABCDEF, 0123456789abcde, xyz, 0011223344556677,"),
            ["0123456789abcdef", "0011223344556677"]
        );
    }

    use super::*;
    use crate::object::{S_OK, slot};

    #[cfg(windows)]
    fn program(words: &[u32]) -> darner_shader::NativeProgram {
        darner_shader::NativeProgram {
            stage: darner_shader::HwStage::Cs,
            wave64: false,
            vgprs: 0,
            layout: Vec::new(),
            used: Vec::new(),
            io: darner_shader::native::StageIo::None,
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        }
    }

    #[cfg(windows)]
    #[test]
    fn shader_write_classes_preserve_hazard_flags() {
        use ShaderWrites::{Buffer, None, RawAddress, Texture};
        const END: u32 = 0xBF81_0000;
        let single = |words: &[u32]| shader_writes(&[program(words)]);
        assert_eq!(single(&[END]), None);
        assert_eq!(single(&[0xE070_0000, 0, END]), Buffer, "buffer_store_dword");
        assert_eq!(single(&[0xDC70_0000, 0, END]), RawAddress, "flat_store_dword");
        assert_eq!(single(&[0xDC70_8000, 0, END]), RawAddress, "global_store_dword");
        assert_eq!(single(&[0xDC70_4000, 0, END]), None, "scratch_store_dword");
        assert_eq!(single(&[0xF000_3F08, 0x0002_0206, END]), None, "image_load");
        assert_eq!(single(&[0xF020_3F08, 0x0002_0206, END]), Texture, "image_store");
        assert_eq!(single(&[0xF044_3108, 0x0002_0206, END]), Texture, "image_atomic_add");
        assert_eq!(single(&[0xBE80_2000, END]), Buffer, "s_setpc_b64");
        assert_eq!(shader_writes(&[]), RawAddress);
        let image = || program(&[0xF020_3F08, 0x0002_0206, END]);
        let buffer = || program(&[0xE070_0000, 0, END]);
        assert_eq!(shader_writes(&[image(), buffer()]), Buffer);
        assert_eq!(shader_writes(&[buffer(), image()]), Buffer);
        assert_eq!(shader_writes(&[buffer(), program(&[END]), program(&[0xDC70_0000, 0, END])]), RawAddress);
        let mut undecodable = program(&[END]);
        undecodable.code.push(0);
        assert_eq!(shader_writes(&[image(), undecodable]), RawAddress);
    }

    /// The parts of a `DARNER_DUMP_PSO` file: the 128-byte description, then
    /// each (address, size, bytes).
    fn dumped_parts(file: &[u8]) -> Vec<&[u8]> {
        let (mut parts, mut at) = (Vec::new(), 128);
        while at + 16 <= file.len() {
            let size = u64::from_le_bytes(file[at + 8..at + 16].try_into().unwrap()) as usize;
            parts.push(&file[at + 16..at + 16 + size]);
            at += 16 + size;
        }
        parts
    }

    /// The four parts of a program that does nothing (`s_endpgm`, one thread
    /// to a group), made by hand, go into a container that reads back as one
    /// compute program of that code.
    #[test]
    fn loose_parts_make_a_container_that_reads_back() {
        let code = 0xBF81_0000u32.to_le_bytes();
        // Registers (0x1c bytes): thread-group size 1 x 1 x 1 at +0x0c, flags at +0x12.
        let mut packet = vec![0u8; 0x1c];
        for axis in 0..3 {
            packet[0x0c + 2 * axis] = 1;
        }
        let hash = [0u8; 0x14];
        // Metadata: the header (0x403, its size less 0x14, code dwords, 0, 0x40, first
        // user data dword, no 0x41 record), then the 0x43 record that ends it.
        let mut meta = vec![0u8; 0x18 + 32];
        meta[0..4].copy_from_slice(&0x403u32.to_le_bytes());
        let size = meta.len() as u32 - 0x14;
        meta[4..8].copy_from_slice(&size.to_le_bytes());
        meta[8..12].copy_from_slice(&1u32.to_le_bytes());
        meta[20] = 0x40;
        meta[0x18] = 0x43;
        let container = fspx_container(&[(0, &packet), (1, &hash), (6, &code), (7, &meta)]);
        let c = darner_shader::Container::parse(&container).expect("a container");
        let part = c.part(darner_shader::FourCC::ACCC).expect("the ACCC part");
        let programs = darner_shader::native_programs(part.data).expect("reads as native programs");
        let [program] = programs.as_slice() else { panic!("{} programs", programs.len()) };
        assert_eq!(program.stage, darner_shader::HwStage::Cs);
        assert_eq!(program.code, code);
        // The same parts give the same container; another code another one.
        let again = fspx_container(&[(0, &packet), (1, &hash), (6, &code), (7, &meta)]);
        assert_eq!(container, again);
        let other = fspx_container(&[(0, &packet), (1, &hash), (6, &[0u8; 4]), (7, &meta)]);
        assert_ne!(container, other);
    }

    /// `DARNER_TEST_PSO_DIR=<dir>` of `DARNER_DUMP_PSO` files: every
    /// `0x218-*.bin` goes into a container, which has to read as a compute
    /// program and translate.
    #[test]
    #[ignore = "needs DARNER_TEST_PSO_DIR"]
    fn loose_compute_dumps_translate() {
        let Some(dir) = std::env::var_os("DARNER_TEST_PSO_DIR") else { return };
        // A host with 32 lanes in a wave, as the run's GPU says.
        darner_shader::emit::set_host_max_wave(32);
        let (mut seen, mut read, mut translated) = (0, 0, 0);
        let mut errors = std::collections::BTreeMap::<String, u32>::new();
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            if !entry.file_name().to_string_lossy().starts_with("0x218-") {
                continue;
            }
            let file = std::fs::read(entry.path()).unwrap();
            let parts = dumped_parts(&file);
            let [packet, hash, code, meta, ..] = parts.as_slice() else { continue };
            seen += 1;
            let container = fspx_container(&[(0, packet), (1, hash), (6, code), (7, meta)]);
            let c = darner_shader::Container::parse(&container).unwrap();
            let part = c.part(darner_shader::FourCC::ACCC).unwrap();
            match darner_shader::native_programs(part.data) {
                Ok(programs) if programs.len() == 1 => read += 1,
                other => {
                    *errors.entry(format!("read: {:?}", other.err())).or_default() += 1;
                    continue;
                }
            }
            match darner_shader::emit::translate(&container) {
                Ok(_) => translated += 1,
                Err(e) => *errors.entry(format!("translate: {e}")).or_default() += 1,
            }
        }
        eprintln!("{seen} dumps, {read} read, {translated} translated");
        for (what, n) in &errors {
            eprintln!("  {n:4} {what}");
        }
        assert!(seen > 0 && read == seen, "{seen} dumps, {read} read");
    }

    fn shaders(p: This) -> Vec<(&'static str, Vec<u8>)> {
        pipeline(p)
            .shaders
            .iter()
            .map(|s| (s.stage, s.container.clone()))
            .collect()
    }

    /// A compute pipeline's serialized parts, made up: an 8x4x2 group of
    /// wave32 lanes, two code dwords, no resources (the metadata's records
    /// end at once with the hash record).
    fn compute_parts() -> [Vec<u8>; 4] {
        let mut packet = vec![0u8; 0x1c];
        for (i, n) in [8u16, 4, 2].into_iter().enumerate() {
            packet[0x0c + 2 * i..0x0e + 2 * i].copy_from_slice(&n.to_le_bytes());
        }
        packet[0x12..0x14].copy_from_slice(&(1u16 << 4).to_le_bytes());
        packet[0x14..0x18].copy_from_slice(&3u32.to_le_bytes());
        packet[0x18..0x1c].copy_from_slice(&0x90u32.to_le_bytes());
        let metadata = vec![7u8; 20];
        let code = [0xbf81_0000u32, 0xbf81_0000]
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect::<Vec<u8>>();
        let mut code_metadata = vec![0u8; 0x18 + 32];
        code_metadata[0..4].copy_from_slice(&0x403u32.to_le_bytes());
        code_metadata[4..8].copy_from_slice(&((0x18 + 32 - 0x14) as u32).to_le_bytes());
        code_metadata[8..12].copy_from_slice(&2u32.to_le_bytes());
        code_metadata[0x18] = 0x43;
        [packet, metadata, code, code_metadata]
    }

    /// The parts come back as the compiler's own containers carry them: the
    /// translator's reader finds the same program in them.
    #[test]
    fn serialized_compute_parts_read_as_a_shader_container() {
        let parts = compute_parts();
        let container = fspx_container_parts([&parts[0], &parts[1], &parts[2], &parts[3]]);
        let c = darner_shader::Container::parse(&container).unwrap();
        assert_eq!(c.parts.len(), 1);
        let accc = c.part(darner_shader::FourCC::ACCC).unwrap();
        let programs = darner_shader::native_programs(accc.data).unwrap();
        assert_eq!(programs.len(), 1);
        let p = &programs[0];
        assert!(!p.wave64);
        assert_eq!(p.vgprs, 32);
        assert_eq!(p.code, parts[2]);
        match &p.io {
            darner_shader::native::StageIo::Cs(cs) => {
                assert_eq!(cs.threads, [8, 4, 2]);
                assert_eq!(cs.rsrc2, 0x90);
            }
            other => panic!("not a compute program: {other:?}"),
        }
    }

    /// `DeserializeComputePipelineStateX` makes a pipeline of that container;
    /// one with a part missing or a program that does not read fails with
    /// `out` null.
    #[test]
    fn serialized_compute_pipelines_load() {
        let parts = compute_parts();
        let stage = |code: &[u8], meta: &[u8]| DeserializedStage {
            code: code.as_ptr(),
            code_size: code.len(),
            metadata: meta.as_ptr(),
            metadata_size: meta.len(),
        };
        let desc = |cs| DeserializeCompute {
            root: std::ptr::null(),
            packet: parts[0].as_ptr(),
            packet_size: parts[0].len(),
            metadata: parts[1].as_ptr(),
            metadata_size: parts[1].len(),
            cs,
        };
        let mut p = std::ptr::dangling();
        let whole = desc(stage(&parts[2], &parts[3]));
        assert_eq!(
            load_compute(&whole, &PIPELINE_IIDS[0], &mut p),
            S_OK
        );
        let expected = fspx_container_parts([&parts[0], &parts[1], &parts[2], &parts[3]]);
        assert_eq!(shaders(p), [("compute", expected)]);
        assert_eq!(slot::<extern "system" fn(This) -> u32>(p, 0x10)(p), 0);

        let mut q = std::ptr::dangling();
        let no_code = desc(stage(&[], &parts[3]));
        assert_eq!(
            load_compute(&no_code, &PIPELINE_IIDS[0], &mut q),
            E_INVALIDARG
        );
        assert!(q.is_null());
        // The code's size disagrees with its metadata.
        let short = desc(stage(&parts[2][..4], &parts[3]));
        let mut r = std::ptr::dangling();
        assert_eq!(
            load_compute(&short, &PIPELINE_IIDS[0], &mut r),
            E_INVALIDARG
        );
        assert!(r.is_null());
    }

    /// Every `FSPX` blob in the title's FidelityFX upscaler, taken apart
    /// into the parts a deserialize description holds and put back with
    /// [`fspx_container`], reads as the same program as the blob itself.
    /// `DARNER_FFX_DLL` names the DLL (`amd_fidelityfx_upscaler_xbox.dll`).
    #[test]
    #[ignore = "needs the title's FidelityFX upscaler: set DARNER_FFX_DLL"]
    fn the_upscalers_serialized_pipelines_read_back() {
        let path = std::env::var_os("DARNER_FFX_DLL").expect("DARNER_FFX_DLL");
        let image = std::fs::read(path).unwrap();
        let le32 =
            |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize;
        let mut checked = 0;
        let mut at = 0;
        while let Some(found) = image[at..].windows(4).position(|w| w == b"FSPX") {
            let start = at + found;
            at = start + 4;
            let Some(blob) = image.get(start..start + le32(&image, start + 12)) else {
                continue;
            };
            let part = |kind: usize| {
                (0..le32(blob, 8))
                    .map(|i| 16 + 16 * i)
                    .find(|&e| le32(blob, e) == kind)
                    .map(|e| {
                        let (offset, size) = (le32(blob, e + 4), le32(blob, e + 8));
                        &blob[offset..offset + size]
                    })
            };
            let (Some(packet), Some(metadata), Some(code), Some(meta)) =
                (part(0), part(1), part(6), part(7))
            else {
                continue;
            };
            let original = darner_shader::native::fspx_program(blob).unwrap();
            let container = fspx_container_parts([packet, metadata, code, meta]);
            let back = darner_shader::native::fspx_program(&container[0x2c..]).unwrap();
            assert_eq!(
                format!("{back:?}"),
                format!("{original:?}"),
                "blob at {start:#x}"
            );
            checked += 1;
        }
        assert!(checked > 0, "no FSPX blob found");
        println!("{checked} serialized pipelines read back");
    }

    #[test]
    fn pipelines_keep_their_shaders() {
        let (vs, ps) = ([1u8, 2, 3], [4u8; 5]);
        let none = || Bytecode {
            code: std::ptr::null(),
            size: 0,
        };
        let desc = GraphicsHead {
            root: std::ptr::null(),
            stages: [
                Bytecode {
                    code: vs.as_ptr(),
                    size: vs.len(),
                },
                Bytecode {
                    code: ps.as_ptr(),
                    size: ps.len(),
                },
                none(),
                none(),
                none(),
            ],
        };
        let mut p = std::ptr::null();
        assert_eq!(
            create_graphics(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p),
            S_OK
        );
        assert_eq!(
            shaders(p),
            [("vertex", vs.to_vec()), ("pixel", ps.to_vec())]
        );
        // A second pipeline with the same pixel shader shares its container.
        let mut q = std::ptr::null();
        create_graphics(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut q);
        assert!(Arc::ptr_eq(
            &pipeline(p).shaders[1],
            &pipeline(q).shaders[1]
        ));
        assert_eq!(slot::<extern "system" fn(This) -> u32>(p, 0x10)(p), 0);
    }

    /// The stream layout the title builds (title+0x86f090): root
    /// signature, five shader slots (the first a mesh shader), blend, sample
    /// mask, rasterizer, depth-stencil 1, sample description, input layout,
    /// topology, render target and depth formats: 0x2b0 bytes.
    #[test]
    fn streams_yield_their_shaders() {
        let (ms, ps) = ([9u8; 7], [4u8; 5]);
        let mut stream = vec![0u8; 0x2b0];
        let mut put = |at: usize, v: u64| stream[at..at + 8].copy_from_slice(&v.to_le_bytes());
        for (at, kind) in [
            (0x10, 24),
            (0x28, 2),
            (0x40, 3),
            (0x58, 4),
            (0x70, 5),
            (0x88, 8),
            (0x1d8, 9),
            (0x1e0, 10),
            (0x210, 21),
            (0x250, 17),
            (0x260, 12),
            (0x278, 14),
            (0x280, 15),
            (0x2a8, 16),
        ] {
            put(at, kind);
        }
        put(0x18, ms.as_ptr() as u64);
        put(0x20, ms.len() as u64);
        put(0x30, ps.as_ptr() as u64);
        put(0x38, ps.len() as u64);
        // Topology type 3 (triangles), one render target of format 28.
        put(0x278, 14 | 3 << 32);
        put(0x280, 15 | 28 << 32);
        put(0x2a0, 1 << 32);
        let desc = StreamDesc {
            size: stream.len(),
            stream: stream.as_ptr(),
        };
        let mut p = std::ptr::null();
        let hr = create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p);
        assert_eq!(hr, S_OK);
        assert_eq!(shaders(p), [("mesh", ms.to_vec()), ("pixel", ps.to_vec())]);
        #[cfg(windows)]
        {
            let g = pipeline(p).host.graphics.as_deref().unwrap();
            assert_eq!(g.topology.0, 3);
            assert_eq!(
                (g.targets.NumRenderTargets, g.targets.RTFormats[0].0),
                (1, 28)
            );
        }
    }
}

/// From the port source, commit bd86052.
#[cfg(test)]
mod stream_tests {
    use super::{subobject_data_size, subobject_end};

    #[test]
    fn stream_subobject_bounds_allow_only_missing_final_padding() {
        // Blend (336 padded, 332 read) and sample description (16 padded,
        // 12 read) may omit their final 4-byte alignment tail.
        assert_eq!(subobject_data_size(8, 336), 332);
        assert_eq!(subobject_data_size(17, 16), 12);
        assert_eq!(subobject_end(0, 336, 332, 336), Some(336));
        assert_eq!(subobject_end(0, 336, 332, 332), Some(332));
        assert_eq!(subobject_end(0, 16, 12, 12), Some(12));

        // Rasterizer's 48 bytes are its 4-byte type plus 44-byte data, not
        // trailing padding; other subobjects have no optional tail either.
        assert_eq!(subobject_data_size(10, 48), 48);
        assert_eq!(subobject_data_size(9, 8), 8);
        assert_eq!(subobject_end(0, 48, 48, 48), Some(48));
        assert_eq!(subobject_end(0, 8, 8, 8), Some(8));
        assert_eq!(subobject_end(8, 8, 8, 16), Some(16));

        // Partial padding is not enough to start another subobject.
        assert_eq!(subobject_end(0, 336, 332, 333), None);
        assert_eq!(subobject_end(0, 336, 332, 335), None);
        assert_eq!(subobject_end(0, 336, 332, 331), None);
        assert_eq!(subobject_end(0, 16, 12, 13), None);
        assert_eq!(subobject_end(0, 16, 12, 15), None);

        // Checked arithmetic still rejects wrapped offsets and ends.
        assert_eq!(subobject_end(usize::MAX, 8, 4, usize::MAX), None);
        assert_eq!(subobject_end(usize::MAX - 3, 8, 4, usize::MAX), None);
    }

    /// The sizes read above are those of the D3D12 types.
    #[cfg(windows)]
    #[test]
    fn stream_subobject_data_sizes_match_the_types() {
        use windows::Win32::Graphics::{Direct3D12::D3D12_BLEND_DESC, Dxgi::Common::DXGI_SAMPLE_DESC};
        assert_eq!(subobject_data_size(8, 336), 4 + std::mem::size_of::<D3D12_BLEND_DESC>());
        assert_eq!(subobject_data_size(17, 16), 4 + std::mem::size_of::<DXGI_SAMPLE_DESC>());
    }
}

#[cfg(test)]
mod safety_tests {
    use super::*;
    use crate::object::{S_OK, slot};

    struct PipelineGuard(This);
    impl PipelineGuard {
        fn release_now(&mut self) -> u32 {
            let ptr = std::mem::replace(&mut self.0, std::ptr::null());
            if ptr.is_null() {
                0
            } else {
                slot::<extern "system" fn(This) -> u32>(ptr, 0x10)(ptr)
            }
        }
    }
    impl Drop for PipelineGuard {
        fn drop(&mut self) {
            let _ = self.release_now();
        }
    }

    fn shaders(p: This) -> Vec<(&'static str, Vec<u8>)> {
        pipeline(p)
            .shaders
            .iter()
            .map(|s| (s.stage, s.container.clone()))
            .collect()
    }

    #[test]
    fn unaligned_stream_yields_its_shaders() {
        let vs = [1u8, 2, 3, 4];
        let mut backing = [0u64; 5];
        // SAFETY: `backing` is 40 contiguous bytes; slicing at +1 leaves 39
        // bytes and guarantees non-8-byte alignment.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(backing.as_mut_ptr().cast::<u8>(), size_of_val(&backing))
        };
        let stream = &mut bytes[1..25];
        assert_ne!(stream.as_ptr() as usize % 8, 0);
        stream[0..4].copy_from_slice(&1u32.to_le_bytes());
        stream[8..16].copy_from_slice(&(vs.as_ptr() as usize).to_le_bytes());
        stream[16..24].copy_from_slice(&vs.len().to_le_bytes());

        let desc = StreamDesc {
            size: stream.len(),
            stream: stream.as_ptr(),
        };
        let mut raw = std::ptr::null();
        assert_eq!(
            create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut raw),
            S_OK
        );
        let mut p = PipelineGuard(raw);
        assert_eq!(shaders(p.0), [("vertex", vs.to_vec())]);
        assert_eq!(p.release_now(), 0);
    }

    #[test]
    fn truncated_shader_subobject_does_not_read_past_stream() {
        let mut stream = [0u8; 16];
        stream[0..4].copy_from_slice(&1u32.to_le_bytes());
        let desc = StreamDesc {
            size: stream.len(),
            stream: stream.as_ptr(),
        };
        let mut raw = std::ptr::null();
        assert_eq!(
            create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut raw),
            S_OK
        );
        let mut p = PipelineGuard(raw);
        assert!(shaders(p.0).is_empty());
        assert_eq!(p.release_now(), 0);
    }
}
