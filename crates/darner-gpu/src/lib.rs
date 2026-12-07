//! D3D12.X on host D3D12.
//!
//! D3D12.X records commands from code inlined into the title, which writes
//! packets into the command list while its put pointer is below a limit and
//! calls the list's method otherwise. Our lists keep the limits at zero, so
//! every command arrives here as a call, to be run on host D3D12. The
//! title's GPU addresses are CPU addresses (console memory is unified).
//!
//! [`device`] is the device object titles create, [`dxgi`] its adapter side,
//! [`resource`] heaps and resources, [`fence`] fences, [`queue`] command
//! queues, [`list`] command allocators and lists, [`descriptor`]
//! descriptor heaps, [`root`] root signatures, [`query`] query heaps,
//! [`signature`] command signatures, [`pipeline`] pipeline states,
//! [`frame`] frame pacing, [`object`] what all console graphics objects
//! share, [`console`] which console model the title sees. Planned:
//! `present` (swap chain).

#[cfg(windows)]
mod ahead;
#[cfg(windows)]
mod allocators;
#[cfg(windows)]
mod alias_rt;
#[cfg(all(windows, feature = "diagnostics"))]
mod backing;
#[cfg(windows)]
mod barq;
#[cfg(windows)]
mod barstat;
mod ambient;
mod bench;
pub use bench::flush_frame_csv_on_exit;
#[cfg(windows)]
mod makestall;
#[cfg(windows)]
mod mirror;
#[cfg(all(windows, feature = "diagnostics"))]
mod capture;
#[cfg(windows)]
mod cardmeter;
#[cfg(windows)]
mod clobber;
#[cfg(windows)]
mod chain;
#[cfg(windows)]
pub mod screenshot;
#[cfg(windows)]
mod compose;
pub mod console;
#[cfg(all(windows, feature = "diagnostics"))]
mod copystat;
/// Without diagnostics the timing wrappers of [`copystat`] just run the call.
#[cfg(not(all(windows, feature = "diagnostics")))]
mod copystat {
    #[inline(always)]
    pub(crate) fn create<R>(f: impl FnOnce() -> R) -> R {
        f()
    }
    #[inline(always)]
    pub(crate) fn copied<R>(_descs: u64, f: impl FnOnce() -> R) -> R {
        f()
    }
    #[inline(always)]
    pub(crate) fn listed<R>(f: impl FnOnce() -> R) -> R {
        f()
    }
    #[inline(always)]
    pub(crate) fn submit_delay() {}
}

/// mimalloc instead of the Windows heap: our threads make and free many
/// small blocks a frame (lists, steps, tables). Diagnostics builds count
/// every block over it (`copystat`'s `Counting`). After HotScarlett (GPL-3.0),
/// which measured it with fat LTO; mimalloc is MIT. On Windows through
/// `ramcensus::Heap`, which forwards to it and keeps a sampled profile of
/// live blocks by allocation site once the census starts it.
#[cfg(all(windows, not(feature = "diagnostics")))]
#[global_allocator]
static HEAP: ramcensus::Heap = ramcensus::Heap;
#[cfg(not(windows))]
#[global_allocator]
static HEAP: mimalloc::MiMalloc = mimalloc::MiMalloc;
#[cfg(all(windows, feature = "diagnostics"))]
mod memprobe;
#[cfg(all(windows, test))]
mod memprobe_rebar;
#[cfg(all(windows, feature = "diagnostics"))]
mod faultbook;
#[cfg(windows)]
mod cores;
pub mod descriptor;
pub mod device;
#[cfg(windows)]
mod draw;
#[cfg(windows)]
pub mod dxr;
pub mod dxgi;
#[cfg(windows)]
mod external;
#[cfg(windows)]
mod fileback;
#[cfg(windows)]
pub mod finals;
#[cfg(windows)]
pub mod streamed;
#[cfg(windows)]
pub mod streamwin;
/// Configure optional file-backed CPU mirrors before the GPU is initialised.
/// The caller must validate this absolute folder with `ensure_outside_repo`.
/// Only submission-owned two-sided copies use it; no file is imported by D3D12.
#[cfg(windows)]
pub fn cpu_mirror_files(folder: std::path::PathBuf) -> std::io::Result<()> {
    shadow::cpu_mirror_files(folder)
}
pub mod fence;
pub mod frame;
#[cfg(all(windows, feature = "diagnostics"))]
mod book;
#[cfg(windows)]
mod gpudetile;
#[cfg(windows)]
mod gpuskip;
#[cfg(windows)]
mod heap_marks;
#[cfg(windows)]
pub mod heap_hooks;
#[cfg(windows)]
mod host;
#[cfg(windows)]
pub use host::{settings_pad_capture, settings_pad_key};
/// Controller access to the in-process settings menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsPadMode {
    Off,
    MenuOnly,
    StickShortcut,
}

