//! Translated shaders kept on disk (decision 0003): under the configured
//! cache folder, keyed by the container's content and by the translator
//! (the BLAKE3 of its sources) and its settings, so a changed translator
//! never serves an old translation (the port source: the host's wave mode, the end of
//! the title's view slots and the crate's own `darner_shader::SWITCHES`
//! are in that key too, and a program whose translation differs in a
//! diagnostics build is kept apart). Entries go through
//! `darner-pipeline`'s content-addressed cache, which writes them
//! atomically; an entry that does not read back is translated again.
//!
//! The entry is our own encoding of [`HostShader`]: a field added to it
//! must be added to `encode` and `decode` too, and [`FORMAT`] raised.

use std::path::PathBuf;
use std::sync::{Condvar, Mutex, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering};

use darner_pipeline::{Cache, CacheKey, Converter};
use darner_shader::emit::{HostShader, StaticSampler, UserData};
use darner_shader::resource::RootIndexedView;
use darner_shader::{HwStage, RootType};

/// The form of an entry. This file is not part of the translator's
/// fingerprint (`build.rs`), so a change to `encode` or `decode` that old
/// entries do not read back right must raise it.
/// 2: the port source's records (half views, half accesses, LDS meetings, constant
/// reads, slot views) after the indexed views, before the ray queries; and,
/// apart from that, the ray queries' record holding every traversal loop's refusal.
/// 3: the record of table reads (`DARNER_TABLE_BUFFERS=shader`) after the rest.
/// 4: both of the above in one layout (the port source's records, then the ray
/// queries', the tables' constant buffers' and the table reads').
pub(crate) const FORMAT: u32 = 4;

static CACHE: OnceLock<Cache> = OnceLock::new();
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
/// Translations that were not kept: the cache write failed, or there is no cache.
static UNSTORED: AtomicU64 = AtomicU64::new(0);
/// The prune thread of `use_shader_cache`, for [`wait_for_prune`].
static PRUNE: OnceLock<Mutex<Option<std::thread::JoinHandle<()>>>> = OnceLock::new();

/// Keeps translated shaders in `dir` from now on.
/// `DARNER_SHADER_CACHE_DAYS=n`: entries not used for `n` days are removed,
/// on a thread of their own (a folder kept every translation each translator
/// change made: 77,082 entries, 2.7 GB).
pub fn use_shader_cache(dir: PathBuf) {
    #[cfg(windows)]
    crate::pipeline::samplers::use_folder(dir.with_file_name("pipelines"));
    match Cache::open(dir) {
        Ok(cache) => {
            let days = std::env::var("DARNER_SHADER_CACHE_DAYS").ok().and_then(|v| v.parse::<u64>().ok());
            if let Some(days) = days.filter(|&d| d > 0) {
                let cache = cache.clone();
                let max_age = std::time::Duration::from_secs(days * 24 * 60 * 60);
                let handle = std::thread::Builder::new()
                    .name("shader cache prune".into())
                    .spawn(move || {
                        cache.prune(max_age);
                    })
                    .ok();
                let _ = PRUNE.set(Mutex::new(handle));
            }
            let _ = CACHE.set(cache);
        }
        Err(e) => tracing::warn!(error = %e, "no shader cache"),
    }
}

/// Waits for the prune `use_shader_cache` started (`DARNER_SHADER_CACHE_DAYS`), if any, so
/// that [`cache_generation`] is read after it. `DARNER_PRECOMPILE_SKIP_DONE` does.
pub fn wait_for_prune() {
    let handle = PRUNE.get().and_then(|h| h.lock().unwrap_or_else(|e| e.into_inner()).take());
    if let Some(handle) = handle {
        let _ = handle.join();
    }
}

/// Which generation of entries the cache folder holds: it changes whenever a prune removed
/// some ([`Cache::pruned_at`]). `None` without a cache. A list that vouches for stored
/// entries must be made and read under one generation.
pub fn cache_generation() -> Option<String> {
    CACHE.get().map(Cache::pruned_at)
}

/// How many translations since the start were not kept in the cache (the write failed, or
/// there is no cache): the caller stored nothing for them.
pub fn unstored() -> u64 {
    UNSTORED.load(Ordering::Relaxed)
}

/// What this build translates shaders with: the hash of the translator's
/// sources and the entry form. A cache made under another one holds nothing
/// this build reads (every key differs), so play mode clears it at the start.
pub fn translator_id() -> String {
    format!("{} {FORMAT}", env!("DARNER_TRANSLATOR"))
}

/// The key every stored translation of this run is made under, before its
/// container: the translator, the switches that pick the form of a translation
/// and what the host told it (`build`), as hex. `darner shaders` stamps the
/// files it finished with it (`DARNER_PRECOMPILE_SKIP_DONE`), so a stamp from
/// other switches, another translator or another GPU never counts.
pub fn build_key() -> String {
    // (The host's view limit is part of it: probed once the host is up.)
    let _ = crate::host::host();
    blake3::Hash::from_bytes(build()).to_hex().to_string()
}

/// Shaders found in the cache and translated since the start.
pub(crate) fn counts() -> (u64, u64) {
    (HITS.load(Ordering::Relaxed), MISSES.load(Ordering::Relaxed))
}

/// The switches that pick the form of a translation, by name and value in its
/// key. Without them there, a run with `DARNER_WAVE_WIDE=0` was served the
/// translations an earlier run of the same executable had cached with the
/// switch unset. Runs with `DARNER_LOOPS_WAVE=0`, `DARNER_LDS_FIRST_INIT=0`
/// (the water light's tests, #739), `DARNER_LDS_INIT_HOIST=0`,
/// `DARNER_HDR_CLAMP=0`, `DARNER_SAMPLED_MARKS=1` or `DARNER_DEFRAG=0` still
/// were. The other switches the translator reads are in the key another way or
/// change no translation: the tests check each of them.
const KEYED: [&str; 71] = [
    "DARNER_QUAD_HELPERS",
    "DARNER_EXACT64",
    "DARNER_HWRT_MIN_T",
    "DARNER_VIEW_START_REMAINDER",
    "DARNER_VIEW_START_FAST",
    "DARNER_WAVE_WIDE",
    "DARNER_WATER_VOLUME_PORTALS",
    "DARNER_WAVE_DEEP_SKIPS",
    "DARNER_WAVE_OWN_BITS",
    "DARNER_WAVE_LOCAL",
    "DARNER_LDS_WRITE_ONLY_OK",
    "DARNER_LDS_LAST_RESORT",
    "DARNER_LDS_ISOLATED_ADD",
    "DARNER_WAVE_WIDE_FALLBACK",
    "DARNER_WAVE_WIDE_FALLBACK_SKIP",
    "DARNER_F16_NEAREST",
    "DARNER_FILTER_3D",
    "DARNER_HELPER_OWN",
    "DARNER_FIRSTLANE_OWN",
    "DARNER_FIRST_HALF",
    "DARNER_STRICT_JOINS",
    "DARNER_UNIFORM_LOADS",
    "DARNER_MESH_OUTPUT_STRICT",
    "DARNER_BVH_FENCES",
    "DARNER_BVH_BOUNDS",
    "DARNER_BVH_MISS",
    "DARNER_SHADOW_RAYS_LIT",
    "DARNER_NAN_SCRUB",
    "DARNER_MEMORY_NEAR",
    "DARNER_MESH_LINK",
    "DARNER_QUAD_DIVERGENT",
    "DARNER_THREAD_TICKET",
    "DARNER_LDS_LOOP_ATOMICS",
    "DARNER_LDS_BOUNDS",
    "DARNER_LDS_BOUNDS_EXEMPT",
    "DARNER_LDS_MESH_FREE",
    "DARNER_RAW_HIGH",
    "DARNER_LOOPS_WAVE",
    "DARNER_LDS_FIRST_INIT",
    "DARNER_LDS_INIT_HOIST",
    "DARNER_HDR_CLAMP",
    "DARNER_SAMPLED_MARKS",
    "DARNER_DEFRAG",
    "DARNER_SAFE_SINGLE_WAVE",
    "DARNER_CODE_TABLE_AFTER",
    "DARNER_WAVE_FOLDED",
    "DARNER_WAVE_FOLDED_ONLY",
    "DARNER_WAVE_FOLDED_SKIP",
    "DARNER_WAVE_FOLDED_FIRST",
    "DARNER_WAVE_PAIR",
    "DARNER_WAVE_PAIR_NOT",
    "DARNER_MINMAX_NONZERO",
    "DARNER_MED3_CLAMP",
    "DARNER_VMEM_ALIGN4",
    "DARNER_LEGACY_MUL_FORMS",
    "DARNER_GUARD_LIVENESS",
    "DARNER_LDS_BATCH",
    "DARNER_PAIR_FIRST",
    "DARNER_LEGACY_FINITE",
    "DARNER_LEGACY_MIN",
    "DARNER_MOVREL_WATERFALL",
    "DARNER_LICM_CBUF",
    "DARNER_MESH_COUNTS",
    "DARNER_FAR_EARLY_OUTS",
    // (hit-triangle vertices read from the host's pool of positions)
    "DARNER_HW_RT_POSITIONS",
    // (integer textures loaded as integers, `lower/int_image.rs`)
    "DARNER_INT_IMAGE_LOAD",
    // (the classifiers' typed accesses unsigned, `lower/uint_view.rs`)
    "DARNER_UINT_CLASSIFIERS",
    // (AMD lowering, ported from the port source: by value here; their default follows the card's
    // maker, which `host_settings` carries)
    "DARNER_LOOP_EXIT",
    "DARNER_JOIN_EDGES",
    // (a folded program whose walks are refused in the wave-wide branches instead)
    "DARNER_HW_RT_FORM",
    // (a lifted query callback's first-lane reads the lane's own, `hw_rt_own_lane`; off unless 1)
    "DARNER_HW_RT_OWN_LANE",
];

