//! `DARNER_PORT_PROFILE=1` (off by default): a start with the switches that make Darner run as the
//! port source runs by default (`reference/port-source/`), for comparing the two. Given in the
//! settings file, with `--set` or in the environment (a kept variable, `play::KEPT`).
//!
//! The profile is a layer over play's built-in defaults (`play::SETTINGS` and what `settings`
//! works out from the rows): a switch the player set in the settings file or with `--set` stays
//! as they set it. Every switch here, the port source's code it matches, and what is left out and
//! why, is in `docs/port-profile.md`; that table and [`SWITCHES`] are kept together.
//!
//! Left out on purpose (`docs/port-profile.md`, "Held out"): `DARNER_PORTED_HOOKS` (it brings the
//! port source's stream pager, which is `DARNER_STREAM_ARENA`'s question), `DARNER_STREAM_ARENA`,
//! `DARNER_INPLACE_VIEW` (D3D12 refuses tiles on title memory), `DARNER_ALIAS_ON_CARD` and
//! `DARNER_WC_ON_DEMAND` (bench crashes).

use std::collections::BTreeMap;

/// The switch.
pub(crate) const PORT_PROFILE: &str = "DARNER_PORT_PROFILE";

/// The profile's fixed switches and values (the port source's default behaviour on Windows).
pub(crate) const SWITCHES: &[(&str, &str)] = &[
    // ---- Memory and card resources
    // Windows in card memory the CPU maps (GPU_UPLOAD heap), up to 4096 MB, while the card's use
    // stays under its 80 % line, as the port source's `WINDOW_MAPPED_MOST` with `may_place`.
    ("DARNER_WINDOWS_BAR_MB", "4096"),
    // Left out after bench runs (2026-12-07): `DARNER_ALIAS_ON_CARD` was on in every run that
    // crashed a few minutes into the route and off in the runs that did not; `DARNER_WC_ON_DEMAND`
    // saved nothing (the title takes 2048 of the heap's 2199 MB at once) and was on in those
    // crashes too.
    // Streamed texture pages given back once on the card (with the guards' take-back), mips kept
    // on the card only under the port source's kept-mip cap.
    ("DARNER_TEX_DISCARD", "1"),
    ("DARNER_PORTED_CARD_ONLY_MIPS", "1"),
    // The port source's mip streaming (`crate::mips`, installed with the stream arena): the
    // title's stream pool committed as handed out; card-only mips above then stays off.
    ("DARNER_STREAM_ARENA", "1"),
    // Idle windows let go after the port source's 10 s (2-5 s when RAM or the card is short),
    // and no new card copies while the PC has under 768 MB of RAM free.
    ("DARNER_PORTED_WINDOW_IDLE_MS", "10000"),
    ("DARNER_PORTED_RAM_FLOOR_MB", "768"),
    // Page-buffer tiles over title memory the title freed are given back (every 60 frames).
    ("DARNER_PAGE_BUFFERS_TRIM", "1"),
    // Host textures placed in 64 MiB heaps (D3D12 Memory Allocator), grown by the port's rule.
    ("DARNER_TEXHEAP", "1"),
    ("DARNER_PORTED_TEXHEAP_GROW", "1"),
    // Kept snapshot buffers capped at 64 MiB.
    ("DARNER_PORTED_SNAPSHOT_CAP", "1"),
    // No copies in the first 64 KiB of title memory.
    ("DARNER_PORTED_NULL_PAGE", "1"),
    // ---- Submission, lists and queues
    ("DARNER_HEAP_FEED", "1"),
    ("DARNER_SHARED_ALLOCATORS", "1"),
    ("DARNER_LIST_REUSE", "1"),
    ("DARNER_PORTED_SPARE_STATES", "1"),
    ("DARNER_PORTED_WAIT_MASK", "1"),
    ("DARNER_PORTED_VALUE_WATCH", "1"),
    ("DARNER_PORTED_QUERIES", "1"),
    ("DARNER_PORTED_STORE_RUNS", "1"),
    ("DARNER_PORTED_RECORD_STRIPES", "1"),
    ("DARNER_COMPUTE_QUEUE", "1"),
    ("DARNER_INDIRECT_DIRECT", "1"),
    ("DARNER_PORTED_SPLIT", "1"),
    ("DARNER_TABLEFILL", "1"),
    // The title records its render phases on 8 threads.
    ("DARNER_RECORD_THREADS", "8"),
    // ---- Views
    ("DARNER_PORTED_A8_FAMILY", "1"),
    ("DARNER_PORTED_CLAMP_ELEMENTS", "1"),
    ("DARNER_PORTED_FIRST_MIP_VIEWS", "1"),
    ("DARNER_PORTED_IN_TEXTURE", "1"),
    ("DARNER_PORTED_NULL_CHANNELS", "1"),
    ("DARNER_PORTED_PADDED_EXTENT", "1"),
    ("DARNER_PORTED_SAMPLER_PAD", "1"),
    ("DARNER_PORTED_TYPED_STORES", "1"),
    ("DARNER_PORTED_TYPELESS_FLOAT", "1"),
    // ---- Pipelines
    ("DARNER_PORTED_STREAM_REJECT", "1"),
    // The title held at its menu while the first pipelines are made.
    ("DARNER_PORTED_HOLD", "1"),
    // Pipeline workers below normal priority, not lowest.
    ("DARNER_PIPELINE_LOWEST", "0"),
    // ---- Shaders (all in the shader cache key: a first start translates again)
    ("DARNER_PORTED_SHADERS", "1"),
    ("DARNER_PORTED_ANISO_LINEAR_MIP", "1"),
    ("DARNER_PORTED_BOUND_OFFSETS", "1"),
    ("DARNER_PORTED_BY_HASH", "1"),
    ("DARNER_PORTED_CORNER_BITS", "1"),
    ("DARNER_PORTED_COUNTED_LOOPS", "1"),
    ("DARNER_PORTED_FIXED", "1"),
    ("DARNER_PORTED_FLAT_GROUP", "1"),
    ("DARNER_PORTED_HALF_VIEWS", "1"),
    ("DARNER_PORTED_LIVE_EDGES", "1"),
    ("DARNER_PORTED_LIVE_QUADS", "1"),
    ("DARNER_PORTED_LOCAL_AS_IS", "1"),
    ("DARNER_PORTED_MASK_HIGH", "1"),
    ("DARNER_PORTED_MEET_FREE", "1"),
    ("DARNER_PORTED_PSV_INTERP", "1"),
    ("DARNER_PORTED_REORDERED_BOOLS", "1"),
    ("DARNER_PORTED_SINGLE_LATCHES", "1"),
    ("DARNER_PORTED_SITES", "1"),
    ("DARNER_PORTED_STALL_GUARD", "1"),
    ("DARNER_PORTED_UNREAD_DESCRIPTORS", "1"),
    // On AMD cards only: the breakable-glass pre-pass is left out.
    ("DARNER_PORTED_AMD_GLASS_SKIP", "1"),
    // ---- DirectStorage
    ("DARNER_DSTORAGE_CACHE", "1"),
    ("DARNER_PORTED_STORE_IO", "1"),
    ("DARNER_PORTED_WORKERS", "1"),
    ("DARNER_PORTED_STAGING_MB", "32"),
    ("DARNER_PORTED_STAGING_CHARGE", "1"),
    ("DARNER_PORTED_PLAIN_BESIDE", "1"),
    ("DARNER_PORTED_BCPACK_TAIL", "1"),
    ("DARNER_PORTED_TAIL_SWIZZLE", "1"),
    // ---- Runtime, threads and watchdog
    ("DARNER_PORTED_CONSOLE_INSN", "1"),
    ("DARNER_PORTED_TLS_ATEXIT", "1"),
    ("DARNER_PORTED_FRAMEWAITS", "1"),
    ("DARNER_PORTED_IME_DETACH", "1"),
    ("DARNER_PORTED_CORES_DEFAULT", "1"),
    ("DARNER_PORTED_CORES_ONE_L3", "1"),
    ("DARNER_PORTED_STALL_S", "20"),
    // The title's 30 s watchdog left running, and fed while pipelines are waited for.
    // DARNER_TITLE_WATCHDOG left out: the title's watchdog ended the game during long shader builds in play.
    ("DARNER_PORTED_WATCHDOG_FEED", "1"),
    // ---- Audio
    ("DARNER_PORTED_XMA_SCHEDULE", "1"),
    ("DARNER_PORTED_DSP_CONVOLVE", "1"),
    // ---- Input
    // The ported input switches (DARNER_PORTED_INPUT, _RUMBLE, _SDL, _XINPUT_SLOTS,
    // _DS_DECODE) are left out: with them on, the controller did not work in play.
    // ---- Start
    ("DARNER_PORTED_MODS", "1"),
    ("DARNER_PORTED_ADVISOR", "1"),
];