#[cfg(windows)]
pub fn settings_pad_mode() -> SettingsPadMode {
    static MODE: std::sync::OnceLock<SettingsPadMode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("DARNER_MENU_PAD").as_deref() {
        Ok("menu") => SettingsPadMode::MenuOnly,
        Ok("1") => SettingsPadMode::StickShortcut,
        _ => SettingsPadMode::Off,
    })
}
/// The F1 settings menu is shown (`host/menu.rs`): the title gets no keyboard meanwhile
/// (read by the input module).
pub static SETTINGS_MENU_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `DARNER_KEY_STICK_MENU` (0.1..1.0, default 0.5; 1 = the full push, as before): the factor for the stick values
/// that keys produce while a menu, the map or the pause screen is up (read by the input
/// module through [`key_stick_menu`]; F1's MAP KEY SPEED changes it live through
/// [`set_key_stick_menu`]). Holds f32 bits; 0 = not read from the environment yet.
static KEY_STICK_MENU_BITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The factor when the switch is unset or invalid: half a push, which one player found right
/// for the map and menus with keys (1.0 moved the selection too fast to stop on a point).
const KEY_STICK_MENU_DEFAULT: f32 = 0.5;

fn parse_key_stick_menu(v: Option<&str>) -> f32 {
    v.and_then(|s| s.trim().parse::<f32>().ok()).filter(|f| f.is_finite()).map_or(KEY_STICK_MENU_DEFAULT, |f| f.clamp(0.1, 1.0))
}

/// The live factor for key-driven sticks in menus (0.5 when unset or invalid).
pub fn key_stick_menu() -> f32 {
    use std::sync::atomic::Ordering::Relaxed;
    let bits = KEY_STICK_MENU_BITS.load(Relaxed);
    if bits != 0 {
        return f32::from_bits(bits);
    }
    let f = parse_key_stick_menu(std::env::var("DARNER_KEY_STICK_MENU").ok().as_deref());
    KEY_STICK_MENU_BITS.store(f.to_bits(), Relaxed);
    f
}

/// Sets the factor from a settings value (empty or invalid = 0.5).
pub fn set_key_stick_menu(value: &str) {
    let f = parse_key_stick_menu(Some(value));
    KEY_STICK_MENU_BITS.store(f.to_bits(), std::sync::atomic::Ordering::Relaxed);
}
/// Counts the times F1's KEY BINDINGS wrote the mouse and keyboard bindings file: the input
/// module reads the file again when it changes.
pub static MNK_BINDINGS_CHANGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Accumulated `WM_MOUSEWHEEL` delta (`WHEEL_DELTA = 120` per notch) while [`SETTINGS_MENU_OPEN`]
/// is true (pushed by the window procedure, drained by `host/menu.rs`).
pub static SETTINGS_MENU_WHEEL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// Accumulates a `WM_MOUSEWHEEL` delta for the F1 settings menu when it is open.
pub fn push_settings_menu_wheel(delta: i16) {
    if SETTINGS_MENU_OPEN.load(std::sync::atomic::Ordering::Relaxed) {
        SETTINGS_MENU_WHEEL.fetch_add(i32::from(delta), std::sync::atomic::Ordering::Relaxed);
    }
}