/// What identifies a translation beside its container: the translator
/// (the BLAKE3 of its sources, `build.rs`), the settings it runs with, and
/// what it was told of the host. Not our executable: a rebuild of anything
/// else used to translate every shader again.
fn build() -> [u8; 32] {
    // The view heap's null slot differs by host GPU: a translation cached
    // without the clamp must not be served (`host_settings` below).
    crate::descriptor::host::probe_view_limit();
    static FIXED: OnceLock<Vec<u8>> = OnceLock::new();
    let fixed = FIXED.get_or_init(|| {
        let limit = darner_shader::emit::loop_limit();
        if limit != darner_shader::emit::DEFAULT_LOOP_LIMIT {
            tracing::warn!(
                limit,
                "DARNER_SHADER_LOOP_LIMIT: translated loops stop sooner"
            );
        }
        let mut bytes = env!("DARNER_TRANSLATOR").as_bytes().to_vec();
        bytes.extend_from_slice(&FORMAT.to_le_bytes());
        bytes.extend_from_slice(&limit.to_le_bytes());
        // Which group barriers wait is part of the translation too.
        bytes.push(darner_shader::emit::group_sync());
        // So are the switches that pick the form of a translation ([`KEYED`]).
        for name in KEYED {
            bytes.extend_from_slice(name.as_bytes());
            append_setting_value(&mut bytes, std::env::var_os(name).as_deref());
        }
        // `DARNER_BVH_MISS` is in that list by its value, but whether rays
        // miss every node is that and the title's builder being off
        // (`darner_shader::emit::bvh_miss`). `darner play` sets the switch
        // always and the menu's RAY TRACING sets the builder: under one key
        // a run with the builder was served the translations of the runs
        // without it, and a run without it those of a run with. Keyed only
        // where the switch is set: the caches of runs without it are what
        // they were. With `DARNER_HW_RT=1` the fallback misses whatever the
        // switch says (`darner_shader::emit::bvh_miss`): keyed then too, so a
        // run with `DARNER_BVH_MISS=0` or unset is not served the walks of
        // the builds before (the switch's value alone said "walk").
        if std::env::var_os("DARNER_BVH_MISS").is_some_and(|v| v == "1") || darner_shader::emit::hw_rt() {
            bytes.extend_from_slice(if darner_shader::emit::bvh_miss() { b"rays miss every node\0".as_slice() } else { b"rays walk: the builder runs\0" });
        }
        // So is whether pixel programs keep the console's early depth test
        // (`DARNER_EARLY_DEPTH=1`): only while it is on, so that the
        // translations cached without it are still served without it.
        if darner_shader::emit::early_depth() {
            tracing::info!(
                "DARNER_EARLY_DEPTH=1: pixel programs whose console code tests depth before them get the host's early depth-stencil test"
            );
            bytes.extend_from_slice(b"DARNER_EARLY_DEPTH=1");
            bytes.push(0);
        }
        // And hit-triangle positions read from the pool when they are on by
        // default (`DARNER_HW_RT_POSITIONS` unset with the in-place host side,
        // `darner_shader::emit::hw_rt_positions`): only then, so that the
        // keys of runs that set the switch (in [`KEYED`] by its value) or run
        // the legacy side are what they were.
        if std::env::var_os("DARNER_HW_RT_POSITIONS").is_none() && darner_shader::emit::hw_rt_positions() {
            bytes.extend_from_slice(b"DARNER_HW_RT_POSITIONS on by default");
            bytes.push(0);
        }
        // And the NaN scrub (`DARNER_NAN_SCRUB=1`), only while it is on, as above.
        if std::env::var_os("DARNER_NAN_SCRUB").is_some_and(|v| v == "1") {
            bytes.extend_from_slice(b"DARNER_NAN_SCRUB=1");
            bytes.push(0);
        }
        // And sampled-slot marks (`DARNER_SAMPLED_MARKS=1`): shaders translated
        // with root UAV `u251` (`SLOT_SAMPLED`) must never be served when the
        // switch is off, or `draw` leaves the root UAV unbound and the GPU faults.
        if darner_shader::emit::sampled_marks_on() {
            bytes.extend_from_slice(b"DARNER_SAMPLED_MARKS=1");
            bytes.push(0);
        }
        // And table buffers (`DARNER_TABLE_BUFFERS=shader` and its roll-out values, one
        // translation for all): only while on, as above. A translation made without them
        // must never be served with them on: the bind then makes no host view for the
        // entries it takes such a shader to resolve.
        if crate::table_buffers::rows::shader() {
            bytes.extend_from_slice(b"DARNER_TABLE_BUFFERS=shader\0");
        }
        // (Programs with loop limits of their own are keyed apart, `host_shader`.)
        let named = darner_shader::emit::program_loop_limits();
        if !named.is_empty() {
            tracing::warn!(programs = ?named, "DARNER_SHADER_LOOP_LIMIT_OF: these programs' loops stop sooner");
        }
        // And which clean-up passes ran over the translated code.
        bytes.extend_from_slice(&darner_shader::emit::shader_opt().to_le_bytes());
        // Ray-tracing node tests answering no hit (`DARNER_BVH_NO_HIT=1`,
        // opt-in; off by default and never active with `DARNER_BVH_BUILDER=1`).
        // Keyed only when active so default full-traversal caches stay valid.
        if darner_shader::emit::bvh_no_hit() {
            bytes.extend_from_slice(b"DARNER_BVH_NO_HIT=1\0");
        }
        // Renderer port 5 (`DARNER_PORT_CBV=1`): constant buffers read as raw
        // bytes. Only when on, so the translations cached without it keep
        // their key.
        if darner_shader::emit::constants_raw() {
            bytes.extend_from_slice(b"DARNER_PORT_CBV=1");
        }
        // Tables' constant buffers read as root SRVs (`DARNER_TABLE_CBV_ROOT=1`):
        // only when on, as above.
        if darner_shader::emit::table_cbv_root() {
            bytes.extend_from_slice(b"DARNER_TABLE_CBV_ROOT=1\0");
        }
        // Hardware ray tracing (`DARNER_HW_RT=1`): traversal loops lifted to
        // `RayQuery`. Only when on, as above.
        if darner_shader::emit::hw_rt() {
            bytes.extend_from_slice(b"DARNER_HW_RT=1\0");
            // `DARNER_HW_RT_LIFT=0` (diagnostic): no loop lifted. Only when
            // set, so the lifted translations keep their key.
            if !darner_shader::emit::hw_rt_lift() {
                bytes.extend_from_slice(b"DARNER_HW_RT_LIFT=0\0");
            }
            // `DARNER_HW_RT_CAP=1`: lifted queries carry the walk's pass cap.
            // Only when on, so the translations without it keep their key.
            if darner_shader::emit::hw_rt_cap() {
                bytes.extend_from_slice(b"DARNER_HW_RT_CAP=1\0");
            }
        }
        // (ported) The switches the translator crate lists itself
        // (`darner_shader::SWITCHES`) that are not in [`KEYED`]: only when
        // set, so the translations cached without them keep their key.
        for name in darner_shader::SWITCHES.iter().copied().filter(|n| !KEYED.contains(n)) {
            if let Some(value) = std::env::var_os(name) {
                bytes.extend_from_slice(name.as_bytes());
                append_setting_value(&mut bytes, Some(value.as_os_str()));
            }
        }
        bytes
    });
    let mut hash = blake3::Hasher::new();
    hash.update(fixed);
    if let Some(knee) = darner_shader::emit::particle_knee() {
        hash.update(b"DARNER_PARTICLE_KNEE");
        hash.update(&knee.to_bits().to_le_bytes());
    }
    for value in darner_shader::emit::host_settings() {
        hash.update(&value.to_le_bytes());
    }
    // (ported) The null slot that ends the title's slots in the view heap (it
    // follows from the host's own regions, `descriptor/host.rs`) and whether
    // the host runs waves of 32: a translation made for another must not be served.
    hash.update(&darner_shader::emit::view_title_limit().to_le_bytes());
    hash.update(&[u8::from(darner_shader::emit::host_uses_wave32())]);
    // (the port source, `DARNER_PORTED_SHADERS=1`) What the host told the translator of its ray queries
    // (`crate::rt::tell_translator`): which walks it lifts follows from it. Only when told,
    // so the keys without the switch stay what they were.
    #[cfg(windows)]
    if let told @ 1.. = crate::rt::told() {
        hash.update(b"ported host ray queries");
        hash.update(&[told]);
    }
    *hash.finalize().as_bytes()
}

/// Unset can select a built-in policy while an explicitly empty value opts out.
/// Encode presence separately. Environment values cannot contain a NUL.
fn append_setting_value(bytes: &mut Vec<u8>, value: Option<&std::ffi::OsStr>) {
    bytes.push(b'=');
    bytes.push(u8::from(value.is_some()));
    if let Some(value) = value {
        bytes.extend_from_slice(value.as_encoded_bytes());
    }
    bytes.push(0);
}

/// What tells one set of translations from another ([`build`]).
pub(crate) fn translation() -> [u8; 32] {
    build()
}

/// Pre-populates the in-memory `FastHashMap` index of cached shader entries
/// on disk so `precompile` skips already-translated entries in `O(1)`.
pub fn warm_index() -> usize {
    CACHE.get().map_or(0, Cache::load_index)
}