/// Sizes the port source raises the title's pools to: a size play already made bigger (the
/// Series X's 4K DLAA start) is kept.
const SIZES: &[(&str, u64)] = &[
    // The write-combined heap: 0xF000_0000 bytes, the most its allocator's u32 offsets hold.
    ("DARNER_RT_HEAP_MB", 3840),
];

/// Series X only: the alias (scene) pool of 0x8000 pages of 64 KiB, 2 GiB (Darner makes the
/// Series S's no bigger than the Series X's stock one).
const SERIES_X_SIZES: &[(&str, u64)] = &[("DARNER_SCENE_POOL_MB", 2048)];

/// Whether the profile is asked for: the last word of `--set`, else the settings file, else the
/// environment.
pub(crate) fn wanted(
    menu: &[(String, String)],
    more: &[String],
    environment: Option<&str>,
) -> bool {
    let set = more
        .iter()
        .rev()
        .filter_map(|m| m.split_once('='))
        .find(|(k, _)| k.trim() == PORT_PROFILE)
        .map(|(_, v)| v.trim());
    let file = menu
        .iter()
        .rev()
        .find(|(k, _)| k == PORT_PROFILE)
        .map(|(_, v)| v.trim());
    set.or(file).or(environment.map(str::trim)) == Some("1")
}