/// Drains whole wheel notches (`delta / 120`, keeping any sub-notch remainder) queued for the F1
/// settings menu. Positive values scroll up (away from the user); negative values scroll down.
pub fn take_settings_menu_wheel_notches() -> i32 {
    const WHEEL_DELTA: i32 = 120;
    let mut cur = SETTINGS_MENU_WHEEL.load(std::sync::atomic::Ordering::Relaxed);
    loop {
        let notches = cur / WHEEL_DELTA;
        if notches == 0 {
            return 0;
        }
        let rem = cur % WHEEL_DELTA;
        match SETTINGS_MENU_WHEEL.compare_exchange_weak(
            cur,
            rem,
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
        ) {
            Ok(_) => return notches,
            Err(actual) => cur = actual,
        }
    }
}
/// Hardware ray tracing (`DARNER_HW_RT=1`): DXR 1.1 structures for the
/// title's `XboxBvhBuilder` calls (`darner-hle`'s `xboxbvh` module).
#[cfg(windows)]
pub mod hwrt;
#[cfg(windows)]
mod indirect;
#[cfg(windows)]
mod hlsl;
mod mesh_rest;
#[cfg(windows)]
mod inplace;
pub(crate) mod gpu_owned;
/// The title's alias pool mapped uncommitted (`DARNER_ALIAS_ON_CARD=1`).
#[cfg(windows)]
pub mod alias_pool;
pub(crate) mod pagemap;
pub(crate) mod cardledger;
#[cfg(windows)]
mod pack;
#[cfg(windows)]
mod port;

#[cfg(windows)]
mod port_cbv;
#[cfg(windows)]
mod heap_twin;
/// For testing: no card memory the CPU maps (`DARNER_GPU_UPLOAD=0`), or a budget for it
/// (`DARNER_GPU_UPLOAD_MB`).
#[cfg(windows)]
mod barcap;
/// The title's announcements of graphics heap writes (`DARNER_HEAP_ANNOUNCE`), for the
/// heap's twin; told by `apps/darner`'s detours.
#[cfg(windows)]
pub mod heap_announce;
/// The title's large write-combined pool as card memory the CPU maps (`DARNER_REBAR_POOLS=1`);
/// `xmem` asks it for the pool.
#[cfg(windows)]
pub mod rebar_pool;
#[cfg(windows)]
mod marks;

/// The graphics heap of the build that runs (`darner-game`'s
/// `GraphicsHeap`), given before the title runs: with `DARNER_HEAP_TWIN=1`
/// the heap the title asks for with allocation type `kind` and `total` bytes
/// becomes private memory, and its bytes after `prefix` get a twin in the
/// card's memory (`heap_twin`). Without this, the switch does nothing.
#[cfg(windows)]
pub fn heap_twin_layout(total: usize, prefix: usize, kind: u32) {
    heap_twin::set_layout(heap_twin::Layout { total, prefix, kind });
}

/// With `DARNER_HEAP_TWIN=1` and the build's heap known: the allocation type
/// and size of the reservation `xmem` makes private memory (`None`: the
/// heap is reserved as always).
#[cfg(windows)]
pub fn heap_twin_wanted() -> Option<(u32, usize)> {
    heap_twin::wanted().map(|l| (l.kind, l.total))
}

/// The title's graphics heap is private memory the kernel watches at
/// `[at, at + len)` (`xmem`, [`heap_twin_wanted`]): its twin is made.
#[cfg(windows)]
pub fn title_heap_private(at: usize, len: usize) {
    heap_twin::heap_private(at, len);
}