struct PlainKey;

impl Converter for PlainKey {
    fn id(&self) -> &'static str {
        "shader.dxil"
    }
    fn version(&self) -> u32 {
        1
    }
    fn convert(&self, _: &[u8]) -> anyhow::Result<Vec<u8>> {
        unreachable!("key-only converter")
    }
}

fn plain_cache_key(container: &[u8]) -> CacheKey {
    let strips = darner_shader::emit::postfx_strips_for(container, postfx_asked());
    let mut key = postfx_key(variant_key(build(), None, false), strips);
    if darner_shader::emit::differs_by_diagnostics(container) {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&key);
        hasher.update(b"diagnostics build");
        key = *hasher.finalize().as_bytes();
    }
    if let Some(limit) = darner_shader::emit::program_loop_limit(container) {
        let mut named = blake3::Hasher::new();
        named.update(&key);
        named.update(b"DARNER_SHADER_LOOP_LIMIT_OF=");
        named.update(&limit.to_le_bytes());
        key = *named.finalize().as_bytes();
    }
    CacheKey::from_parts(&PlainKey, &[&key, container])
}

/// Puts the translation of `container` into the cache before any title asks
/// for it (`darner shaders`): whether it was there already, or why it does
/// not translate. The host is opened first, as a run does: what the card
/// can do decides the form of some programs.
pub fn precompile(container: &[u8]) -> Result<bool, String> {
    let _ = crate::host::host();
    if let Some(cache) = CACHE.get()
        && cache.index_loaded()
        && cache.contains(&plain_cache_key(container))
    {
        HITS.fetch_add(1, Ordering::Relaxed);
        return Ok(true);
    }
    let misses = MISSES.load(Ordering::Relaxed);
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| host_shader(container))) {
        Ok(res) => res?,
        Err(_) => return Err("shader translator panicked".into()),
    };
    // (Counts other threads' misses too: the caller only adds them up.)
    Ok(MISSES.load(Ordering::Relaxed) == misses)
}

/// Translations the pipeline workers run at once, when
/// `DARNER_TRANSLATE_JOBS` is set: `n`, or `auto` for the host's
/// processors less the title's (an Xbox Series title has 7 cores, 14
/// threads), at least one. Unset, the workers translate as many as they
/// are. The title's own threads never wait here: a draw that asks for a
/// shader first translates it at once.
const TITLE_THREADS: usize = 14;

struct Turns {
    limit: usize,
    busy: Mutex<usize>,
    free: Condvar,
}

struct Turn<'a>(&'a Turns);

impl Turns {
    fn new(limit: usize) -> Self {
        Self { limit: limit.max(1), busy: Mutex::new(0), free: Condvar::new() }
    }

    fn take(&self) -> Turn<'_> {
        let mut busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        while *busy >= self.limit {
            busy = self.free.wait(busy).unwrap_or_else(|e| e.into_inner());
        }
        *busy += 1;
        Turn(self)
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        *self.0.busy.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        self.0.free.notify_one();
    }
}

/// A turn to translate when this is a pipeline worker (`pipeline::make`)
/// and `DARNER_TRANSLATE_JOBS` asks for a limit.
fn worker_turn() -> Option<Turn<'static>> {
    static TURNS: OnceLock<Option<Turns>> = OnceLock::new();
    if !std::thread::current().name().is_some_and(|n| n.starts_with("darner-pipelines-")) {
        return None;
    }
    let turns = TURNS.get_or_init(|| {
        let asked = std::env::var("DARNER_TRANSLATE_JOBS").ok()?;
        let processors = std::thread::available_parallelism().map_or(2, |n| n.get());
        let limit = match asked.trim() {
            "auto" => processors.saturating_sub(TITLE_THREADS),
            n => n.parse().ok()?,
        };
        tracing::info!(limit = limit.max(1), "translations at once on the pipeline workers");
        Some(Turns::new(limit))
    });
    turns.as_ref().map(Turns::take)
}

/// The translation of a console shader container, from the cache when
/// there is one.
pub(crate) fn host_shader(container: &[u8]) -> Result<HostShader, String> {
    shader_variant(container, None)
}

pub(crate) enum MeshLink<'a> {
    Pixel { masked: bool },
    Mesh(Option<&'a [u8]>),
}

pub(crate) fn linked_shader(container: &[u8], link: MeshLink<'_>) -> Result<HostShader, String> {
    shader_variant(container, Some(link))
}

/// The translation of a pixel shader container for draws under the
/// console's sample mask (`darner_shader::emit::with_pixel_mask`), cached
/// apart from its plain one.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn host_shader_masked(container: &[u8]) -> Result<HostShader, String> {
    shader_variant_as(container, None, true, false)
}

/// The conservative translation (`darner_shader::emit::translate_conservative`), for the
/// retry after the host refused a compute program's pipeline (`pipeline::host`): an entry of
/// its own ([`conservative_key`]), as in the port source, 2026-12-06e (`host_shader_conservative`).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn host_shader_conservative(container: &[u8]) -> Result<HostShader, String> {
    shader_variant_as(container, None, false, true)
}

/// (ported) The quad mask variant of a pixel program's translation
/// (`darner_shader::emit::translate_quad_masked`), from the cache when there
/// is one: an entry of its own, beside the program's translation.
#[allow(dead_code)]
pub(crate) fn host_shader_quad_masked(container: &[u8]) -> Result<HostShader, String> {
    shader_variant_with(container, None, false, true, false)
}

fn shader_variant(container: &[u8], link: Option<MeshLink<'_>>) -> Result<HostShader, String> {
    shader_variant_as(container, link, false, false)
}

/// The key of the conservative translation: apart from the plain one, which stays as it was,
/// and with whether the host's waves are all of one size, which decides what it leaves out
/// (`darner_shader::emit::pin_droppable`; the port source has those two bits in every key, here they
/// are in this variant's alone, so no other shader's key changes).
fn conservative_key(key: [u8; 32], conservative: bool) -> [u8; 32] {
    if !conservative {
        return key;
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(&key);
    hasher.update(b"conservative: no wave-size pin");
    hasher.update(&[
        u8::from(darner_shader::emit::pin_droppable(32)),
        u8::from(darner_shader::emit::pin_droppable(64)),
    ]);
    *hasher.finalize().as_bytes()
}

fn variant_masked(link: Option<&MeshLink<'_>>, masked: bool) -> bool {
    masked || matches!(link, Some(MeshLink::Pixel { masked: true }))
}

fn variant_key(
    base: [u8; 32],
    link: Option<&MeshLink<'_>>,
    masked: bool,
) -> [u8; 32] {
    let masked = variant_masked(link, masked);
    let mut key = base;
    if let Some(link) = link {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&key);
        match link {
            MeshLink::Pixel { .. } => {
                hasher.update(b"linked pixel");
            }
            MeshLink::Mesh(pixel) => {
                hasher.update(b"linked mesh");
                if let Some(pixel) = pixel {
                    hasher.update(pixel);
                }
            }
        }
        key = *hasher.finalize().as_bytes();
    }
    if masked {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&key);
        hasher.update(b"pixel-mask");
        key = *hasher.finalize().as_bytes();
    }
    key
}

/// The PostFX effects left out of the translations: `DARNER_NO_VIGNETTE=1`,
/// `DARNER_NO_SCREEN_OVERLAY=1`, `DARNER_NO_SCREEN_GRADIENT=1`,
/// `DARNER_NO_DOF=1` (`darner_shader::emit::Strips`).
fn postfx_asked() -> darner_shader::emit::Strips {
    static ASKED: OnceLock<darner_shader::emit::Strips> = OnceLock::new();
    *ASKED.get_or_init(|| {
        let on = |name: &str| std::env::var_os(name).is_some_and(|v| v == "1");
        let asked = darner_shader::emit::Strips {
            vignette: on("DARNER_NO_VIGNETTE"),
            overlay: on("DARNER_NO_SCREEN_OVERLAY"),
            gradient: on("DARNER_NO_SCREEN_GRADIENT"),
            dof: on("DARNER_NO_DOF"),
        };
        if asked.any() {
            tracing::info!(?asked, "PostFX effects are left out");
        }
        asked
    })
}