/// The port source's pipeline workers for a PC (`default_workers_for`): three quarters of the
/// logical processors (2 to 24), at most 4 up to 16 GiB of RAM, 6 up to 24, 12 up to 32, 16 up
/// to 64 and 24 above (8 when the RAM is not known). `ram_gib` is rounded down, as the port
/// source reads it (a 32 GB PC reports 31).
pub(crate) fn pipeline_workers(logical: usize, ram_gib: Option<u64>) -> usize {
    let cap = match ram_gib {
        Some(gb) if gb <= 16 => 4,
        Some(gb) if gb <= 24 => 6,
        Some(gb) if gb <= 32 => 12,
        Some(gb) if gb <= 64 => 16,
        Some(_) => 24,
        None => 8,
    };
    (logical * 3 / 4).clamp(2, 24).min(cap).max(2)
}

/// The PC's physical memory in GiB, rounded down.
#[cfg(windows)]
fn ram_gib() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: a sized structure of ours.
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0 && status.ullTotalPhys > 0)
        .then(|| status.ullTotalPhys >> 30)
}

#[cfg(not(windows))]
fn ram_gib() -> Option<u64> {
    None
}

/// What the PC is, for [`apply`].
pub(crate) struct Machine {
    pub(crate) logical: usize,
    pub(crate) ram_gib: Option<u64>,
}

impl Machine {
    pub(crate) fn this() -> Self {
        Self {
            logical: std::thread::available_parallelism().map_or(4, |n| n.get()),
            ram_gib: ram_gib(),
        }
    }
}