/// `DARNER_CBV_ALIGN` (experimental, off by default): 0 nothing; 1 the
/// title's pool constant buffers at 256 bytes; 2 those and its per-view and
/// material constants. Only with `DARNER_HEAP_TWIN=1` (else 0, said once):
/// the buffers so placed are read where the title wrote them, in the heap's
/// twin.
#[cfg(windows)]
pub fn cbv_align_level() -> u32 {
    heap_twin::cbv_align_level()
}
#[cfg(windows)]
mod land;
pub mod list;
pub mod object;
pub mod pipeline;
#[cfg(windows)]
mod picked;
#[cfg(windows)]
mod pool;
/// The title's alias pool, whose buffers' host copies the card owns (`DARNER_POOL_OWNED=1`);
/// `xmem` tells it of the pool's reservation.
#[cfg(windows)]
pub mod poolheap;
/// A census of the title's memory pools (`DARNER_POOL_CENSUS=1`); `xmem` feeds it.
#[cfg(windows)]
pub mod poolcensus;
#[cfg(all(windows, feature = "diagnostics"))]
mod popwatch;
#[cfg(windows)]
pub mod procmem;
/// What holds the process's RAM, by owner (`DARNER_RAM_CENSUS=1`).
#[cfg(windows)]
pub mod ramcensus;
#[cfg(windows)]
mod primitive;
pub mod query;
pub mod queue;
#[cfg(windows)]
pub mod remote;
#[cfg(all(windows, any(feature = "diagnostics", feature = "record")))]
pub mod replay;
#[cfg(windows)]
mod residency;
#[cfg(windows)]
mod ramtrim;
mod fetchmem;
pub mod log_zip;
mod memguard;
mod compilemem;
pub mod resource;
pub mod save_share;
mod zip;
pub mod root;
#[cfg(windows)]
mod safecopy;
#[cfg(windows)]
mod mip_bias;
#[cfg(windows)]
mod sampler;
#[cfg(windows)]
mod sampled;
#[cfg(windows)]
pub mod shader_cache;
#[cfg(windows)]
mod memory;
#[cfg(windows)]
pub mod memcalls;
#[cfg(windows)]
mod pairmiss;
#[cfg(windows)]
pub mod stream_retire;
#[cfg(windows)]
pub mod stream_texture_trim;
/// Which stage makes streamed textures arrive late (`DARNER_STREAM_STAGES=1`).
pub mod stagetimes;
#[cfg(windows)]
pub mod touch_audit;
#[cfg(windows)]
mod shadow;
#[cfg(windows)]
mod tiles;
#[cfg(windows)]
mod texdiscard;
mod memhook;
#[cfg(windows)]
pub use texdiscard::{GiveUp as TextureGiveUp, Restore as TextureRestore, texture_discard_on, use_texture_discard};
#[cfg(windows)]
mod pagebuf;
pub mod page_backing;
#[cfg(windows)]
pub mod pager;
#[cfg(windows)]
pub mod pieces;
pub mod rootsize;
#[cfg(windows)]
mod sparse;
#[cfg(windows)]
pub(crate) mod pagenotes;
#[cfg(windows)]
#[cfg(windows)]
mod hotpages;
#[cfg(windows)]
mod winreads;
#[cfg(windows)]
mod winused;
pub mod signature;
#[cfg(windows)]
pub mod start_notice;
#[cfg(windows)]
pub mod streamline;
/// Descriptor tables the title says it filled (`DARNER_TABLEFILL=1`).
#[cfg(windows)]
pub mod tablefill;
/// A census of the title's transient pool (`DARNER_TRANSIENT_CENSUS=1`, logging only).
#[cfg(windows)]
pub mod transient_census;
/// A census of the buffer entries of the title's tables (`DARNER_TABLE_BUFFERS=census`, logging only).
#[cfg(windows)]
pub mod table_buffers;
/// The PC's card, memory and monitor, and the F1 settings picked from them.
#[cfg(windows)]
pub mod rig;
/// The F1 menu's rows, presets and settings file, for a launcher.
#[cfg(windows)]
pub mod settings;
pub mod title_window;
#[cfg(windows)]
pub mod upscale_fallback;
#[cfg(windows)]
mod sharpen;
mod stall;
mod switch;
/// Per-thread counts added up once per translated list (`crate::list::thin`).
mod tally;
#[cfg(windows)]
mod texheap;
/// Pages of the title's view heap tables and picks touch (`DARNER_REF_STATS=1`).
#[cfg(windows)]
pub mod viewpages;
mod hot;
// Also in builds with the `ab` feature alone (A/B in a release build). Public (hidden) so that
// `toggled!` and `asked_for!`, which reach `$crate::ab`, work in the crates that use darner-gpu.
#[cfg(all(windows, any(feature = "diagnostics", feature = "ab")))]
#[doc(hidden)]
pub mod ab;

/// Whether `switch` is on now, if `DARNER_AB` names it (switches another
/// crate reads, as `darner-hle` the title's processors).
#[cfg(all(windows, any(feature = "diagnostics", feature = "ab")))]
pub fn ab_pick(switch: &str) -> Option<bool> {
    ab::pick(switch)
}