/// The key of a program translated without some of its effects: apart from
/// the plain one, which stays as it was. No other shader's key changes.
fn postfx_key(key: [u8; 32], strips: darner_shader::emit::Strips) -> [u8; 32] {
    if !strips.any() {
        return key;
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(&key);
    hasher.update(b"postfx strips");
    hasher.update(&[u8::from(strips.vignette), u8::from(strips.overlay), u8::from(strips.gradient)]);
    // (only when set, so the keys made before it stay as they were)
    if strips.dof {
        hasher.update(b"dof");
    }
    *hasher.finalize().as_bytes()
}

fn shader_variant_as(
    container: &[u8],
    link: Option<MeshLink<'_>>,
    masked: bool,
    conservative: bool,
) -> Result<HostShader, String> {
    shader_variant_with(container, link, masked, false, conservative)
}

/// `quad`: the port source's quad mask variant (`host_shader_quad_masked`), keyed apart;
/// `conservative`: the retry's conservative translation ([`conservative_key`]).
fn shader_variant_with(
    container: &[u8],
    link: Option<MeshLink<'_>>,
    masked: bool,
    quad: bool,
    conservative: bool,
) -> Result<HostShader, String> {
    let masked = variant_masked(link.as_ref(), masked);
    use darner_shader::emit;
    let strips = emit::postfx_strips_for(container, postfx_asked());
    if strips.any() {
        tracing::debug!(?strips, "a program translated without PostFX effects");
    }
    // (The container's name as run logs give it, for the settings that name programs.)
    let translate = |c: &[u8]| {
        let _turn = worker_turn();
        let hash = blake3::hash(c).to_hex();
        let run = || match &link {
            None if quad => emit::translate_quad_masked(c),
            None => emit::translate(c),
            Some(MeshLink::Pixel { .. }) => emit::link_pixel(c),
            Some(MeshLink::Mesh(pixel)) => emit::link_mesh(c, *pixel),
        };
        emit::with_program(&hash[..16], || {
            let variant = || if masked { emit::with_pixel_mask(run) } else { run() };
            let out = emit::with_postfx_strips(strips, || if conservative { emit::conservatively(variant) } else { variant() });
            // (The programs still held to their header's LDS size, to find the face ones
            // missing from the exempt list.)
            #[cfg(feature = "diagnostics")]
            if emit::lds_clamped() > 0 {
                tracing::info!(
                    shader = %&hash[..16],
                    accesses = emit::lds_clamped(),
                    mesh = emit::lds_clamped_mesh(),
                    "LDS bounds kept"
                );
            }
            out
        })
        .map_err(|e| e.to_string())
    };
    let mut key = postfx_key(variant_key(build(), link.as_ref(), masked), strips);
    // (ported) The quad mask variant and a translation a diagnostics build makes
    // differently (`darner_shader::emit::differs_by_diagnostics`) are kept apart;
    // every other key stays as it was.
    for (apart, tag) in [
        (quad, b"shader-quad-mask".as_slice()),
        (emit::differs_by_diagnostics(container), b"diagnostics build".as_slice()),
    ] {
        if apart {
            let mut hasher = blake3::Hasher::new();
            hasher.update(&key);
            hasher.update(tag);
            key = *hasher.finalize().as_bytes();
        }
    }
    let key = conservative_key(key, conservative);
    let shader = match CACHE.get() {
        // A program with a loop limit of its own (`DARNER_SHADER_LOOP_LIMIT_OF`) has its own
        // key, the variant's with the limit; every other program keeps the one it had.
        Some(cache) => match darner_shader::emit::program_loop_limit(container) {
            Some(limit) => {
                let mut named = blake3::Hasher::new();
                named.update(&key);
                named.update(b"DARNER_SHADER_LOOP_LIMIT_OF=");
                named.update(&limit.to_le_bytes());
                cached(cache, named.finalize().as_bytes(), container, translate)
            }
            None => cached(cache, &key, container, translate),
        },
        None => {
            UNSTORED.fetch_add(1, Ordering::Relaxed);
            translate(container)
        }
    }?;
    // Its static samplers into the list every process makes them from.
    #[cfg(windows)]
    crate::pipeline::samplers::know(&shader.static_samplers);
    Ok(shader)
}

/// Encodes the translated container, retaining the shader for the caller.
struct Translate<F> {
    translate: F,
    produced: Mutex<Option<HostShader>>,
}

impl<F: Fn(&[u8]) -> Result<HostShader, String> + Send + Sync> Converter for Translate<F> {
    fn id(&self) -> &'static str {
        "shader.dxil"
    }
    fn version(&self) -> u32 {
        // The build fingerprint in the input does the versioning.
        1
    }
    fn convert(&self, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        let shader = (self.translate)(input).map_err(anyhow::Error::msg)?;
        let encoded = encode(&shader);
        *self.produced.lock().unwrap_or_else(|e| e.into_inner()) = Some(shader);
        Ok(encoded)
    }
}