/// Puts the profile into `s` (the start's settings, built-in defaults, rows and `--set` already
/// in): every switch of it the player did not set in the settings file (`menu`) or with `--set`
/// (`more`). `reflex_theirs`: the player chose Reflex (a row, `--set` or `--reflex` other than
/// off); `streamline`: the folder Reflex runs from, if any. Returns the switches left as the
/// player set them.
pub(crate) fn apply(
    s: &mut BTreeMap<String, String>,
    menu: &[(String, String)],
    more: &[String],
    series_s: bool,
    reflex_theirs: bool,
    streamline: Option<&std::path::Path>,
    machine: &Machine,
) -> Vec<&'static str> {
    let theirs = |key: &str| {
        menu.iter().any(|(k, _)| k == key)
            || more
                .iter()
                .filter_map(|m| m.split_once('='))
                .any(|(k, _)| k.trim() == key)
    };
    let mut kept = Vec::new();
    let mut put = |s: &mut BTreeMap<String, String>, key: &'static str, value: String| {
        if theirs(key) {
            kept.push(key);
        } else {
            s.insert(key.to_owned(), value);
        }
    };
    for (key, value) in SWITCHES {
        put(s, key, (*value).to_owned());
    }
    let sizes = SIZES
        .iter()
        .chain(if series_s { &[][..] } else { SERIES_X_SIZES });
    for (key, mb) in sizes {
        let already = s
            .get(*key)
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0);
        put(s, key, already.max(*mb).to_string());
    }
    put(
        s,
        "DARNER_PIPELINE_WORKERS",
        pipeline_workers(machine.logical, machine.ram_gib).to_string(),
    );
    // NVIDIA Reflex on, as the port source's default; Darner's Reflex runs through Streamline.
    if let Some(dir) = streamline
        && !reflex_theirs
    {
        s.insert("DARNER_REFLEX".to_owned(), "on".to_owned());
        s.entry("DARNER_STREAMLINE_DIR".to_owned())
            .or_insert_with(|| dir.to_string_lossy().into_owned());
    }
    s.insert(PORT_PROFILE.to_owned(), "1".to_owned());
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pc() -> Machine {
        Machine {
            logical: 16,
            ram_gib: Some(31),
        }
    }

    #[test]
    fn asked_by_set_file_or_environment_last_word_first() {
        let file = vec![(PORT_PROFILE.to_owned(), "1".to_owned())];
        assert!(wanted(&file, &[], None));
        assert!(wanted(&[], &[format!("{PORT_PROFILE}=1")], None));
        assert!(wanted(&[], &[], Some("1")));
        assert!(!wanted(&file, &[format!("{PORT_PROFILE}=0")], None));
        assert!(!wanted(&[], &[], None));
        assert!(!wanted(&[], &[], Some("0")));
    }

    #[test]
    fn every_switch_set_unless_the_player_set_it() {
        let menu = vec![("DARNER_PORTED_HOLD".to_owned(), "0".to_owned())];
        let more = vec!["DARNER_WINDOWS_BAR_MB=0".to_owned()];
        let mut s = BTreeMap::new();
        s.insert("DARNER_PORTED_HOLD".to_owned(), "0".to_owned());
        s.insert("DARNER_WINDOWS_BAR_MB".to_owned(), "0".to_owned());
        let kept = apply(&mut s, &menu, &more, false, false, None, &pc());
        assert_eq!(kept, ["DARNER_WINDOWS_BAR_MB", "DARNER_PORTED_HOLD"]);
        assert_eq!(s["DARNER_PORTED_HOLD"], "0");
        assert_eq!(s["DARNER_WINDOWS_BAR_MB"], "0");
        assert_eq!(s["DARNER_PORTED_SHADERS"], "1");
        assert_eq!(s["DARNER_PORTED_WATCHDOG_FEED"], "1");
        assert_eq!(s["DARNER_RT_HEAP_MB"], "3840");
        assert_eq!(s["DARNER_SCENE_POOL_MB"], "2048");
        assert_eq!(s["DARNER_PIPELINE_WORKERS"], "12");
        assert_eq!(s[PORT_PROFILE], "1");
        assert!(!s.contains_key("DARNER_REFLEX"), "no Streamline: no Reflex");
    }

    #[test]
    fn held_out_switches_are_not_in_the_profile() {
        for held in [
            "DARNER_PORTED_HOOKS",
            "DARNER_ALIAS_ON_CARD",
            "DARNER_INPLACE_VIEW",
            "DARNER_KEPT_MIPS_MB",
            "DARNER_KEEP_FREED",
            "DARNER_CARD_WINDOWS_IDLE_MS",
            "DARNER_HOST_RAM_FLOOR_MB",
            "DARNER_PORTED_OWNED",
            "DARNER_PORTED_SLOT_TABLES",
            "DARNER_PORTED_VIEW_SHIFTS",
            "DARNER_PORTED_SHADER_REPLACE",
        ] {
            assert!(SWITCHES.iter().all(|(k, _)| *k != held), "{held}");
        }
        let mut names: Vec<_> = SWITCHES.iter().map(|(k, _)| *k).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), SWITCHES.len(), "a switch twice");
    }

    #[test]
    fn bigger_pools_play_made_stay_and_series_s_keeps_its_scene_pool() {
        let mut s = BTreeMap::new();
        s.insert("DARNER_RT_HEAP_MB".to_owned(), "8000".to_owned());
        s.insert("DARNER_SCENE_POOL_MB".to_owned(), "1600".to_owned());
        apply(&mut s, &[], &[], false, false, None, &pc());
        assert_eq!(s["DARNER_RT_HEAP_MB"], "8000");
        assert_eq!(s["DARNER_SCENE_POOL_MB"], "2048");
        let mut s = BTreeMap::new();
        apply(&mut s, &[], &[], true, false, None, &pc());
        assert!(!s.contains_key("DARNER_SCENE_POOL_MB"));
        assert_eq!(s["DARNER_RT_HEAP_MB"], "3840");
    }

    #[test]
    fn reflex_on_with_streamline_unless_the_player_chose() {
        let dir = std::path::Path::new("sl");
        let mut s = BTreeMap::new();
        apply(&mut s, &[], &[], false, false, Some(dir), &pc());
        assert_eq!(s["DARNER_REFLEX"], "on");
        assert_eq!(s["DARNER_STREAMLINE_DIR"], "sl");
        let mut s = BTreeMap::new();
        apply(&mut s, &[], &[], false, true, Some(dir), &pc());
        assert!(!s.contains_key("DARNER_REFLEX"));
    }

    #[test]
    fn pipeline_workers_as_the_port_source_counts() {
        assert_eq!(pipeline_workers(16, Some(31)), 12);
        assert_eq!(pipeline_workers(32, Some(63)), 16);
        assert_eq!(pipeline_workers(12, Some(15)), 4);
        assert_eq!(pipeline_workers(2, Some(128)), 2);
        assert_eq!(pipeline_workers(64, None), 8);
        assert_eq!(pipeline_workers(64, Some(128)), 24);
    }
}