/// `hook` is told each change of a switch `DARNER_AB` names, after it changed.
#[cfg(all(windows, any(feature = "diagnostics", feature = "ab")))]
pub fn ab_on_change(hook: fn(&str, bool)) {
    ab::on_change(hook);
}
#[cfg(windows)]
mod tdr;
#[cfg(windows)]
mod texture;
pub mod timeline;
#[cfg(windows)]
pub mod titlewrite;
#[cfg(windows)]
mod upload;
#[cfg(all(windows, feature = "diagnostics"))]
mod facewatch;
#[cfg(windows)]
mod watch;
mod askcost;
#[cfg(windows)]
mod askfast;
#[cfg(windows)]
mod askline;
#[cfg(windows)]
mod texback;
/// Texture copies we record, counted by site and cause (`DARNER_TEXCOPY_STATS=1`).
#[cfg(windows)]
mod texcopy;
/// Depth twin copies by direction and cause (`DARNER_TWIN_TRACE=1`).
#[cfg(windows)]
mod twintrace;
#[cfg(windows)]
mod readwatch;
#[cfg(windows)]
mod root_args;

#[cfg(windows)]
pub use host::on_failure;
/// The F3 stats panel or the F2 advisor is shown: the window shows the pointer meanwhile.
pub use host::panels_open;
/// Host HDR display luminance `[min, max, max_full_frame]` in nits when `DARNER_HDR=1`.
#[cfg(windows)]
pub use host::hdr_display_info;
#[cfg(not(windows))]
pub fn hdr_display_info() -> Option<[f32; 3]> {
    None
}
pub use host::log_defrag_counters;

/// Drops spare D3D12 upload scratch buffers to reclaim Windows committed memory.
/// Returns the bytes freed; call before retrying a failed [`VirtualAlloc(MEM_COMMIT)`].
#[cfg(windows)]
pub use host::trim_spare_chunks;
/// Reserves the address space for memory shaders read by address; call it
/// first thing, before the process's other allocations can fill [4 GiB, 2^37).
#[cfg(windows)]
pub use upload::reserve_space as reserve_upload_space;

/// Whether `switch` is on now, if it is one of those `DARNER_AB` turns on and
/// off while the title runs (`ab`).
#[cfg(all(windows, any(feature = "diagnostics", feature = "ab")))]
pub fn switched(switch: &str) -> Option<bool> {
    ab::pick(switch)
}

/// What the frame is at (`copystat::phase`), for the sampling profiler.
#[cfg(all(windows, feature = "diagnostics"))]
pub fn frame_phase() -> u32 {
    copystat::phase()
}

/// For a run of the title, not for the tools: the process on the cores with the larger
/// last-level cache, where a processor has them on one half (`DARNER_CACHE_CORES`).
#[cfg(windows)]
pub fn place_process() {
    cores::place_process();
    // (`DARNER_PROCESS_CORES`: before the title's threads start.)
    cores::machine::place_process_cores();
}

/// Has `start` run by each of our threads that does a frame's work as it
/// starts (`DARNER_CORES=fast` binds them beside the title's threads).
#[cfg(windows)]
pub fn on_frame_thread(start: fn()) {
    cores::on_frame_thread(start);
}

#[cfg(windows)]
pub use cores::machine::TitleWorker;

/// The title's recording threads by the machine's rule (8 from 8 work units, 6 from 6, else
/// `None`: the title's own), and the work units; `None` where the machine is not known.
#[cfg(windows)]
pub fn recording_threads_rule() -> Option<(Option<usize>, usize)> {
    cores::machine::usable().map(|u| (u.recording(), u.units()))
}

/// `DARNER_TITLE_CORES=workers`: reads the efficiency cores the game's worker threads are
/// given one each and says so in one line (`mask`: the console processors a worker asks
/// for, as text); whether any worker will be placed.
#[cfg(windows)]
pub fn title_workers_start(mask: &str) -> bool {
    cores::machine::title_workers_start(mask)
}

/// `DARNER_TITLE_CORES=workers`: the game's thread `thread` (id `tid`), which asked for the
/// worker mask, alone on the next free worker core (CPU sets only).
#[cfg(windows)]
pub fn place_title_worker(thread: *mut std::ffi::c_void, tid: u32) -> TitleWorker {
    cores::machine::place_title_worker(thread, tid)
}