fn in_flight_gate(key: &CacheKey) -> std::sync::Arc<Mutex<()>> {
    use std::sync::{Arc, Weak};
    type InFlight = darner_core::FastHashMap<CacheKey, Weak<Mutex<()>>>;
    static GATES: OnceLock<Mutex<InFlight>> = OnceLock::new();
    let mut entries = GATES
        .get_or_init(|| Mutex::new(InFlight::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if entries.len() >= 64 {
        entries.retain(|_, w| w.strong_count() > 0);
    }
    entries
        .get(key)
        .and_then(Weak::upgrade)
        .unwrap_or_else(|| {
            let gate = Arc::new(Mutex::new(()));
            entries.insert(*key, Arc::downgrade(&gate));
            gate
        })
}

fn cached(
    cache: &Cache,
    build: &[u8; 32],
    container: &[u8],
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
) -> Result<HostShader, String> {
    let mut converter = Translate {
        translate,
        produced: Mutex::new(None),
    };
    let key = CacheKey::from_parts(&converter, &[build, container]);
    let path = cache.path_for(&key);
    let try_hit = || -> Option<HostShader> {
        let bytes = cache.read_cached(&key)?;
        match decode(&bytes) {
            Some(shader) => {
                if !darner_shader::emit::sampled_marks_on()
                    && shader.root_uavs.contains(&darner_shader::emit::SLOT_SAMPLED)
                {
                    tracing::debug!(
                        entry = %entry_name(&path),
                        "shader cache entry carries SLOT_SAMPLED while DARNER_SAMPLED_MARKS=0; translating again"
                    );
                    cache.forget(&key);
                    let _ = std::fs::remove_file(&path);
                    None
                } else {
                    HITS.fetch_add(1, Ordering::Relaxed);
                    tracing::debug!(entry = %entry_name(&path), "shader from the cache");
                    Some(shader)
                }
            }
            None => {
                cache.forget(&key);
                None
            }
        }
    };
    if let Some(shader) = try_hit() {
        return Ok(shader);
    }

    // Deduplicate concurrent misses for identical shader bytecode hashes so two
    // workers never run DXIL emission twice for the same key.
    let gate = in_flight_gate(&key);
    let _guard = gate.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(shader) = try_hit() {
        return Ok(shader);
    }

    let published = cache.convert_and_store(&key, &converter, container);
    if let Some(shader) = converter.produced.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
        MISSES.fetch_add(1, Ordering::Relaxed);
        match published {
            Ok(()) => tracing::debug!(entry = %entry_name(&path), "shader translated and cached"),
            Err(error) => {
                UNSTORED.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(entry = %entry_name(&path), %error, "shader translated, cache write failed");
            }
        }
        return Ok(shader);
    }
    Err(format!("{:#}", published.expect_err("successful conversion retains its shader")))
}

/// An entry's name without the folders above it (they are the user's).
fn entry_name(path: &std::path::Path) -> String {
    let parent = path.parent().and_then(|p| p.file_name()).unwrap_or_default();
    format!("<path>/{}/{}", parent.to_string_lossy(), path.file_name().unwrap_or_default().to_string_lossy())
}

const MAGIC: &[u8; 4] = b"VSH1";
const STAGES: [HwStage; 8] = [
    HwStage::Ls,
    HwStage::Hs,
    HwStage::Es,
    HwStage::Gs,
    HwStage::Vs,
    HwStage::Ps,
    HwStage::Ms,
    HwStage::Cs,
];

fn root_code(r: RootType) -> u32 {
    match r {
        RootType::Constants => 0,
        RootType::Descriptor => 1,
        RootType::Table => 2,
        RootType::ImmediateSampler => 3,
        RootType::ResourceHeap => 4,
        RootType::SamplerHeap => 5,
        RootType::Other(x) => 6 + x,
    }
}

fn root_type(code: u32) -> RootType {
    match code {
        0 => RootType::Constants,
        1 => RootType::Descriptor,
        2 => RootType::Table,
        3 => RootType::ImmediateSampler,
        4 => RootType::ResourceHeap,
        5 => RootType::SamplerHeap,
        x => RootType::Other(x - 6),
    }
}

/// Exact VSH1 serialized size: sixteen fixed words, byte payloads and records.
fn encoded_len(s: &HostShader) -> usize {
    40 + s.dxil.len()
        + 16 * s.user_data.len()
        + 16 * s.samplers.len()
        + 40 * s.static_samplers.len()
        + s.root_cbvs.len()
        + s.root_srvs.len()
        + s.root_uavs.len()
        + 20 * s.root_indexed_views.len()
        // (the port source's records: three counts, the half accesses and the two LDS meetings)
        + 24
        + 8 * s.half_views.len()
        + 16 * s.constant_reads.len()
        + 8 * s.slot_views.len()
        + ray_queries_len(s)
        + table_cbvs_len(s)
        + table_reads_len(s)
}

/// With `DARNER_HW_RT=1`: the ray queries' record after the rest, none for
/// a program without any (so the entries of every other one are as before),
/// unless the record of tables' constant buffers follows.
fn ray_queries_len(s: &HostShader) -> usize {
    let q = &s.ray_queries;
    if *q == darner_shader::emit::RayQueries::default() && table_cbvs_len(s) == 0 {
        return 0;
    }
    20 + 12 * q.tlas_srvs.len() + q.why.as_ref().map_or(0, String::len) + 4 * q.loops.len()
}

/// With `DARNER_TABLE_CBV_ROOT=1`: the record of tables' constant buffers read
/// as root SRVs after the ray queries', none for a program without any
/// (unless the record of table reads follows).
fn table_cbvs_len(s: &HostShader) -> usize {
    if s.table_cbvs.is_empty() && s.table_reads.is_empty() {
        return 0;
    }
    4 + 16 * s.table_cbvs.len()
}

/// With `DARNER_TABLE_BUFFERS=shader`: the record of how the program reads
/// its tables' entries after the constant buffers', none for a program
/// without any. Per table: its slot and whether an entry is computed, the
/// entries resolved only, the entries read through host views.
fn table_reads_len(s: &HostShader) -> usize {
    if s.table_reads.is_empty() {
        return 0;
    }
    4 + s.table_reads.iter().map(|t| 12 + 4 * (t.resolved.len() + t.host.len())).sum::<usize>()
}

/// Little-endian words and length-prefixed lists.
fn encode(s: &HostShader) -> Vec<u8> {
    // Allocate once; avoid growing and copying a potentially large DXIL
    // payload when its metadata is appended.
    let mut out = Vec::with_capacity(encoded_len(s));
    out.extend_from_slice(MAGIC);
    let word = |out: &mut Vec<u8>, v: u32| out.extend(v.to_le_bytes());
    let stage = STAGES.iter().position(|&x| x == s.stage).unwrap_or(0) as u32;
    word(&mut out, stage);
    word(&mut out, s.dxil.len() as u32);
    out.extend(&s.dxil);
    word(&mut out, s.user_data.len() as u32);
    for u in &s.user_data {
        for v in [u.index, u32::from(u.slot), root_code(u.root), u.dword] {
            word(&mut out, v);
        }
    }
    word(&mut out, s.samplers.len() as u32);
    for sampler in &s.samplers {
        for &v in sampler {
            word(&mut out, v);
        }
    }
    word(&mut out, s.static_samplers.len() as u32);
    for t in &s.static_samplers {
        let [u, v, w] = t.address;
        let words = [
            t.filter,
            u,
            v,
            w,
            t.mip_lod_bias.to_bits(),
            t.max_anisotropy,
            t.comparison,
            t.border,
            t.min_lod.to_bits(),
            t.max_lod.to_bits(),
        ];
        for v in words {
            word(&mut out, v);
        }
    }
    for slots in [&s.root_cbvs, &s.root_srvs, &s.root_uavs] {
        word(&mut out, slots.len() as u32);
        out.extend(slots);
    }
    word(&mut out, s.root_indexed_views.len() as u32);
    for view in &s.root_indexed_views {
        for value in [
            u32::from(view.table_slot),
            u32::from(view.constant_slot),
            view.constant_dword,
            view.byte_offset,
            u32::from(view.shift),
        ] {
            word(&mut out, value);
        }
    }
    word(&mut out, s.half_views.len() as u32);
    for &(slot, dword) in &s.half_views {
        word(&mut out, u32::from(slot));
        word(&mut out, dword);
    }
    word(&mut out, s.half_accesses);
    for n in s.lds_meetings {
        word(&mut out, n);
    }
    word(&mut out, s.constant_reads.len() as u32);
    for &(slot, dword, end, computed) in &s.constant_reads {
        for value in [u32::from(slot), dword, end, computed] {
            word(&mut out, value);
        }
    }
    word(&mut out, s.slot_views.len() as u32);
    for &(slot, entry) in &s.slot_views {
        word(&mut out, u32::from(slot));
        word(&mut out, entry);
    }
    let q = &s.ray_queries;
    if ray_queries_len(s) > 0 {
        word(&mut out, q.tlas_srvs.len() as u32);
        for &(tlas, table, dword) in &q.tlas_srvs {
            word(&mut out, u32::from(tlas));
            word(&mut out, u32::from(table));
            word(&mut out, dword);
        }
        word(&mut out, u32::from(q.found[0]) | u32::from(q.found[1]) << 16);
        word(&mut out, u32::from(q.lifted[0]) | u32::from(q.lifted[1]) << 16);
        let why = q.why.as_deref().unwrap_or("");
        word(&mut out, why.len() as u32);
        out.extend(why.as_bytes());
        // The loops kept, then those only counted; a word a loop: bit 0 the
        // pair form, bits 8-15 the refusal's number (0: lifted).
        word(&mut out, q.loops.len() as u32 | u32::from(q.loops_more) << 16);
        for l in &q.loops {
            word(&mut out, u32::from(l.bvh32) | u32::from(l.refused.map_or(0, |r| r as u8)) << 8);
        }
    }
    if table_cbvs_len(s) > 0 {
        word(&mut out, s.table_cbvs.len() as u32);
        for c in &s.table_cbvs {
            for v in [u32::from(c.register), u32::from(c.slot), c.dword, c.reach] {
                word(&mut out, v);
            }
        }
    }
    if table_reads_len(s) > 0 {
        word(&mut out, s.table_reads.len() as u32);
        for t in &s.table_reads {
            word(&mut out, u32::from(t.slot) | u32::from(t.computed) << 8);
            for list in [&t.resolved, &t.host] {
                word(&mut out, list.len() as u32);
                for &k in list {
                    word(&mut out, k);
                }
            }
        }
    }
    out
}

fn decode(bytes: &[u8]) -> Option<HostShader> {
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            Some(head)
        }
        fn word(&mut self) -> Option<u32> {
            Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
        }
        // Reject impossible record counts before allocation or iteration.
        // Division avoids overflow even when a corrupt count is u32::MAX.
        fn count(&mut self, stride: usize) -> Option<usize> {
            let n = self.word()? as usize;
            (n <= self.0.len() / stride).then_some(n)
        }
        fn list(&mut self) -> Option<Vec<u8>> {
            let n = self.word()? as usize;
            Some(self.take(n)?.to_vec())
        }
    }
    let mut r = Reader(bytes);
    if r.take(4)? != MAGIC {
        return None;
    }
    let stage = *STAGES.get(r.word()? as usize)?;
    let dxil = r.list()?;
    let n = r.count(16)?;
    let mut user_data = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        user_data.push(UserData {
            index: r.word()?,
            slot: u8::try_from(r.word()?).ok()?,
            root: root_type(r.word()?),
            dword: r.word()?,
        });
    }
    let n = r.count(16)?;
    let mut samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        samplers.push([r.word()?, r.word()?, r.word()?, r.word()?]);
    }
    let n = r.count(40)?;
    let mut static_samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        static_samplers.push(StaticSampler {
            filter: r.word()?,
            address: [r.word()?, r.word()?, r.word()?],
            mip_lod_bias: f32::from_bits(r.word()?),
            max_anisotropy: r.word()?,
            comparison: r.word()?,
            border: r.word()?,
            min_lod: f32::from_bits(r.word()?),
            max_lod: f32::from_bits(r.word()?),
        });
    }
    let root_cbvs = r.list()?;
    let root_srvs = r.list()?;
    let root_uavs = r.list()?;
    let n = r.count(20)?;
    let mut root_indexed_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        root_indexed_views.push(RootIndexedView {
            table_slot: u8::try_from(r.word()?).ok()?,
            constant_slot: u8::try_from(r.word()?).ok()?,
            constant_dword: r.word()?,
            byte_offset: r.word()?,
            shift: u8::try_from(r.word()?).ok().filter(|&s| s < 32)?,
        });
    }
    let n = r.count(8)?;
    let mut half_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        half_views.push((u8::try_from(r.word()?).ok()?, r.word()?));
    }
    let half_accesses = r.word()?;
    let lds_meetings = [r.word()?, r.word()?];
    let n = r.count(16)?;
    let mut constant_reads = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        constant_reads.push((u8::try_from(r.word()?).ok()?, r.word()?, r.word()?, r.word()?));
    }
    let n = r.count(8)?;
    let mut slot_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        slot_views.push((u8::try_from(r.word()?).ok()?, r.word()?));
    }
    let mut ray_queries = darner_shader::emit::RayQueries::default();
    if !r.0.is_empty() {
        let n = r.count(12)?;
        for _ in 0..n {
            ray_queries.tlas_srvs.push((
                u8::try_from(r.word()?).ok()?,
                u8::try_from(r.word()?).ok()?,
                r.word()?,
            ));
        }
        let (found, lifted) = (r.word()?, r.word()?);
        ray_queries.found = [found as u16, (found >> 16) as u16];
        ray_queries.lifted = [lifted as u16, (lifted >> 16) as u16];
        let why_len = r.word()? as usize;
        let why = r.take(why_len)?;
        if !why.is_empty() {
            ray_queries.why = Some(std::str::from_utf8(why).ok()?.to_owned());
        }
        let loops = r.word()?;
        let kept = (loops & 0xffff) as usize;
        if kept > darner_shader::emit::WALK_LOOPS_KEPT {
            return None;
        }
        ray_queries.loops_more = (loops >> 16) as u16;
        for _ in 0..kept {
            let w = r.word()?;
            let refused = match (w >> 8) as u8 {
                0 => None,
                n => Some(darner_shader::emit::WalkRefusal::from_u8(n)?),
            };
            ray_queries.loops.push(darner_shader::emit::WalkLoop { bvh32: w & 1 != 0, refused });
        }
    }
    let mut table_cbvs = Vec::new();
    if !r.0.is_empty() {
        let n = r.count(16)?;
        for _ in 0..n {
            table_cbvs.push(darner_shader::emit::TableCbv {
                register: u8::try_from(r.word()?).ok()?,
                slot: u8::try_from(r.word()?).ok()?,
                dword: r.word()?,
                reach: r.word()?,
            });
        }
    }
    let mut table_reads = Vec::new();
    if !r.0.is_empty() {
        let n = r.count(12)?;
        for _ in 0..n {
            let head = r.word()?;
            let (slot, computed) = (u8::try_from(head & 0xff).ok()?, head >> 8 == 1);
            if head >> 9 != 0 {
                return None;
            }
            let mut lists = [Vec::new(), Vec::new()];
            for list in &mut lists {
                let n = r.count(4)?;
                for _ in 0..n {
                    list.push(r.word()?);
                }
            }
            let [resolved, host] = lists;
            table_reads.push(darner_shader::emit::TableReads { slot, resolved, host, computed });
        }
    }
    r.0.is_empty().then_some(HostShader {
        stage,
        dxil,
        user_data,
        samplers,
        static_samplers,
        root_cbvs,
        root_srvs,
        root_uavs,
        root_indexed_views,
        ray_queries,
        half_views,
        half_accesses,
        lds_meetings,
        constant_reads,
        slot_views,
        table_cbvs,
        table_reads,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shader() -> HostShader {
        HostShader {
            ray_queries: Default::default(),
            half_views: vec![(4, 2)],
            half_accesses: 3,
            lds_meetings: [1, 0],
            constant_reads: vec![(2, 0, 16, 0)],
            slot_views: vec![(5, 7)],
            table_cbvs: Vec::new(),
            table_reads: Vec::new(),
            stage: HwStage::Ps,
            dxil: b"DXBC and the rest".to_vec(),
            user_data: vec![UserData {
                index: 8,
                slot: 1,
                root: RootType::Table,
                dword: 0,
            }],
            samplers: vec![[0x400, 0xc0_0000, 0x18f0_0000, 0]],
            static_samplers: vec![StaticSampler::from_words([
                0x400,
                0xc0_0000,
                0x18f0_0000,
                0,
            ])],
            root_cbvs: vec![2],
            root_srvs: vec![0, 3],
            root_uavs: vec![1],
            root_indexed_views: vec![RootIndexedView {
                table_slot: 1,
                constant_slot: 2,
                constant_dword: 3,
                byte_offset: 32,
                shift: 5,
            }],
        }
    }

    /// `DARNER_TABLE_BUFFERS=shader`: what a program reads of its tables comes
    /// back (after the other records, which it makes present); none, as before.
    #[test]
    fn a_program_with_table_reads_comes_back_with_them() {
        use darner_shader::emit::TableReads;
        let mut s = shader();
        s.table_reads = vec![
            TableReads { slot: 1, resolved: vec![0, 3], host: vec![1], computed: false },
            TableReads { slot: 4, resolved: Vec::new(), host: Vec::new(), computed: true },
        ];
        let bytes = encode(&s);
        assert_eq!(bytes.len(), encoded_len(&s));
        let back = decode(&bytes).expect("decodes");
        assert_eq!(back.table_reads, s.table_reads);
        assert_eq!(back.table_cbvs, s.table_cbvs);
        assert_eq!(back.ray_queries, s.ray_queries);
        let plain = shader();
        assert!(decode(&encode(&plain)).expect("decodes").table_reads.is_empty());
        assert_eq!(encode(&plain).len(), encoded_len(&plain));
    }

    #[test]
    fn a_program_with_ray_queries_comes_back_with_them_and_one_without_as_before() {
        let plain = shader();
        assert_eq!(encode(&plain).len(), encoded_len(&plain));
        let mut lifted = shader();
        lifted.ray_queries = darner_shader::emit::RayQueries {
            tlas_srvs: vec![(darner_shader::emit::SLOT_TLAS_BASE, 1, 16)],
            found: [3, 1],
            lifted: [2, 0],
            why: Some("bvh32: orphan inner/unpaired bvh32".to_owned()),
            loops: {
                use darner_shader::emit::{WalkLoop, WalkRefusal};
                vec![
                    WalkLoop { bvh32: false, refused: None },
                    WalkLoop { bvh32: false, refused: Some(WalkRefusal::LiveOut) },
                    WalkLoop { bvh32: false, refused: None },
                    WalkLoop { bvh32: true, refused: Some(WalkRefusal::Unpaired) },
                ]
            },
            loops_more: 2,
        };
        let bytes = encode(&lifted);
        assert_eq!(bytes.len(), encoded_len(&lifted));
        let back = decode(&bytes).expect("decoded");
        assert_eq!(back.ray_queries, lifted.ray_queries);
        assert_eq!(decode(&encode(&plain)).expect("decoded").ray_queries, Default::default());
        assert!(decode(&bytes[..bytes.len() - 1]).is_none(), "a cut record is no entry");
    }

    #[test]
    fn tables_constant_buffers_as_root_views_come_back_with_or_without_ray_queries() {
        let cbv = darner_shader::emit::TableCbv { register: darner_shader::emit::SLOT_TABLE_CBV_BASE, slot: 1, dword: 8, reach: 48 };
        let mut alone = shader();
        alone.table_cbvs = vec![cbv];
        let bytes = encode(&alone);
        assert_eq!(bytes.len(), encoded_len(&alone));
        assert_eq!(decode(&bytes), Some(alone.clone()));
        assert!(decode(&bytes[..bytes.len() - 1]).is_none(), "a cut record is no entry");
        let mut both = alone;
        both.ray_queries.found = [1, 0];
        both.ray_queries.tlas_srvs = vec![(darner_shader::emit::SLOT_TLAS_BASE, 2, 0)];
        let bytes = encode(&both);
        assert_eq!(bytes.len(), encoded_len(&both));
        assert_eq!(decode(&bytes), Some(both));
    }

    #[test]
    fn unset_and_empty_settings_do_not_reuse_a_cached_translation() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let runs = AtomicU64::new(0);
        let mut outputs = Vec::new();
        for setting in [Some(""), None, Some("skip-one"), None, Some("")] {
            let mut input = b"setting".to_vec();
            append_setting_value(&mut input, setting.map(std::ffi::OsStr::new));
            let build = blake3::hash(&input);
            let result = cached(&cache, build.as_bytes(), b"synthetic", |_| {
                runs.fetch_add(1, Ordering::Relaxed);
                let mut value = shader();
                value.dxil.push(match setting { None => 0, Some("") => 1, _ => 2 });
                Ok(value)
            }).unwrap();
            outputs.push(*result.dxil.last().unwrap());
        }
        assert_eq!(outputs, [1, 0, 2, 0, 1]);
        assert_eq!(runs.load(Ordering::Relaxed), 3);
    }

    /// The retry's conservative translation has an entry of its own; the plain key is as it was.
    #[test]
    fn conservative_translations_are_keyed_apart() {
        let base = [9u8; 32];
        assert_eq!(conservative_key(base, false), base);
        assert_ne!(conservative_key(base, true), base);
        assert_ne!(conservative_key(base, true), variant_key(base, None, true));
    }

    #[test]
    fn nv06_linked_pixel_mask_cache_identity() {
        let base = [7u8; 32];

        let linked = MeshLink::Pixel { masked: false };
        let linked_masked = MeshLink::Pixel { masked: true };
        let depth_only = MeshLink::Mesh(None);
        let paired_a = MeshLink::Mesh(Some(b"synthetic pixel A"));
        let paired_b = MeshLink::Mesh(Some(b"synthetic pixel B"));

        assert!(!variant_masked(None, false));
        assert!(variant_masked(None, true));
        assert!(!variant_masked(Some(&linked), false));
        assert!(variant_masked(Some(&linked_masked), false));
        assert!(!variant_masked(Some(&depth_only), false));

        let keys = [
            variant_key(base, None, false),
            variant_key(base, None, true),
            variant_key(base, Some(&linked), false),
            variant_key(base, Some(&linked_masked), false),
            variant_key(base, Some(&depth_only), false),
            variant_key(base, Some(&paired_a), false),
            variant_key(base, Some(&paired_b), false),
        ];

        let distinct: std::collections::HashSet<_> =
            keys.iter().collect();

        assert_eq!(distinct.len(), keys.len());
        assert_eq!(keys[0], base);

        // Existing linked-pixel cache keys remain unchanged.
        let mut hash = blake3::Hasher::new();
        hash.update(&base);
        hash.update(b"linked pixel");
        assert_eq!(keys[2], *hash.finalize().as_bytes());

        // The linked and masked modes compose into a distinct key.
        let mut hash = blake3::Hasher::new();
        hash.update(&keys[2]);
        hash.update(b"pixel-mask");
        assert_eq!(keys[3], *hash.finalize().as_bytes());

        assert_eq!(
            keys[3],
            variant_key(base, Some(&linked_masked), true)
        );
    }

    #[test]
    fn reads_shader_cache_entries_written_with_concatenated_keys() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let build = [7u8; 32];
        let container = [0x5a; 2048];
        let translate = |_: &[u8]| -> Result<HostShader, String> {
            panic!("an existing entry should not be translated");
        };
        let converter = Translate { translate, produced: Mutex::new(None) };
        let legacy_input = [&build[..], &container[..]].concat();
        let path = cache.path_for(&CacheKey::new(&converter, &legacy_input));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, encode(&shader())).unwrap();

        assert_eq!(cached(&cache, &build, &container, translate), Ok(shader()));
    }

    #[test]
    fn translations_come_back_from_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let build = [7u8; 32];
        let container = b"a console container".as_slice();
        let runs = AtomicU64::new(0);
        let translate = |input: &[u8]| {
            assert_eq!(input, container);
            runs.fetch_add(1, Ordering::Relaxed);
            Ok(shader())
        };
        assert_eq!(cached(&cache, &build, container, translate), Ok(shader()));
        assert_eq!(cached(&cache, &build, container, translate), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 1, "the second came from disk");

        // Another build translates again.
        assert_eq!(cached(&cache, &[8; 32], container, translate), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 2);

        // A damaged entry is a miss, translated and stored again.
        for e in walk(dir.path()) {
            std::fs::write(e, b"VSH1 broken").unwrap();
        }
        assert_eq!(cached(&cache, &build, container, translate), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 3);
        assert_eq!(cached(&cache, &build, container, translate), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 3);

        // Failures are not stored.
        let fail = |_: &[u8]| Err::<HostShader, _>("unsupported".to_owned());
        assert!(cached(&cache, &build, b"other", fail).is_err());
    }

    /// No more than the limit translate at once, and every one gets a turn.
    #[test]
    fn turns_hold_the_limit() {
        use std::sync::atomic::AtomicU32;
        let turns = &Turns::new(3);
        let (now, most) = (&AtomicU32::new(0), &AtomicU32::new(0));
        std::thread::scope(|s| {
            for _ in 0..12 {
                s.spawn(move || {
                    for _ in 0..20 {
                        let _turn = turns.take();
                        most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                        std::thread::yield_now();
                        now.fetch_sub(1, Ordering::SeqCst);
                    }
                });
            }
        });
        assert!((1..=3).contains(&most.load(Ordering::SeqCst)));
        assert_eq!(*turns.busy.lock().unwrap(), 0);
        assert_eq!(Turns::new(0).limit, 1);
    }

    #[test]
    fn unreplaceable_cache_entry_still_yields_the_translation() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let build = [7; 32];
        let container = b"synthetic shader";
        assert_eq!(cached(&cache, &build, container, |_| Ok(shader())), Ok(shader()));
        // Entries are in folders below the root; the root also holds the
        // cache's own marker (`TOUCHED_SINCE`, for pruning).
        let entries = || walk(dir.path()).into_iter().filter(|p| p.parent() != Some(dir.path())).collect::<Vec<_>>();
        let path = entries().pop().expect("published cache entry");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let runs = AtomicU64::new(0);
        assert_eq!(cached(&cache, &build, container, |_| {
            runs.fetch_add(1, Ordering::Relaxed);
            Ok(shader())
        }), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 1);
        assert!(path.is_dir());
        assert!(entries().is_empty());
    }

    fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            if e.path().is_dir() {
                files.extend(walk(&e.path()));
            } else {
                files.push(e.path());
            }
        }
        files
    }

    #[test]
    fn encoded_size_matches_large_and_empty_records() {
        let mut large = shader();
        large.dxil = vec![0x5a; 1 << 20];
        large.user_data = (0..513).map(|_| shader().user_data.remove(0)).collect();
        large.samplers = vec![[1, 2, 3, 4]; 257];
        large.root_indexed_views = (0..513).map(|_| shader().root_indexed_views.remove(0)).collect();
        let encoded = encode(&large);
        assert_eq!(encoded.len(), encoded_len(&large));
        assert_eq!(decode(&encoded), Some(large));

        let mut empty = shader();
        empty.dxil.clear();
        empty.user_data.clear();
        empty.samplers.clear();
        empty.static_samplers.clear();
        empty.root_cbvs.clear();
        empty.root_srvs.clear();
        empty.root_uavs.clear();
        empty.root_indexed_views.clear();
        empty.half_views.clear();
        empty.half_accesses = 0;
        empty.lds_meetings = [0; 2];
        empty.constant_reads.clear();
        empty.slot_views.clear();
        assert_eq!(encoded_len(&empty), 64);
        assert_eq!(decode(&encode(&empty)), Some(empty));
    }

    #[test]
    fn impossible_record_counts_and_all_truncated_prefixes_are_rejected() {
        let s = shader();
        let bytes = encode(&s);
        let user = 12 + s.dxil.len();
        let samplers = user + 4 + 16 * s.user_data.len();
        let static_samplers = samplers + 4 + 16 * s.samplers.len();
        let indexed = static_samplers + 4 + 40 * s.static_samplers.len()
            + 12 + s.root_cbvs.len() + s.root_srvs.len() + s.root_uavs.len();
        for offset in [user, samplers, static_samplers, indexed] {
            let mut corrupt = bytes.clone();
            corrupt[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            assert_eq!(decode(&corrupt), None, "count at {offset}");
        }
        for end in 0..bytes.len() {
            assert_eq!(decode(&bytes[..end]), None, "truncation at {end}");
        }
        assert_eq!(decode(&bytes), Some(s));
    }

    #[test]
    fn entries_round_trip_and_reject_damage() {
        let bytes = encode(&shader());
        assert_eq!(decode(&bytes), Some(shader()));
        assert_eq!(decode(&bytes[..bytes.len() - 1]), None);
        assert_eq!(decode(&[bytes.as_slice(), &[0]].concat()), None);
        assert_eq!(decode(b"VSH0"), None);
    }

    /// Toggling `DARNER_BVH_NO_HIT` or `DARNER_BVH_BUILDER` separates the
    /// shader cache key so no-hit translations never collide with full BVH
    /// traversal translations.
    #[test]
    fn bvh_no_hit_changes_the_shader_cache_key() {
        const CHILD: &str = "DARNER_CACHE_BVH_NO_HIT_KEY_CHILD";
        if std::env::var_os(CHILD).is_some() {
            println!("\nbvh-cache-key={}", blake3::Hash::from_bytes(build()));
            return;
        }
        let key = |no_hit: Option<&str>, builder: Option<&str>| {
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args([
                "bvh_no_hit_changes_the_shader_cache_key",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .env_remove("DARNER_BVH_NO_HIT")
            .env_remove("DARNER_BVH_BUILDER");
            if let Some(v) = no_hit {
                cmd.env("DARNER_BVH_NO_HIT", v);
            }
            if let Some(v) = builder {
                cmd.env("DARNER_BVH_BUILDER", v);
            }
            let output = cmd.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .find_map(|line| line.split_once("bvh-cache-key=").map(|(_, k)| k.to_owned()))
                .expect("child printed its cache key")
        };
        let default_key = key(None, None);
        let disabled = key(Some("0"), None);
        let builder_on = key(None, Some("1"));
        let builder_overrides_no_hit = key(Some("1"), Some("1"));
        let opt_in_on = key(Some("1"), None);
        let opt_in_builder_off = key(Some("1"), Some("0"));
        assert_eq!(default_key, disabled, "default is off and matches DARNER_BVH_NO_HIT=0");
        assert_eq!(default_key, builder_on, "default shares key with DARNER_BVH_BUILDER=1");
        assert_eq!(
            default_key, builder_overrides_no_hit,
            "DARNER_BVH_BUILDER=1 disables DARNER_BVH_NO_HIT=1"
        );
        assert_eq!(opt_in_on, opt_in_builder_off, "opt-in no-hit shares one key");
        assert_ne!(default_key, opt_in_on, "DARNER_BVH_NO_HIT=1 must use a distinct key");
    }

    #[test]
    fn only_a_stripped_program_gets_a_key_of_its_own() {
        use darner_shader::emit::Strips;
        let none = Strips::default();
        assert_eq!(postfx_key([7; 32], none), [7; 32]);
        let keys = [
            postfx_key([7; 32], Strips { vignette: true, ..none }),
            postfx_key([7; 32], Strips { overlay: true, ..none }),
            postfx_key([7; 32], Strips { gradient: true, ..none }),
            postfx_key([7; 32], Strips { dof: true, ..none }),
        ];
        assert!(keys[..3].iter().all(|&k| k != keys[3] && k != [7; 32]));
        assert!(keys.iter().all(|&k| k != [7; 32]));
        assert!(keys[0] != keys[1] && keys[1] != keys[2] && keys[0] != keys[2]);
    }

    /// Every switch the translator reads (`darner_shader::emit::SWITCHES`,
    /// gathered from its sources at build time) is in the key by name
    /// ([`KEYED`]), in it another way, or changes no translation. A new one
    /// that is none of these fails here instead of being served translations
    /// made without it.
    #[test]
    fn every_switch_of_the_translator_is_in_the_key() {
        // `loop_limit`, `group_sync`, `early_depth`, `shader_opt`, `bvh_no_hit` (which reads
        // `DARNER_BVH_BUILDER` too), and `host_settings` (`host_rdna`; and
        // `DARNER_HW_RT_HOST` beside `DARNER_HW_RT`: `hw_rt_triangles_only`).
        const ELSEWHERE: &[&str] = &[
            "DARNER_SHADER_LOOP_LIMIT",
            "DARNER_GROUP_SYNC",
            "DARNER_EARLY_DEPTH",
            "DARNER_SHADER_OPT",
            "DARNER_BVH_NO_HIT",
            "DARNER_BVH_BUILDER",
            "DARNER_RDNA_FLOAT",
            // #404: keyed only when on, beside DARNER_BVH_NO_HIT.
            "DARNER_PORT_CBV",
            // Keyed only when on, as DARNER_SAMPLED_MARKS (`build`).
            "DARNER_TABLE_CBV_ROOT",
            // Keyed only when set, as above (program_loop_limit: the named programs' own key).
            "DARNER_SHADER_LOOP_LIMIT_OF",
            // #2156: keyed only when set, beside the fixed part (`particle_knee`).
            "DARNER_PARTICLE_KNEE",
            // Hardware ray tracing: keyed only when on, as DARNER_PORT_CBV.
            "DARNER_HW_RT",
            // Keyed only when 0 and hardware ray tracing is on (no loop lifted).
            "DARNER_HW_RT_LIFT",
            // Keyed only when 1 and hardware ray tracing is on (the pass cap).
            "DARNER_HW_RT_CAP",
            // In `host_settings` (triangles only, with DARNER_HW_RT=1).
            "DARNER_HW_RT_HOST",
        ];
        // What it says or writes out beside a translation, the host it is told
        // of (`host_settings` holds what it learns of it), where its tools are,
        // and its tests'.
        const NOT_TRANSLATION: &[&str] = &[
            "DARNER_WAVE_WHY",
            "DARNER_HW_RT_WHY",
            "DARNER_KNOWN_SHADERS",
            "DARNER_KNOWN_SHADERS_ONLY",
            "DARNER_FOLD_DUMP",
            "DARNER_DESC_WHY",
            "DARNER_EMIT_DUMP",
            "DARNER_HW_RT_TWIN_DUMP",
            "DARNER_SHADER_CENSUS",
            "DARNER_ADAPTER",
            "DARNER_WARP",
            "DARNER_D3D12_DEBUG",
            "DARNER_DXIL",
            "DARNER_PC_DXC",
            "DARNER_CONSOLE_DXC",
            "DARNER_DIFF_ONLY",
            "DARNER_PROBE",
            "DARNER_REF_VS",
            "DARNER_REF_PS",
            "DARNER_SHADER_SWITCHES",
            "DARNER_REQUIRE_HW_GPU",
            // (the lane-exact model's tests: where the console programs are)
            "DARNER_EXACT64_SHADERS",
            // (a ray query test's: where a console program is)
            "DARNER_HWRT_SHADER",
            // (the runtime replacement rules' tests: where the captured console programs are)
            "DARNER_PORTED_CAPTURE",
            "DARNER_PORTED_RT_SHADERS",
            "DARNER_PORTED_RT_ONLY",
        ];
        let read: Vec<&str> = darner_shader::emit::SWITCHES.split(',').filter(|s| !s.is_empty()).collect();
        assert!(read.contains(&"DARNER_WAVE_WIDE"), "the translator's switches are listed: {read:?}");
        let unkeyed: Vec<&str> = read
            .iter()
            .copied()
            .filter(|s| {
                !KEYED.contains(s)
                    && !ELSEWHERE.contains(s)
                    && !NOT_TRANSLATION.contains(s)
                    // (the port source's own list, keyed when set, `build`)
                    && !darner_shader::SWITCHES.contains(s)
            })
            .collect();
        assert!(unkeyed.is_empty(), "switches the translator reads that the shader cache's key leaves out: {unkeyed:?}");
        // And no name above is one the translator no longer reads.
        for name in KEYED.iter().chain(ELSEWHERE).chain(NOT_TRANSLATION) {
            assert!(read.contains(name), "{name} is not read by the translator any more");
        }
    }

    /// The key of a run with `vars` set (and the other names of `clear`
    /// unset), from a process of its own: the key is made once a process.
    fn key_with(test: &str, clear: &[&str], vars: &[(&str, &str)]) -> String {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([test, "--nocapture", "--test-threads=1"]).env(KEY_CHILD, "1");
        for name in clear {
            cmd.env_remove(name);
        }
        for (name, value) in vars {
            cmd.env(name, value);
        }
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .find_map(|line| line.split_once("cache-key-of-child=").map(|(_, k)| k.to_owned()))
            .expect("child printed its cache key")
    }

    const KEY_CHILD: &str = "DARNER_CACHE_KEY_CHILD";

    #[test]
    fn view_start_remainder_changes_the_shader_cache_key() {
        const ME: &str = "view_start_remainder_changes_the_shader_cache_key";
        const SWITCH: &str = "DARNER_VIEW_START_REMAINDER";
        if std::env::var_os(KEY_CHILD).is_some() {
            println!("\ncache-key-of-child={}", blake3::Hash::from_bytes(build()));
            return;
        }
        let default = key_with(ME, &[SWITCH], &[]);
        let disabled = key_with(ME, &[SWITCH], &[(SWITCH, "0")]);
        assert_ne!(default, disabled);
    }

    #[test]
    fn view_start_fast_changes_the_shader_cache_key() {
        const ME: &str = "view_start_fast_changes_the_shader_cache_key";
        const SWITCH: &str = "DARNER_VIEW_START_FAST";
        if std::env::var_os(KEY_CHILD).is_some() {
            println!("\ncache-key-of-child={}", blake3::Hash::from_bytes(build()));
            return;
        }
        let default = key_with(ME, &[SWITCH], &[]);
        let fast = key_with(ME, &[SWITCH], &[(SWITCH, "1")]);
        assert_ne!(default, fast);
    }

    /// `DARNER_PRECOMPILE_SKIP_DONE` keys its list by `build`: one keyed switch, and the loop
    /// limit, must each move it.
    #[test]
    fn the_key_a_preload_list_is_made_under_follows_the_switches() {
        const ME: &str = "the_key_a_preload_list_is_made_under_follows_the_switches";
        if std::env::var_os(KEY_CHILD).is_some() {
            println!("
cache-key-of-child={}", blake3::Hash::from_bytes(build()));
            return;
        }
        let clear = ["DARNER_WAVE_WIDE", "DARNER_SHADER_LOOP_LIMIT"];
        let plain = key_with(ME, &clear, &[]);
        assert_eq!(plain, key_with(ME, &clear, &[]), "the same run makes the same key");
        assert_ne!(plain, key_with(ME, &clear, &[("DARNER_WAVE_WIDE", "0")]));
        // (Only a build with diagnostics reads the limit from the switch.)
        if cfg!(feature = "diagnostics") {
            assert_ne!(plain, key_with(ME, &clear, &[("DARNER_SHADER_LOOP_LIMIT", "77")]));
        }
    }

    /// `darner play` sets `DARNER_BVH_MISS=1` in every run, and the menu's
    /// RAY TRACING sets `DARNER_BVH_BUILDER=1` beside it, which turns the
    /// misses off in the translator. The two runs had one key: each was
    /// served the other's translations.
    #[test]
    fn the_builder_beside_bvh_miss_changes_the_shader_cache_key() {
        const ME: &str = "the_builder_beside_bvh_miss_changes_the_shader_cache_key";
        if std::env::var_os(KEY_CHILD).is_some() {
            println!("\ncache-key-of-child={}", blake3::Hash::from_bytes(build()));
            return;
        }
        let clear = ["DARNER_BVH_MISS", "DARNER_BVH_BUILDER", "DARNER_BVH_NO_HIT"];
        let miss = key_with(ME, &clear, &[("DARNER_BVH_MISS", "1")]);
        let miss_and_builder = key_with(ME, &clear, &[("DARNER_BVH_MISS", "1"), ("DARNER_BVH_BUILDER", "1")]);
        let miss_builder_off = key_with(ME, &clear, &[("DARNER_BVH_MISS", "1"), ("DARNER_BVH_BUILDER", "0")]);
        let neither = key_with(ME, &clear, &[]);
        let builder_alone = key_with(ME, &clear, &[("DARNER_BVH_BUILDER", "1")]);
        assert_ne!(miss, miss_and_builder, "rays that miss every node and rays that walk are two translations");
        assert_eq!(miss, miss_builder_off, "a builder that is off changes nothing");
        assert_ne!(miss, neither);
        assert_eq!(neither, builder_alone, "without the switch the builder changes no translation");
    }

    /// `DARNER_HW_RT_CAP=1` changes the lifted queries: keyed with hardware
    /// ray tracing on, and only when 1.
    #[test]
    fn the_pass_cap_changes_the_shader_cache_key_with_hardware_ray_tracing() {
        const ME: &str = "the_pass_cap_changes_the_shader_cache_key_with_hardware_ray_tracing";
        if std::env::var_os(KEY_CHILD).is_some() {
            println!("\ncache-key-of-child={}", blake3::Hash::from_bytes(build()));
            return;
        }
        let clear = ["DARNER_HW_RT", "DARNER_HW_RT_CAP", "DARNER_HW_RT_LIFT"];
        let rt = key_with(ME, &clear, &[("DARNER_HW_RT", "1")]);
        let capped = key_with(ME, &clear, &[("DARNER_HW_RT", "1"), ("DARNER_HW_RT_CAP", "1")]);
        assert_ne!(rt, capped);
        assert_eq!(rt, key_with(ME, &clear, &[("DARNER_HW_RT", "1"), ("DARNER_HW_RT_CAP", "0")]));
        assert_eq!(key_with(ME, &clear, &[]), key_with(ME, &clear, &[("DARNER_HW_RT_CAP", "1")]));
    }
}

#[cfg(all(test, windows))]
#[path = "../../darner-shader/tests/page_boundaries/dispatch.rs"]
mod page_boundary;

/// (ported) A dispatch's translation is translated once into an empty cache and
/// served from the disk the second time.
#[cfg(all(test, windows))]
#[test]
#[ignore = "requires D3D12 with shader model 6.6"]
fn page_boundary_shader_cache_replays_dispatch() {
    use darner_shader::emit::{self, host::Host};

    let host = Host::new(false).expect("D3D12 host");
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("darner-shader-boundary-{}-{unique}", std::process::id()));
    let cache = Cache::open(&dir).expect("create empty shader cache");
    let lookup = |cache: &Cache, container: &[u8], translate: fn(&[u8]) -> Result<HostShader, String>| {
        cached(cache, &build(), container, translate).expect("load shader translation")
    };

    let before = counts();
    page_boundary::resident_boundary_load(&host, |container| {
        lookup(&cache, container, |bytes| emit::translate(bytes).map_err(|e| e.to_string()))
    });
    assert_eq!(counts(), (before.0, before.1 + 1), "cold dispatch must translate");

    let cache = Cache::open(&dir).expect("reopen populated shader cache");
    page_boundary::resident_boundary_load(&host, |container| {
        lookup(&cache, container, |_| panic!("disk cache did not serve the translation"))
    });
    assert_eq!(counts(), (before.0 + 1, before.1 + 1), "warm dispatch must load from disk");
    std::fs::remove_dir_all(dir).expect("remove test shader cache");
}