/// For a thread of another crate below the frame's in priority (DirectStorage's): on the
/// half the process was not placed on ([`place_process`]); nothing where it was not.
#[cfg(windows)]
pub fn keep_off_the_frames_cores(what: &str) {
    cores::keep_off_the_frames_cores(what);
}

/// The logical processors [`keep_off_the_frames_cores`] leaves a thread on.
pub fn off_the_frames_cores() -> usize {
    #[cfg(windows)]
    {
        cores::off_the_frames_cores()
    }
    #[cfg(not(windows))]
    {
        std::thread::available_parallelism().map_or(4, |n| n.get())
    }
}

/// Frames the title has begun (its frame waits that ended), for logs.
pub fn frames_begun() -> u64 {
    frame::current()
}

/// When the first frame of 500 draws or more was presented: the world, past
/// the menus and loading screens (the same test as `DARNER_CAPTURE_WORLD`).
/// Scripted keys count from it with `DARNER_KEYS_FROM=world`.
pub fn world_since() -> Option<std::time::Instant> {
    WORLD_SINCE.get().copied()
}

static WORLD_SINCE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// At a present: the draws run on the host so far.
#[cfg(windows)]
pub(crate) fn world_frame(drawn: u64) {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static LAST: AtomicU64 = AtomicU64::new(0);
    let before = LAST.swap(drawn, Relaxed);
    // `DARNER_FRAME_INTERVAL_DRAWS`: the clock by the frame's draws.
    crate::frame::frame_drew(drawn.saturating_sub(before));
    if WORLD_SINCE.get().is_none() && world_reached(before, drawn) && WORLD_SINCE.set(std::time::Instant::now()).is_ok() {
        tracing::info!(frames = frames_begun(), "the world: the first frame of 500 draws or more");
    }
}

/// Whether a frame that ran the draws from `before` to `drawn` is one of the world's.
fn world_reached(before: u64, drawn: u64) -> bool {
    drawn.saturating_sub(before) >= 500
}

#[cfg(windows)]
pub use inplace::{title_memory_freeing, title_memory_section, title_memory_section_committed, title_memory_section_gone, title_memory_view};
#[cfg(windows)]
pub use shadow::{
    title_memory_gpu_readonly, title_memory_gpu_writable, title_memory_protection, title_memory_write_combined,
};
#[cfg(windows)]
pub use watch::{
    SoftViews, kernel_writing, soft_view_guards, title_memory_allocated, title_memory_card_owned, title_memory_freed, title_memory_made_real,
    title_memory_by_range, title_memory_freed_gathered, title_memory_notes_gathered, title_memory_reading, title_memory_reading_of, title_memory_reading_of_now,
    title_memory_remapped, title_memory_remapping, title_memory_remapping_of, title_memory_splitting, title_memory_unmapping,
    title_memory_written, title_placeholder_reserved, use_lazy_views, use_soft_views,
    stream_written as stream_memory_written, writing as kernel_will_write, Remapping,
};

#[doc(hidden)]
pub use watch::set_range_lock;

#[cfg(test)]
mod world_tests {
    #[test]
    fn a_frame_of_500_draws_is_the_world() {
        assert!(!super::world_reached(0, 499));
        assert!(super::world_reached(0, 500));
        assert!(super::world_reached(10_000, 10_600));
        // A counter that went back (never expected) is not a world frame.
        assert!(!super::world_reached(10_000, 20));
    }
}

#[cfg(test)]
mod key_stick_menu_tests {
    use super::parse_key_stick_menu;

    #[test]
    fn unset_or_invalid_is_half_a_push() {
        assert_eq!(parse_key_stick_menu(None), 0.5);
        assert_eq!(parse_key_stick_menu(Some("")), 0.5);
        assert_eq!(parse_key_stick_menu(Some("fast")), 0.5);
        assert_eq!(parse_key_stick_menu(Some("NaN")), 0.5);
    }

    #[test]
    fn set_values_are_kept_within_bounds() {
        assert_eq!(parse_key_stick_menu(Some("1")), 1.0);
        assert_eq!(parse_key_stick_menu(Some(" 0.25 ")), 0.25);
        assert_eq!(parse_key_stick_menu(Some("0")), 0.1);
        assert_eq!(parse_key_stick_menu(Some("7")), 1.0);
    }
}
