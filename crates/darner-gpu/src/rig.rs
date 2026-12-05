//! Settings picked from the PC: what the card, memory and monitor are ([`detect`]), the tier
//! that follows from the card's video memory budget and the caps on it, and the F1 preset and
//! rows that tier starts from ([`recommend`]), each choice with its reason. `scripts\play-rig.ps1`'s
//! rules, ported, mapped onto the F1 menu's own presets and rows (`crate::settings`): no switch
//! here is new, and the player's own choices win ([`to_write`]).
//!
//! The picks are only a base: written once ([`to_write`] with [`Fill::Unset`]) with a mark of what
//! was written ([`AUTO_KEY`]), after which every row is the player's and nothing re-applies them;
//! running auto-detect again ([`Fill::All`]) replaces them and names each change ([`changes`]).
//! [`origin`] tells a launcher which rows are still auto and which the player changed.
//!
//! The decisions are plain functions of a [`Hardware`], so they are tested with made-up PCs.
//!
//! Tiers, by the DXGI local budget (what Windows lets the game use, about 93 % of the card's
//! own memory; an "8 GB" card shows 7.2-7.5 GB, so the cut-offs sit below the sizes cards
//! are sold by):
//!
//! | Tier | Budget | Starts from | Basis |
//! |---|---|---|---|
//! | 0 | under 5.5 GB | ULTRA PERFORMANCE rows at 640x360, DLSS Ultra Performance | player reports (4-6 GB laptops, 9-20 fps) |
//! | 1 | 5.5 to 9 GB | LOW (Series S, 960x540, DLSS Performance) | **measured**: an RTX 2070 SUPER 8 GB, ReBAR off; player reports agree (10-22 fps) |
//! | 2 | 9 to 14 GB | MEDIUM (Series S, 1280x720, DLSS Quality) | player reports: Series X crashed at boot on a 12 GB card and hung near budget on another |
//! | 3 | 14 to 20 GB | play-rig's picks: Series X, 2560x1440 native, DLSS Quality | play-rig (one RTX 4080 16 GB, two runs) and player reports |
//! | 4 | 20 GB and more | MAX rows, 4K only on a 4K monitor | a guess (four player reports) |
//!
//! Only tier 1 rests on our own measured runs. "Player reports" are fps numbers players posted
//! on the project's chat server in December 2026 (their claims; no logs read), not measurements.
//!
//! Caps on the tier (player reports, Dec 2026): 16 GB of memory or less -> at most tier 1
//! (those PCs sat near 10 fps and crashed in the city, whatever the card); RTX 20/30 and cards
//! without DLSS -> at most tier 2 (fps follows the generation more than the memory: a 24 GB
//! RTX 3090 ran like an 8 GB card); a laptop card -> at most tier 1.
//!
//! After the tier: a card without DLSS (AMD, Intel, a GTX) plays Series S at 1280x720 with a
//! 1920x1080 picture (other sizes need DLSS; Series S without DLSS above 1080p stops at boot).
//! Ray tracing is never picked (it crashed with "device removed" on nearly every card class that
//! tried it). DLSS frame generation 2x only on an RTX 40 or later with GPU scheduling on and
//! tier 2 or more (under 9 GB its room starves the textures); RTX 20/30 leave it off (FSR 3
//! and the MFG Unlocker mod stay opt-ins in F1). A 100 Hz or faster monitor: no frame cap.

use crate::settings;

/// PCI vendor ids.
pub const NVIDIA: u32 = 0x10DE;
pub const AMD: u32 = 0x1002;
pub const INTEL: u32 = 0x8086;

/// The card the game runs on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Gpu {
    /// Its full name as Windows gives it ("NVIDIA GeForce RTX 2070 SUPER").
    pub name: String,
    /// The PCI vendor id ([`NVIDIA`], [`AMD`], [`INTEL`]).
    pub vendor_id: u32,
    /// The PCI device id (to find the same card in Vulkan: [`bar_check`]).
    pub device_id: u32,
    /// Its own memory in MB (`DedicatedVideoMemory`).
    pub dedicated_mb: u64,
    /// Windows' budget for its own memory now, in MB (`QueryVideoMemoryInfo`, local); `None`
    /// when not asked.
    pub budget_mb: Option<u64>,
}

impl Gpu {
    /// The maker, by the vendor id.
    pub fn vendor(&self) -> &'static str {
        match self.vendor_id {
            NVIDIA => "NVIDIA",
            AMD => "AMD",
            INTEL => "Intel",
            _ => "other",
        }
    }

    /// An NVIDIA RTX card's generation (20, 30, 40, 50) and whether it is a workstation card
    /// (`streamline::rtx_generation`, which reads workstation names too).
    pub fn rtx(&self) -> Option<(u32, bool)> {
        if self.vendor_id != NVIDIA {
            return None;
        }
        crate::streamline::rtx_generation(&self.name)
    }

    /// A laptop's card ("... Laptop GPU"): kept lower, as 8 GB laptops capped near 6.6 GB.
    pub fn laptop(&self) -> bool {
        self.name.to_ascii_lowercase().contains("laptop")
    }

    /// The budget, or when unknown play-rig's estimate from the card's own memory (93.3 %).
    pub fn budget_or_estimate(&self) -> (u64, bool) {
        match self.budget_mb {
            Some(b) => (b, true),
            None => (self.dedicated_mb * 933 / 1000, false),
        }
    }
}

/// Whether the card's memory is mapped through a Resizable BAR: the window the CPU can write
/// into video memory through is larger than the old 256 MB ([`bar_of`], from Vulkan's memory
/// heaps: [`bar_check`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResizableBar {
    On,
    Off,
    /// Not checked, or the check failed ([`Hardware::rebar_why`] says why).
    #[default]
    Unknown,
}

/// The old BAR's size: a window of this much or less is not a Resizable BAR.
pub const BAR_SMALL_MB: u64 = 256;

/// Vulkan's memory flags [`bar_of`] reads (`VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT`,
/// `VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT`).
pub const VK_DEVICE_LOCAL: u32 = 1;
pub const VK_HOST_VISIBLE: u32 = 2;

/// The Resizable BAR state from a card's Vulkan memory types, each as (property flags, size in
/// bytes of its heap), and its own memory `vram_mb`: on when memory that is both in video memory
/// and writable by the CPU sits in a heap larger than [`BAR_SMALL_MB`], with the window's size
/// ("full" from 90 % of the card's memory on); off when that heap is 256 MB or smaller, or there
/// is none.
pub fn bar_of(types: &[(u32, u64)], vram_mb: u64) -> (ResizableBar, String) {
    let both = VK_DEVICE_LOCAL | VK_HOST_VISIBLE;
    let window_mb = types
        .iter()
        .filter(|(flags, _)| flags & both == both)
        .map(|(_, size)| size >> 20)
        .max();
    match window_mb {
        Some(mb) if mb > BAR_SMALL_MB => {
            let full = vram_mb > 0 && mb * 10 >= vram_mb * 9;
            let size = if full { "full" } else { "partial" };
            (
                ResizableBar::On,
                format!("CPU window into video memory {mb} MB ({size}; Vulkan)"),
            )
        }
        Some(mb) => (
            ResizableBar::Off,
            format!("CPU window into video memory {mb} MB, the old size (Vulkan)"),
        ),
        None => (
            ResizableBar::Off,
            "no video memory the CPU can write to (Vulkan)".to_owned(),
        ),
    }
}

/// The first Windows build with GPU upload heaps (D3D12's write-combined video memory the CPU
/// writes into directly; Agility SDK 1.613 post,
/// <https://devblogs.microsoft.com/directx/agility-sdk-1-613-0/>).
pub const UPLOAD_HEAP_BUILD: u32 = 26080;

/// Whether the game can use GPU upload heaps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadHeaps {
    Yes,
    No,
    Unknown,
}

/// [`UploadHeaps`] from the Windows `build` and the Resizable BAR state, and why: a build
/// before [`UPLOAD_HEAP_BUILD`] lacks them whatever the BIOS says; on a new enough build they
/// need a Resizable BAR (and a driver that offers them, which only a D3D12 device can tell; not
/// asked here).
pub fn upload_heaps(build: Option<u32>, bar: ResizableBar) -> (UploadHeaps, String) {
    match (build, bar) {
        (None, _) => (
            UploadHeaps::Unknown,
            "the Windows build is not known".to_owned(),
        ),
        (Some(b), _) if b < UPLOAD_HEAP_BUILD => (
            UploadHeaps::No,
            format!(
                "this Windows build ({b}) is too old for GPU upload heaps (they need {UPLOAD_HEAP_BUILD})"
            ),
        ),
        (Some(b), ResizableBar::On) => (
            UploadHeaps::Yes,
            format!("Windows build {b} and a Resizable BAR (the driver decides too)"),
        ),
        (Some(b), ResizableBar::Off) => (
            UploadHeaps::No,
            format!("Windows build {b} has them, but they need a Resizable BAR"),
        ),
        (Some(b), ResizableBar::Unknown) => (
            UploadHeaps::Unknown,
            format!("Windows build {b} has them; the Resizable BAR is not known"),
        ),
    }
}

/// The main monitor's mode now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Monitor {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

/// What [`recommend`] decides from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hardware {
    /// The card the game runs on (`DARNER_ADAPTER`, else the one the monitor is on, else the
    /// one with the most memory: `darner_shader::emit::host::hardware_adapter`).
    pub gpu: Option<Gpu>,
    pub rebar: ResizableBar,
    /// How [`Hardware::rebar`] was found, or why it is not known.
    pub rebar_why: String,
    /// The Windows build (`CurrentBuildNumber`), for [`upload_heaps`].
    pub windows_build: Option<u32>,
    /// The PC's memory in MB.
    pub ram_mb: u64,
    /// The commit limit (memory and page files) and what is left of it now, in MB.
    pub commit_limit_mb: u64,
    pub commit_free_mb: u64,
    /// Hardware-accelerated GPU scheduling ([`hags`]), which DLSS frame generation needs.
    pub hags: Option<bool>,
    pub monitor: Option<Monitor>,
}

/// A tier (see the module's table).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    T0,
    T1,
    T2,
    T3,
    T4,
}

impl Tier {
    /// The tier of a budget in MB.
    pub fn of_budget(mb: u64) -> Tier {
        match mb {
            0..5_500 => Tier::T0,
            5_500..9_000 => Tier::T1,
            9_000..14_000 => Tier::T2,
            14_000..20_000 => Tier::T3,
            _ => Tier::T4,
        }
    }

    pub fn number(self) -> u8 {
        self as u8
    }

    /// Its budgets, in words.
    pub fn range(self) -> &'static str {
        match self {
            Tier::T0 => "under 5.5 GB",
            Tier::T1 => "5.5 to 9 GB",
            Tier::T2 => "9 to 14 GB",
            Tier::T3 => "14 to 20 GB",
            Tier::T4 => "20 GB and more",
        }
    }

    /// The F1 preset it starts from.
    pub fn base_preset(self) -> &'static str {
        match self {
            Tier::T0 => "ultra",
            Tier::T1 => "low",
            Tier::T2 => "medium",
            Tier::T3 => "veryhigh",
            Tier::T4 => "max",
        }
    }

    /// Whether its pick rests on our own measured runs (only tier 1's does).
    pub fn measured(self) -> bool {
        self == Tier::T1
    }

    /// What its pick rests on.
    pub fn basis(self) -> &'static str {
        match self {
            Tier::T0 => "player reports, Dec 2026, not measured",
            Tier::T1 => "measured on an 8 GB RTX 2070 SUPER; player reports, Dec 2026, agree",
            Tier::T2 => "player reports, Dec 2026, not measured",
            Tier::T3 => {
                "play-rig's picks (two runs on an RTX 4080 16 GB) and player reports, Dec 2026"
            }
            Tier::T4 => "a guess from four player reports, Dec 2026, not measured",
        }
    }
}

/// The settings picked for a PC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recommendation {
    /// The tier the settings are for: [`Recommendation::budget_tier`] after the caps.
    pub tier: Tier,
    /// The tier the budget alone gives.
    pub budget_tier: Tier,
    /// The budget, in MB, and whether Windows gave it (else estimated).
    pub budget_mb: u64,
    pub budget_known: bool,
    /// The card's RTX generation (20, 30, 40, 50), when it is an RTX card.
    pub rtx_series: Option<u32>,
    /// The F1 preset the tier starts from.
    pub base: &'static str,
    /// What F1's PRESETS shows: `base`, or `custom` when a row of it was changed.
    pub preset: &'static str,
    /// The F1 rows to set (key, stored value), PRESETS first, then the preset's rows, then the
    /// rest. Every key is an F1 row and every value one it lists.
    pub settings: Vec<(&'static str, &'static str)>,
    /// Why, one line a choice ("7.2 GB video memory budget -> tier 1 (5.5 to 9 GB)").
    pub reasons: Vec<String>,
    /// Warnings, and what play-rig would also do that no F1 row holds (not written).
    pub notes: Vec<String>,
}

impl Recommendation {
    /// The value picked for `key`, if any.
    pub fn get(&self, key: &str) -> Option<&'static str> {
        self.settings
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| *v)
    }
}

const CONSOLE: &str = "DARNER_MENU_CONSOLE";
const X_RES: &str = "DARNER_MENU_RES";
const S_RES: &str = "DARNER_MENU_S_RES";
const DLSS: &str = "DARNER_MENU_DLSS";
const RT: &str = "DARNER_MENU_RT";
const FRAMEGEN: &str = "DARNER_MENU_FRAMEGEN";
const FG_TYPE: &str = "DARNER_MENU_FG_TYPE";
const FPS: &str = "DARNER_MENU_FPS";
/// The commit play-rig wants free, and under which it makes the fewest pipelines at once.
const COMMIT_COMFORT_MB: u64 = 32 * 1024;
const COMMIT_TIGHT_MB: u64 = 26 * 1024;
/// Memory up to which a PC counts as a 16 GB one (Windows shows a little under the size sold).
const RAM_16_GB_MB: u64 = 16 * 1024 + 512;
/// ... and as a 32 GB one.
const RAM_32_GB_MB: u64 = 32 * 1024 + 512;
const PLAYERS: &str = "player reports, Dec 2026";

fn gb(mb: u64) -> String {
    format!("{:.1} GB", mb as f64 / 1024.0)
}

/// The settings for `hw`, with the reason for each.
pub fn recommend(hw: &Hardware) -> Recommendation {
    let mut reasons = Vec::new();
    let mut notes = Vec::new();
    let (budget_mb, budget_known) = hw.gpu.as_ref().map_or((0, false), Gpu::budget_or_estimate);
    let budget_tier = Tier::of_budget(budget_mb);
    match &hw.gpu {
        None => reasons.push(format!(
            "no card found -> tier {} ({})",
            budget_tier.number(),
            budget_tier.range()
        )),
        Some(_) if budget_known => reasons.push(format!(
            "{} video memory budget -> tier {} ({})",
            gb(budget_mb),
            budget_tier.number(),
            budget_tier.range()
        )),
        Some(g) => reasons.push(format!(
            "{} video memory budget, estimated from {} of the card's own -> tier {} ({})",
            gb(budget_mb),
            gb(g.dedicated_mb),
            budget_tier.number(),
            budget_tier.range()
        )),
    }

    // The caps.
    let rtx = hw.gpu.as_ref().and_then(Gpu::rtx);
    let mut tier = budget_tier;
    let mut cap = |most: Tier, why: String| {
        if tier > most {
            tier = most;
            reasons.push(format!("{why} -> at most tier {}", most.number()));
        }
    };
    if hw.ram_mb > 0 && hw.ram_mb <= RAM_16_GB_MB {
        cap(
            Tier::T1,
            format!(
                "{} of memory: 16 GB PCs sat near 10 fps and crashed in the city, whatever the card ({PLAYERS})",
                gb(hw.ram_mb)
            ),
        );
    }
    if hw.gpu.as_ref().is_some_and(Gpu::laptop) {
        cap(
            Tier::T1,
            format!("a laptop card: 8 GB laptops capped near 6.6 GB and stuttered ({PLAYERS})"),
        );
    }
    match (hw.gpu.as_ref(), rtx) {
        (_, Some((series, _))) if series <= 30 => cap(
            Tier::T2,
            format!(
                "RTX {series} series: fps follows the generation more than the memory, a 24 GB RTX 3090 ran like an 8 GB card ({PLAYERS})"
            ),
        ),
        (Some(g), None) if g.vendor_id != NVIDIA => cap(
            Tier::T2,
            format!(
                "an {} card: no player data on this layer yet, so the careful settings",
                g.vendor()
            ),
        ),
        (Some(_), None) => cap(Tier::T2, "an NVIDIA card without RTX: no DLSS".to_owned()),
        _ => {}
    }

    let base = tier.base_preset();
    let base_rows = settings::preset_rows(base).unwrap_or(&[]);
    let mut rows: Vec<(&'static str, &'static str)> = base_rows.to_vec();
    let set =
        |rows: &mut Vec<(&'static str, &'static str)>, key: &'static str, value: &'static str| {
            match rows.iter_mut().find(|(k, _)| *k == key) {
                Some(row) => row.1 = value,
                None => rows.push((key, value)),
            }
        };
    reasons.push(format!(
        "tier {}: preset {} ({})",
        tier.number(),
        base.to_uppercase(),
        tier.basis()
    ));

    match tier {
        Tier::T0 if rtx.is_some() => {
            // What the 4-6 GB laptops ended on: the cheapest scene with DLSS Ultra Performance.
            set(&mut rows, S_RES, "360");
            set(&mut rows, DLSS, "ultraperformance");
            reasons.push(format!(
                "tier 0: Series S at 640x360 with DLSS Ultra Performance and low textures, what 4-6 GB laptops ended on at 9-20 fps ({PLAYERS})"
            ));
        }
        Tier::T2 => reasons.push(format!(
            "tier 2: Series S. Series X (F1 CONSOLE) is an opt-in here: it crashed at boot on a 4070 SUPER 12 GB and hung at 10.4 of 10.8 GB on a 5070 12 GB ({PLAYERS})"
        )),
        Tier::T3 => {
            set(&mut rows, DLSS, "quality");
            reasons.push("tier 3: DLSS Quality, as play-rig picks".to_owned());
        }
        _ => {}
    }
    let height = hw.monitor.map(|m| m.height).filter(|h| *h > 0);
    if tier >= Tier::T3 {
        // 4K only where the monitor shows it (or is unknown); else what it has the lines for.
        let res = match height {
            Some(h) if h < 1440 => "1080to1440",
            Some(h) if h < 2160 => "1440",
            _ if tier == Tier::T4 => "4k",
            _ => "1440",
        };
        if !rows.contains(&(X_RES, res)) {
            set(&mut rows, X_RES, res);
            match height {
                Some(h) => {
                    reasons.push(format!("Series X picture {res}: the monitor has {h} lines"))
                }
                None => reasons.push(format!("Series X picture {res}")),
            }
        }
    }
    if rows.iter().any(|(k, v)| *k == RT && *v != "off") {
        set(&mut rows, RT, "off");
        reasons.push(format!(
            "ray tracing off: it crashed (device removed) on nearly every card class that tried it ({PLAYERS}); F1 RAY TRACING to try it"
        ));
    }

    match (hw.gpu.as_ref(), rtx) {
        (Some(_), Some((series, _))) => reasons.push(format!("RTX {series} series: DLSS")),
        (gpu, _) => {
            set(&mut rows, CONSOLE, "series-s");
            set(&mut rows, S_RES, "720");
            set(&mut rows, DLSS, "off");
            let what = match gpu {
                Some(g) if g.vendor_id == NVIDIA => "an NVIDIA card without RTX".to_owned(),
                Some(g) => format!("an {} card", g.vendor()),
                None => "no card found".to_owned(),
            };
            reasons.push(format!(
                "{what}: no DLSS, so Series S at 1280x720 with a 1920x1080 picture (other sizes need DLSS)"
            ));
            if gpu.is_some_and(|g| matches!(g.vendor_id, AMD | INTEL)) {
                reasons.push(format!(
                    "no player data for {} cards with numbers to tier them (AMD: four reports, Intel Arc: none; {PLAYERS})",
                    gpu.map_or("", Gpu::vendor)
                ));
            }
        }
    }

    let mut extra: Vec<(&'static str, &'static str)> = Vec::new();
    match rtx {
        Some((series, _)) if series >= 40 => {
            if hw.hags != Some(true) {
                extra.push((FRAMEGEN, "0"));
                reasons.push(format!(
                    "RTX {series} series: frame generation off, GPU scheduling is off (DLSS frame generation needs it)"
                ));
            } else if tier < Tier::T2 {
                extra.push((FRAMEGEN, "0"));
                reasons.push(format!(
                    "RTX {series} series: frame generation off at tier {}, its room starves the textures under 9 GB (measured on 8 GB; {PLAYERS})",
                    tier.number()
                ));
            } else {
                extra.push((FRAMEGEN, "2"));
                extra.push((FG_TYPE, "auto"));
                reasons.push(format!(
                    "RTX {series} series with GPU scheduling on: DLSS frame generation 2x"
                ));
            }
        }
        Some((series, _)) => {
            extra.push((FRAMEGEN, "0"));
            reasons.push(format!(
                "RTX {series} series: frame generation off (no DLSS frame generation; FSR 3 or the MFG Unlocker mod in F1 if wanted)"
            ));
        }
        None => {
            extra.push((FRAMEGEN, "0"));
            reasons
                .push("frame generation off (FSR 3 frame generation in F1 if wanted)".to_owned());
        }
    }
    if let Some(m) = hw.monitor.filter(|m| m.refresh_hz >= 100) {
        extra.push((FPS, "1000"));
        reasons.push(format!(
            "no frame cap: a {} Hz monitor is above anything the layer renders",
            m.refresh_hz
        ));
    }
    // The Resizable BAR changes no pick (play-rig has no rule for it): a note.
    match hw.rebar {
        ResizableBar::On => notes.push(format!("Resizable BAR on: {} (changes no setting)", hw.rebar_why)),
        ResizableBar::Off if tier <= Tier::T1 => notes.push(format!(
            "Resizable BAR off ({}), as on the measured tier 1 PC; turning it on in the BIOS is not measured here (changes no setting)",
            hw.rebar_why
        )),
        ResizableBar::Off => notes.push(format!("Resizable BAR off: {} (changes no setting)", hw.rebar_why)),
        ResizableBar::Unknown => notes.push(format!(
            "Resizable BAR not known: {}; the game says so at start (changes no setting)",
            hw.rebar_why
        )),
    }

    notes.push(format!(
        "expect about 12-30 fps before frame generation on any card; a higher tier buys picture and frame generation, not base fps ({PLAYERS})"
    ));
    if hw.commit_free_mb > 0 && hw.commit_free_mb < COMMIT_TIGHT_MB {
        notes.push(format!(
            "only {} of commit free: play-rig would set DARNER_PIPELINE_WORKERS=2 (no F1 row; not written)",
            gb(hw.commit_free_mb)
        ));
    } else if hw.commit_free_mb > 0 && hw.commit_free_mb < COMMIT_COMFORT_MB {
        notes.push(format!(
            "{} of commit free, under the 32 GB the game wants: play-rig would set DARNER_PIPELINE_WORKERS=4 (no F1 row; not written)",
            gb(hw.commit_free_mb)
        ));
    }
    let series_x = rows.iter().any(|(k, v)| *k == CONSOLE && *v == "series-x");
    if series_x && hw.ram_mb > 0 && hw.ram_mb <= RAM_32_GB_MB {
        notes.push(format!(
            "Series X with {} of memory: 32 GB PCs ran out of memory and swapped at Series X 4K; a 40-80 GB page file is what players used ({PLAYERS})",
            gb(hw.ram_mb)
        ));
    }

    let preset = if rows.as_slice() == base_rows {
        base
    } else {
        "custom"
    };
    if preset == "custom" {
        reasons.push(format!(
            "PRESETS shows CUSTOM: rows of {} were changed above",
            base.to_uppercase()
        ));
    }
    let mut all = vec![(settings::PRESET, preset)];
    all.extend(rows);
    all.extend(extra);
    Recommendation {
        tier,
        budget_tier,
        budget_mb,
        budget_known,
        rtx_series: rtx.map(|(series, _)| series),
        base,
        preset,
        settings: all,
        reasons,
        notes,
    }
}

/// The memory play-rig keeps for DLSS frame generation (`$FrameGenVramMB`, 2300 MB).
const FRAMEGEN_VRAM_MB: u64 = 2300;

/// Switches chosen at each start from the PC and never saved: `(switch, value, reason)`.
///
/// These are not the saved picks of [`recommend`] (the F1 rows the player may change): they are
/// engine switches, worked out again at every start from what the PC has free right then, and
/// they sit below everything the player set (the settings file, `--set`). Only
/// `scripts\play-rig.ps1`'s two rules, copied with the same thresholds, and nothing else:
///
/// * `DARNER_TEXTURE_ROOM_PERCENT` (play-rig.ps1 lines 450-463): with frame generation at 2x or
///   more, the card's budget (93.3 % of its own memory) less 2300 MB for frame generation, as a
///   percent of the budget, rounded down and held to 80..=90; set only when above 80 (a 12 GB card
///   gets the layer's own 80).
/// * `DARNER_PIPELINE_WORKERS` (lines 473-478): `2` under 26 GB of commit free, `4` under 32 GB
///   (the figure rounded to 0.1 GB, as the script does); the layer's own choice above that. A
///   commit figure of 0 is "not known" here and sets nothing.
///
/// `framegen_x` is the frame generation factor this start runs with (0 off).
pub fn per_start(hw: &Hardware, framegen_x: u32) -> Vec<(&'static str, String, String)> {
    let mut out = Vec::new();
    if framegen_x >= 2
        && let Some(gpu) = &hw.gpu
        && gpu.dedicated_mb > 0
    {
        let budget = gpu.dedicated_mb as f64 * 0.933;
        let percent = (100.0 * (budget - FRAMEGEN_VRAM_MB as f64) / budget)
            .floor()
            .clamp(80.0, 90.0) as u32;
        if percent > 80 {
            out.push((
                "DARNER_TEXTURE_ROOM_PERCENT",
                percent.to_string(),
                format!(
                    "{:.0} GB card, about {:.1} GB kept for frame generation instead of the 12 GB card's fifth (play-rig)",
                    gpu.dedicated_mb as f64 / 1024.0,
                    (100 - percent) as f64 * budget / 100.0 / 1024.0
                ),
            ));
        }
    }
    if hw.commit_free_mb > 0 {
        let free = (hw.commit_free_mb as f64 / 1024.0 * 10.0).round() / 10.0;
        let (tight, comfort) = (
            (COMMIT_TIGHT_MB / 1024) as f64,
            (COMMIT_COMFORT_MB / 1024) as f64,
        );
        if free < tight {
            out.push((
                "DARNER_PIPELINE_WORKERS",
                "2".to_owned(),
                format!("only {free:.1} GB of commit free (play-rig)"),
            ));
        } else if free < comfort {
            out.push((
                "DARNER_PIPELINE_WORKERS",
                "4".to_owned(),
                format!(
                    "{free:.1} GB of commit free, under the {} GB the game wants (play-rig)",
                    comfort as u32
                ),
            ));
        }
    }
    out
}

/// How [`to_write`] treats the player's saved rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fill {
    /// Only rows the player has not saved. The picture rows (PRESETS and the rows a preset
    /// sets) go together: one of them saved keeps all of them as the player has them.
    Unset,
    /// Every row of the recommendation (the player asked to apply it).
    All,
}

/// Whether `key` is PRESETS or a row a preset sets (or the old `DARNER_MENU_ULTRA`).
fn picture_row(key: &str) -> bool {
    key == settings::PRESET
        || key == "DARNER_MENU_ULTRA"
        || settings::presets()
            .iter()
            .any(|(_, rows)| rows.iter().any(|(k, _)| *k == key))
}

/// The rows of `rec` to write over the file's `lines`, and the keys left as the player has
/// them.
pub fn to_write(
    rec: &Recommendation,
    lines: &[(String, String)],
    fill: Fill,
) -> (Vec<(&'static str, &'static str)>, Vec<&'static str>) {
    if fill == Fill::All {
        return (rec.settings.clone(), Vec::new());
    }
    let has = |key: &str| settings::saved(lines, key).is_some();
    let picture_saved = lines.iter().any(|(k, _)| picture_row(k));
    let (mut write, mut kept) = (Vec::new(), Vec::new());
    for &(key, value) in &rec.settings {
        if has(key) || (picture_saved && picture_row(key)) {
            kept.push(key);
        } else {
            write.push((key, value));
        }
    }
    (write, kept)
}

/// The settings file's line that says what auto-detect last wrote:
/// `DARNER_MENU_AUTO=tier=1;DARNER_MENU_PRESET=low;DARNER_MENU_DLSS=performance;...`. A
/// `DARNER_MENU_` line, so `darner play` never takes it for a switch, F1 keeps it when it saves
/// (it keeps every `DARNER_` line it did not change) and the one-time settings question counts
/// it as the player's own.
pub const AUTO_KEY: &str = "DARNER_MENU_AUTO";

/// What auto-detect last wrote, from [`AUTO_KEY`]'s line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutoMark {
    /// The tier it picked for.
    pub tier: Option<u8>,
    /// The rows it wrote, with the values it wrote.
    pub picks: Vec<(String, String)>,
}

impl AutoMark {
    /// The value auto-detect wrote for `key`, if it wrote one.
    pub fn pick(&self, key: &str) -> Option<&str> {
        self.picks
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

/// The mark in the file's `lines`; `None` when auto-detect never wrote to it.
pub fn auto_mark(lines: &[(String, String)]) -> Option<AutoMark> {
    let value = settings::saved(lines, AUTO_KEY)?;
    let mut mark = AutoMark::default();
    for part in value.split(';') {
        match part.split_once('=') {
            Some(("tier", t)) => mark.tier = t.trim().parse().ok(),
            Some((k, v)) if k.starts_with("DARNER_") => {
                mark.picks.push((k.trim().to_owned(), v.trim().to_owned()))
            }
            _ => {}
        }
    }
    Some(mark)
}

/// [`AUTO_KEY`]'s value for the rows `written` at `tier`.
pub fn auto_mark_value(tier: Tier, written: &[(&str, &str)]) -> String {
    let mut value = format!("tier={}", tier.number());
    for (k, v) in written.iter().filter(|(k, _)| *k != AUTO_KEY) {
        value.push_str(&format!(";{k}={v}"));
    }
    value
}

/// Where a row's value comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Not in the file: the build's own default.
    Unset,
    /// As auto-detect last wrote it.
    Auto,
    /// Set or changed by the player (in F1, a launcher or by hand).
    Player,
}

/// Where the value of `key` in the file's `lines` comes from.
pub fn origin(key: &str, lines: &[(String, String)]) -> Origin {
    let Some(value) = settings::saved(lines, key) else {
        return Origin::Unset;
    };
    match auto_mark(lines) {
        Some(mark) if mark.pick(key) == Some(value) => Origin::Auto,
        _ => Origin::Player,
    }
}

/// A row a write changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub key: &'static str,
    /// Its value before (`None`: not set), and where that came from.
    pub old: Option<String>,
    pub was: Origin,
    pub new: &'static str,
}

/// The rows of `write` whose value differs from the file's `lines` (old -> new).
pub fn changes(lines: &[(String, String)], write: &[(&'static str, &'static str)]) -> Vec<Change> {
    write
        .iter()
        // (An empty value is how F1 saves NOT SET: the line goes, so unset and empty are the same.)
        .filter(|(k, v)| settings::saved(lines, k).unwrap_or("") != *v)
        .map(|&(key, new)| Change {
            key,
            old: settings::saved(lines, key).map(str::to_owned),
            was: origin(key, lines),
            new,
        })
        .collect()
}

/// The line to show the player after auto-detect wrote its picks.
pub fn summary(rec: &Recommendation) -> String {
    format!(
        "Auto-detected base settings for your PC: tier {} ({} video memory), preset {} - {}. You can change any of them, or run auto-detect again.",
        rec.tier.number(),
        gb(rec.budget_mb),
        rec.preset.to_uppercase(),
        rec.reasons.join("; ")
    )
}

/// The same as one short line for F1's box, without the reasons (`darner rig` has those):
/// "Preset low for 7.2 GB video memory, RTX 20 series".
pub fn short_summary(rec: &Recommendation) -> String {
    let card = rec.rtx_series.map_or_else(String::new, |s| format!(", RTX {s} series"));
    format!("Preset {} for {} video memory{card}", rec.preset, gb(rec.budget_mb))
}

/// What [`apply`] did.
#[derive(Clone, Debug)]
pub struct Written {
    /// The picks written (not the mark or `new_file`'s lines).
    pub written: Vec<(&'static str, &'static str)>,
    /// The picks left as the player had them.
    pub kept: Vec<&'static str>,
    /// The rows whose value changed, old -> new.
    pub changes: Vec<Change>,
    /// The mark's value before ([`AUTO_KEY`]; `None`: there was none).
    pub mark_before: Option<String>,
}

impl Written {
    /// What puts the file's values back as they were before: each changed row's old value and
    /// the old mark (an empty value: the line goes, as F1 saves NOT SET). Written with
    /// [`settings::write`], this is "undo".
    pub fn undo(&self) -> Vec<(&'static str, String)> {
        self.changes
            .iter()
            .map(|c| (c.key, c.old.clone().unwrap_or_default()))
            .chain(std::iter::once((
                AUTO_KEY,
                self.mark_before.clone().unwrap_or_default(),
            )))
            .collect()
    }
}

/// Writes `rec` into the settings file at `path`: the rows the player has not saved
/// ([`Fill::Unset`]), or all of them ([`Fill::All`], "run auto-detect again"), with the mark of
/// what was written ([`AUTO_KEY`]). `new_file`'s lines go in only when the file was empty or
/// missing (the launcher puts its settings version there). Through F1's own merge and atomic
/// write ([`settings::write`]); nothing else is written. The launcher's `rig` command and F1's
/// "AUTO-DETECT: RUN AGAIN" both write through here.
pub fn apply(
    path: &std::path::Path,
    rec: &Recommendation,
    fill: Fill,
    new_file: &[(&str, &str)],
) -> std::io::Result<Written> {
    let lines = settings::read(path)?;
    let (written, kept) = to_write(rec, &lines, fill);
    let changes = changes(&lines, &written);
    let mark_before = settings::saved(&lines, AUTO_KEY).map(str::to_owned);
    let mark = auto_mark_value(rec.tier, &written);
    let mut all: Vec<(&str, &str)> = written.clone();
    all.push((AUTO_KEY, &mark));
    if lines.is_empty() {
        all.extend_from_slice(new_file);
    }
    settings::write(path, &all)?;
    Ok(Written {
        written,
        kept,
        changes,
        mark_before,
    })
}

/// The PC as the game will see it. Cheap (DXGI, the registry, a display query, and a Vulkan
/// instance for the Resizable BAR: [`bar_check`]); no D3D12 device is made.
#[cfg(windows)]
pub fn detect() -> Hardware {
    let mut hw = detect_in_game();
    let (rebar, why) = match &hw.gpu {
        Some(g) => bar_check(g),
        None => (ResizableBar::Unknown, "no card found".to_owned()),
    };
    (hw.rebar, hw.rebar_why) = (rebar, why);
    hw
}

/// [`detect`] without the Resizable BAR check, for a call inside the game (F1): that check
/// loads the Vulkan loader, which loads its layers (overlays and the like) into the process.
/// The picks do not depend on it.
#[cfg(windows)]
pub fn detect_in_game() -> Hardware {
    let (ram_mb, commit_limit_mb, commit_free_mb) = memory();
    Hardware {
        gpu: gpu(),
        rebar: ResizableBar::Unknown,
        rebar_why: "not checked inside the game".to_owned(),
        windows_build: windows_build(),
        ram_mb,
        commit_limit_mb,
        commit_free_mb,
        hags: hags(),
        monitor: monitor(),
    }
}

#[cfg(windows)]
fn gpu() -> Option<Gpu> {
    use windows::Win32::Graphics::Dxgi::{
        DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter3,
    };
    use windows::core::Interface;
    let (adapter, name, own) = darner_shader::emit::host::hardware_adapter()?;
    // SAFETY: plain DXGI queries that fill our structures.
    unsafe {
        let desc = adapter.GetDesc1().ok()?;
        let budget_mb = adapter.cast::<IDXGIAdapter3>().ok().and_then(|a| {
            let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            a.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info)
                .ok()?;
            (info.Budget > 0).then_some(info.Budget >> 20)
        });
        Some(Gpu {
            name: name.trim().to_owned(),
            vendor_id: desc.VendorId,
            device_id: desc.DeviceId,
            dedicated_mb: own >> 20,
            budget_mb,
        })
    }
}

/// The PC's memory, the commit limit and what is left of it, in MB.
#[cfg(windows)]
fn memory() -> (u64, u64, u64) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain data the call fills in.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 {
        return (0, 0, 0);
    }
    (
        m.ullTotalPhys >> 20,
        m.ullTotalPageFile >> 20,
        m.ullAvailPageFile >> 20,
    )
}

/// The Resizable BAR state of `gpu` ([`bar_of`]), from Vulkan's memory heaps: the Vulkan
/// loader (`vulkan-1.dll` from System32, loaded at run time; no new crate) lists the card with
/// the same PCI ids, and its memory types say how large the window the CPU writes video memory
/// through is. A Vulkan 1.0 instance with no layers or extensions asked for, destroyed at
/// once; no D3D12 device. Every failure gives [`ResizableBar::Unknown`] with the reason.
#[cfg(windows)]
pub fn bar_check(gpu: &Gpu) -> (ResizableBar, String) {
    match vulkan_memory_types(gpu.vendor_id, gpu.device_id) {
        Ok(types) => bar_of(&types, gpu.dedicated_mb),
        Err(why) => (ResizableBar::Unknown, why),
    }
}

/// The memory types of the Vulkan device with PCI ids `vendor` and `device`, each as (property
/// flags, size in bytes of its heap).
#[cfg(windows)]
fn vulkan_memory_types(vendor: u32, device: u32) -> Result<Vec<(u32, u64)>, String> {
    use std::ffi::{c_char, c_void};
    use std::ptr::{null, null_mut};
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    use windows::core::{s, w};

    // Vulkan 1.0's structures, as `vulkan_core.h` has them (laid out for the C side, so some
    // fields are only written, or only room).
    #[repr(C)]
    #[allow(dead_code)]
    struct AppInfo {
        s_type: u32,
        next: *const c_void,
        app_name: *const c_char,
        app_version: u32,
        engine_name: *const c_char,
        engine_version: u32,
        api_version: u32,
    }
    #[repr(C)]
    #[allow(dead_code)]
    struct InstanceInfo {
        s_type: u32,
        next: *const c_void,
        flags: u32,
        app: *const AppInfo,
        layer_count: u32,
        layers: *const *const c_char,
        extension_count: u32,
        extensions: *const *const c_char,
    }
    /// `VkPhysicalDeviceProperties` (824 bytes): its first fields, then room for the limits
    /// and the rest.
    #[repr(C, align(8))]
    #[allow(dead_code)]
    struct Properties {
        api_version: u32,
        driver_version: u32,
        vendor_id: u32,
        device_id: u32,
        device_type: u32,
        name: [c_char; 256],
        rest: [u8; 1024],
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MemoryType {
        flags: u32,
        heap: u32,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    #[allow(dead_code)]
    struct MemoryHeap {
        size: u64,
        flags: u32,
    }
    #[repr(C)]
    struct MemoryProperties {
        type_count: u32,
        types: [MemoryType; 32],
        heap_count: u32,
        heaps: [MemoryHeap; 16],
    }
    type Instance = *mut c_void;
    type Physical = *mut c_void;
    type Create =
        unsafe extern "system" fn(*const InstanceInfo, *const c_void, *mut Instance) -> i32;
    type Destroy = unsafe extern "system" fn(Instance, *const c_void);
    type Enumerate = unsafe extern "system" fn(Instance, *mut u32, *mut Physical) -> i32;
    type GetProperties = unsafe extern "system" fn(Physical, *mut Properties);
    type GetMemory = unsafe extern "system" fn(Physical, *mut MemoryProperties);
    type Proc = unsafe extern "system" fn() -> isize;

    // SAFETY: a bare name, searched only in System32, where the Vulkan loader is installed.
    // It stays loaded (unloading drivers' DLLs early has crashed other programs).
    let module = unsafe { LoadLibraryExW(w!("vulkan-1.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
        .map_err(|_| "no Vulkan loader (vulkan-1.dll)".to_owned())?;
    // SAFETY: Vulkan 1.0 core functions, which the loader exports, cast to their C signatures.
    let (create, destroy, enumerate, properties, memory) = unsafe {
        match (
            GetProcAddress(module, s!("vkCreateInstance")),
            GetProcAddress(module, s!("vkDestroyInstance")),
            GetProcAddress(module, s!("vkEnumeratePhysicalDevices")),
            GetProcAddress(module, s!("vkGetPhysicalDeviceProperties")),
            GetProcAddress(module, s!("vkGetPhysicalDeviceMemoryProperties")),
        ) {
            (Some(a), Some(b), Some(c), Some(d), Some(e)) => (
                std::mem::transmute::<Proc, Create>(a),
                std::mem::transmute::<Proc, Destroy>(b),
                std::mem::transmute::<Proc, Enumerate>(c),
                std::mem::transmute::<Proc, GetProperties>(d),
                std::mem::transmute::<Proc, GetMemory>(e),
            ),
            _ => return Err("the Vulkan loader lacks a core function".to_owned()),
        }
    };
    let app = AppInfo {
        s_type: 0, // VK_STRUCTURE_TYPE_APPLICATION_INFO
        next: null(),
        app_name: c"darner".as_ptr(),
        app_version: 0,
        engine_name: null(),
        engine_version: 0,
        api_version: 1 << 22, // 1.0
    };
    let info = InstanceInfo {
        s_type: 1, // VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO
        next: null(),
        flags: 0,
        app: &app,
        layer_count: 0,
        layers: null(),
        extension_count: 0,
        extensions: null(),
    };
    let mut instance: Instance = null_mut();
    // SAFETY: valid create info that outlives the call, no allocator, room for the handle.
    let result = unsafe { create(&info, null(), &mut instance) };
    if result != 0 || instance.is_null() {
        return Err(format!("Vulkan did not start (VkResult {result})"));
    }
    let found = 'found: {
        let mut count = 0u32;
        // SAFETY: the instance made above; first the count, then that many handles.
        if unsafe { enumerate(instance, &mut count, null_mut()) } < 0 {
            break 'found Err("Vulkan did not list its cards".to_owned());
        }
        let mut cards: Vec<Physical> = vec![null_mut(); count as usize];
        // (VK_INCOMPLETE, 5, still fills what fits.)
        if unsafe { enumerate(instance, &mut count, cards.as_mut_ptr()) } < 0 {
            break 'found Err("Vulkan did not list its cards".to_owned());
        }
        cards.truncate(count as usize);
        for card in cards {
            // SAFETY: a card of this instance; plain data the calls fill in.
            let mut p: Properties = unsafe { std::mem::zeroed() };
            unsafe { properties(card, &mut p) };
            if (p.vendor_id, p.device_id) != (vendor, device) {
                continue;
            }
            let mut m: MemoryProperties = unsafe { std::mem::zeroed() };
            unsafe { memory(card, &mut m) };
            let heaps = &m.heaps[..(m.heap_count as usize).min(16)];
            break 'found Ok(m.types[..(m.type_count as usize).min(32)]
                .iter()
                .filter_map(|t| heaps.get(t.heap as usize).map(|h| (t.flags, h.size)))
                .collect());
        }
        Err(format!(
            "Vulkan does not list this card ({vendor:#06x}:{device:#06x})"
        ))
    };
    // SAFETY: the instance made above, no longer used.
    unsafe { destroy(instance, null()) };
    found
}

/// The Windows build (`CurrentBuildNumber`), for [`upload_heaps`].
#[cfg(windows)]
fn windows_build() -> Option<u32> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (key, value) = (
        wide(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
        wide("CurrentBuildNumber"),
    );
    let mut out = [0u16; 32];
    let mut bytes = std::mem::size_of_val(&out) as u32;
    // SAFETY: NUL-terminated names and room for a short string.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            out.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != 0 {
        return None;
    }
    let len = out.iter().position(|&c| c == 0).unwrap_or(out.len());
    String::from_utf16_lossy(&out[..len]).trim().parse().ok()
}

/// Hardware-accelerated GPU scheduling on the card the game runs on, as Windows' graphics
/// kernel says it; where that cannot be asked (before Windows 10 2004, Wine), the registry.
///
/// The registry alone said "off" on a Windows 11 PC (build 26300, RTX 4070 Ti, driver 621.01)
/// that has no `HwSchMode` value and has scheduling on (the kernel: supported 1, enabled 1,
/// enabled by default 0), and the picks turned frame generation off there.
#[cfg(windows)]
fn hags() -> Option<bool> {
    kernel_hags().or_else(registry_hags)
}

/// `D3DKMT_WDDM_2_7_CAPS`: bit 0 `HwSchSupported`, bit 1 `HwSchEnabled`, bit 2
/// `HwSchEnabledByDefault`.
#[cfg(any(windows, test))]
fn hags_enabled(caps: u32) -> bool {
    caps & 2 != 0
}

#[cfg(windows)]
fn kernel_hags() -> Option<bool> {
    use windows_sys::Wdk::Graphics::Direct3D::{
        D3DKMT_CLOSEADAPTER, D3DKMT_OPENADAPTERFROMLUID, D3DKMT_QUERYADAPTERINFO, D3DKMT_WDDM_2_7_CAPS,
        D3DKMTCloseAdapter, D3DKMTOpenAdapterFromLuid, D3DKMTQueryAdapterInfo, KMTQAITYPE_WDDM_2_7_CAPS,
    };
    use windows_sys::Win32::Foundation::LUID;
    // Wine's gdi32 has no D3DKMTQueryAdapterInfo before Wine 9: a call there faults.
    if crate::resource::on_wine() {
        return None;
    }
    let (adapter, ..) = darner_shader::emit::host::hardware_adapter()?;
    // SAFETY: a plain DXGI query.
    let luid = unsafe { adapter.GetDesc1() }.ok()?.AdapterLuid;
    let mut open = D3DKMT_OPENADAPTERFROMLUID {
        AdapterLuid: LUID { LowPart: luid.LowPart, HighPart: luid.HighPart },
        hAdapter: 0,
    };
    // SAFETY: a structure of ours the call fills in.
    if unsafe { D3DKMTOpenAdapterFromLuid(&mut open) } != 0 {
        return None;
    }
    let mut caps = D3DKMT_WDDM_2_7_CAPS::default();
    let mut query = D3DKMT_QUERYADAPTERINFO {
        hAdapter: open.hAdapter,
        Type: KMTQAITYPE_WDDM_2_7_CAPS,
        pPrivateDriverData: (&raw mut caps).cast(),
        PrivateDriverDataSize: size_of::<D3DKMT_WDDM_2_7_CAPS>() as u32,
    };
    // SAFETY: the adapter opened above and room for the caps asked for.
    let status = unsafe { D3DKMTQueryAdapterInfo(&mut query) };
    // SAFETY: the handle opened above, closed once.
    unsafe { D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER { hAdapter: open.hAdapter }) };
    // SAFETY: the caps are one DWORD, and every bit pattern is one.
    (status == 0).then(|| hags_enabled(unsafe { caps.Anonymous.Value }))
}

/// `HwSchMode` = 2. No value: off.
#[cfg(windows)]
fn registry_hags() -> Option<bool> {
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW,
    };
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (key, value) = (
        wide(r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers"),
        wide("HwSchMode"),
    );
    let mut out = 0u32;
    let mut bytes = 4u32;
    // SAFETY: NUL-terminated names and room for a DWORD.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut out).cast(),
            &mut bytes,
        )
    };
    match status {
        0 => Some(out == 2),
        ERROR_FILE_NOT_FOUND => Some(false),
        _ => None,
    }
}

/// The main monitor's mode now.
#[cfg(windows)]
fn monitor() -> Option<Monitor> {
    use windows::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
    use windows::core::PCWSTR;
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: a sized structure the call fills in; no device name: the main monitor.
    let ok =
        unsafe { EnumDisplaySettingsW(PCWSTR::null(), ENUM_CURRENT_SETTINGS, &mut mode) }.as_bool();
    (ok && mode.dmPelsHeight > 0).then_some(Monitor {
        width: mode.dmPelsWidth,
        height: mode.dmPelsHeight,
        refresh_hz: mode.dmDisplayFrequency,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduling_is_the_enabled_bit_alone() {
        // Supported and enabled, not enabled by default: the PC `hags` tells of.
        assert!(hags_enabled(0b011));
        // Supported and enabled by default, switched off.
        assert!(!hags_enabled(0b101));
    }

    fn pc(name: &str, vendor_id: u32, budget_mb: u64, height: u32, hz: u32) -> Hardware {
        Hardware {
            gpu: Some(Gpu {
                name: name.to_owned(),
                vendor_id,
                device_id: 0x1E84,
                dedicated_mb: budget_mb * 1000 / 933,
                budget_mb: Some(budget_mb),
            }),
            rebar: ResizableBar::Unknown,
            rebar_why: String::new(),
            windows_build: Some(26100),
            ram_mb: 32 * 1024,
            commit_limit_mb: 64 * 1024,
            commit_free_mb: 40 * 1024,
            hags: Some(true),
            monitor: Some(Monitor {
                width: height * 16 / 9,
                height,
                refresh_hz: hz,
            }),
        }
    }

    /// Every key is an F1 row and every value one it lists; ray tracing is never picked.
    fn only_f1_rows(rec: &Recommendation) {
        let rows = settings::rows();
        for (k, v) in &rec.settings {
            let row = rows
                .iter()
                .find(|r| r.key == *k)
                .unwrap_or_else(|| panic!("{k} is no F1 row"));
            assert!(
                row.values.iter().any(|(listed, _)| listed == v),
                "{k}={v} is not listed"
            );
        }
        assert_eq!(rec.get(RT), Some("off"), "{:?}", rec.settings);
    }

    #[test]
    fn per_start_texture_room_by_card_size() {
        let on = |mb: u64, x: u32| {
            let mut hw = pc("NVIDIA GeForce RTX 4080", NVIDIA, 15_000, 1440, 144);
            hw.gpu.as_mut().unwrap().dedicated_mb = mb;
            per_start(&hw, x)
                .into_iter()
                .find(|(k, _, _)| *k == "DARNER_TEXTURE_ROOM_PERCENT")
                .map(|(_, v, _)| v)
        };
        // 16376 MB: budget 15280, (15280 - 2300) / 15280 = 84.9 -> 84.
        assert_eq!(on(16_376, 2).as_deref(), Some("84"));
        // 12 GB (12288 MB: budget 11464, 79.9 -> 79, held to 80): nothing set.
        assert_eq!(on(12_288, 2), None);
        // 32 GB: held to 90.
        assert_eq!(on(32_768, 3).as_deref(), Some("90"));
        // Frame generation off, or unknown card memory: nothing.
        assert_eq!(on(16_376, 0), None);
        assert_eq!(on(0, 2), None);
    }

    #[test]
    fn per_start_workers_at_the_commit_thresholds() {
        let at = |mb: u64| {
            let mut hw = pc("NVIDIA GeForce RTX 2070 SUPER", NVIDIA, 7_400, 1440, 144);
            hw.commit_free_mb = mb;
            per_start(&hw, 0)
                .into_iter()
                .find(|(k, _, _)| *k == "DARNER_PIPELINE_WORKERS")
                .map(|(_, v, _)| v)
        };
        assert_eq!(at(0), None);
        assert_eq!(at(25 * 1024).as_deref(), Some("2"));
        // 26.0 GB after rounding to 0.1: not tight any more.
        assert_eq!(at(26 * 1024 - 2).as_deref(), Some("4"));
        assert_eq!(at(26 * 1024).as_deref(), Some("4"));
        assert_eq!(at(31 * 1024).as_deref(), Some("4"));
        assert_eq!(at(32 * 1024), None);
        assert_eq!(at(40 * 1024), None);
        // Nothing but these two switches is ever chosen.
        let hw = pc("NVIDIA GeForce RTX 4090", NVIDIA, 23_000, 2160, 144);
        assert!(per_start(&hw, 2).iter().all(|(k, _, _)| matches!(
            *k,
            "DARNER_TEXTURE_ROOM_PERCENT" | "DARNER_PIPELINE_WORKERS"
        )));
    }

    #[test]
    fn tiers_by_budget() {
        assert_eq!(Tier::of_budget(0), Tier::T0);
        assert_eq!(Tier::of_budget(5_499), Tier::T0);
        assert_eq!(Tier::of_budget(5_500), Tier::T1);
        assert_eq!(Tier::of_budget(7_400), Tier::T1);
        assert_eq!(Tier::of_budget(9_000), Tier::T2);
        assert_eq!(Tier::of_budget(15_280), Tier::T3);
        assert_eq!(Tier::of_budget(30_000), Tier::T4);
        assert!(Tier::T1.measured() && !Tier::T3.measured());
    }

    #[test]
    fn eight_gb_turing_gets_low_without_frame_generation() {
        let rec = recommend(&pc(
            "NVIDIA GeForce RTX 2070 SUPER",
            NVIDIA,
            7_400,
            1440,
            144,
        ));
        only_f1_rows(&rec);
        assert_eq!((rec.tier, rec.preset), (Tier::T1, "low"));
        assert_eq!(rec.get(DLSS), Some("performance"));
        assert_eq!(rec.get(CONSOLE), Some("series-s"));
        assert_eq!(rec.get(FRAMEGEN), Some("0"));
        assert_eq!(rec.get(FPS), Some("1000"));
        assert!(
            rec.reasons[0].contains("7.2 GB video memory budget -> tier 1"),
            "{:?}",
            rec.reasons
        );
        assert!(
            rec.reasons
                .iter()
                .any(|r| r.contains("RTX 20 series: frame generation off")),
            "{:?}",
            rec.reasons
        );
    }

    #[test]
    fn small_ada_card_keeps_frame_generation_off() {
        let rec = recommend(&pc("NVIDIA GeForce RTX 4060", NVIDIA, 7_300, 1080, 60));
        only_f1_rows(&rec);
        assert_eq!(rec.get(FRAMEGEN), Some("0"));
        assert_eq!(rec.get(FPS), None);
        assert!(
            rec.reasons
                .iter()
                .any(|r| r.contains("starves the textures"))
        );
    }

    #[test]
    fn twelve_gb_plays_series_s() {
        let rec = recommend(&pc(
            "NVIDIA GeForce RTX 4070 SUPER",
            NVIDIA,
            11_400,
            1440,
            165,
        ));
        only_f1_rows(&rec);
        assert_eq!((rec.tier, rec.preset), (Tier::T2, "medium"));
        assert_eq!(
            (rec.get(CONSOLE), rec.get(S_RES), rec.get(DLSS)),
            (Some("series-s"), Some("720"), Some("quality"))
        );
        assert_eq!(
            (rec.get(FRAMEGEN), rec.get(FG_TYPE)),
            (Some("2"), Some("auto"))
        );
        assert!(
            rec.reasons
                .iter()
                .any(|r| r.contains("Series X (F1 CONSOLE) is an opt-in"))
        );
    }

    #[test]
    fn sixteen_gb_ada_gets_play_rigs_picks() {
        let rec = recommend(&pc("NVIDIA GeForce RTX 4080", NVIDIA, 15_280, 1440, 165));
        only_f1_rows(&rec);
        assert_eq!(
            (rec.tier, rec.base, rec.preset),
            (Tier::T3, "veryhigh", "custom")
        );
        assert_eq!(rec.get(CONSOLE), Some("series-x"));
        assert_eq!(rec.get(X_RES), Some("1440"));
        assert_eq!(rec.get(DLSS), Some("quality"));
        assert_eq!(
            (rec.get(FRAMEGEN), rec.get(FG_TYPE)),
            (Some("2"), Some("auto"))
        );
        assert!(rec.reasons.iter().any(|r| r.contains("ray tracing off")));
        assert!(rec.notes.iter().any(|n| n.contains("page file")));
        // On a 1080p monitor: 1920x1080 to 2560x1440.
        let low = recommend(&pc("NVIDIA GeForce RTX 4080", NVIDIA, 15_280, 1080, 60));
        assert_eq!(low.get(X_RES), Some("1080to1440"));
        // No GPU scheduling: no frame generation.
        let mut off = pc("NVIDIA GeForce RTX 4080", NVIDIA, 15_280, 1440, 165);
        off.hags = Some(false);
        assert_eq!(recommend(&off).get(FRAMEGEN), Some("0"));
    }

    #[test]
    fn big_cards_get_max_rows_without_ray_tracing() {
        let four_k = recommend(&pc("NVIDIA GeForce RTX 5090", NVIDIA, 30_000, 2160, 120));
        only_f1_rows(&four_k);
        assert_eq!(
            (four_k.tier, four_k.base, four_k.preset),
            (Tier::T4, "max", "custom")
        );
        assert_eq!(
            (four_k.get(X_RES), four_k.get(DLSS)),
            (Some("4k"), Some("dlaa"))
        );
        let mut big_ram = pc("NVIDIA GeForce RTX 5090", NVIDIA, 30_000, 1440, 120);
        big_ram.ram_mb = 64 * 1024;
        let qhd = recommend(&big_ram);
        assert_eq!(qhd.get(X_RES), Some("1440"));
        assert!(qhd.notes.iter().all(|n| !n.contains("page file")));
    }

    #[test]
    fn caps_by_generation_laptop_and_memory() {
        // A 24 GB RTX 3090: tier 2 settings, no DLSS frame generation.
        let ampere = recommend(&pc("NVIDIA GeForce RTX 3090", NVIDIA, 22_800, 2160, 144));
        only_f1_rows(&ampere);
        assert_eq!(
            (ampere.budget_tier, ampere.tier, ampere.preset),
            (Tier::T4, Tier::T2, "medium")
        );
        assert_eq!(ampere.get(FRAMEGEN), Some("0"));
        assert!(
            ampere
                .reasons
                .iter()
                .any(|r| r.contains("RTX 30 series: fps follows the generation")
                    && r.contains("at most tier 2"))
        );
        // A 12 GB laptop: tier 1.
        let laptop = recommend(&pc(
            "NVIDIA GeForce RTX 5070 Ti Laptop GPU",
            NVIDIA,
            11_000,
            1440,
            240,
        ));
        only_f1_rows(&laptop);
        assert_eq!(
            (laptop.tier, laptop.preset, laptop.get(FRAMEGEN)),
            (Tier::T1, "low", Some("0"))
        );
        // 16 GB of memory: tier 1 whatever the card.
        let mut small = pc("NVIDIA GeForce RTX 4080", NVIDIA, 15_280, 1440, 165);
        small.ram_mb = 16 * 1024 - 200;
        let rec = recommend(&small);
        only_f1_rows(&rec);
        assert_eq!(
            (rec.budget_tier, rec.tier, rec.preset, rec.get(CONSOLE)),
            (Tier::T3, Tier::T1, "low", Some("series-s"))
        );
        assert!(
            rec.reasons
                .iter()
                .any(|r| r.contains("16 GB PCs") && r.contains("player reports, Dec 2026"))
        );
    }

    #[test]
    fn smallest_cards_get_ultra_performance() {
        let rec = recommend(&pc(
            "NVIDIA GeForce RTX 4050 Laptop GPU",
            NVIDIA,
            5_116,
            1080,
            144,
        ));
        only_f1_rows(&rec);
        assert_eq!(
            (rec.tier, rec.base, rec.preset),
            (Tier::T0, "ultra", "custom")
        );
        assert_eq!(
            (rec.get(CONSOLE), rec.get(S_RES), rec.get(DLSS)),
            (Some("series-s"), Some("360"), Some("ultraperformance"))
        );
        assert_eq!(
            (
                rec.get("DARNER_MENU_TEXTURE_QUALITY"),
                rec.get("DARNER_TEXTURE_QUALITY")
            ),
            (None, Some("low"))
        );
        assert_eq!(rec.get(FRAMEGEN), Some("0"));
    }

    #[test]
    fn cards_without_dlss_play_series_s_at_720() {
        for (name, vendor) in [
            ("AMD Radeon RX 7900 XTX", AMD),
            ("Intel(R) Arc(TM) A770 Graphics", INTEL),
            ("NVIDIA GeForce GTX 1080 Ti", NVIDIA),
        ] {
            let rec = recommend(&pc(name, vendor, 22_000, 2160, 144));
            only_f1_rows(&rec);
            assert_eq!(rec.tier, Tier::T2, "{name}");
            assert_eq!(rec.get(CONSOLE), Some("series-s"), "{name}");
            assert_eq!(
                (rec.get(S_RES), rec.get(DLSS)),
                (Some("720"), Some("off")),
                "{name}"
            );
            assert_eq!(rec.get(FRAMEGEN), Some("0"));
            assert_eq!(rec.preset, "custom");
            assert_eq!(
                rec.reasons.iter().any(|r| r.contains("no player data")),
                vendor != NVIDIA,
                "{name}"
            );
        }
        let small = recommend(&pc("AMD Radeon RX 6500 XT", AMD, 3_500, 1080, 60));
        only_f1_rows(&small);
        assert_eq!(
            (small.tier, small.get(S_RES), small.get(DLSS)),
            (Tier::T0, Some("720"), Some("off"))
        );
        let none = recommend(&Hardware::default());
        only_f1_rows(&none);
        assert_eq!((none.tier, none.get(DLSS)), (Tier::T0, Some("off")));
    }

    #[test]
    fn budget_estimated_when_windows_gives_none() {
        let mut hw = pc("NVIDIA GeForce RTX 4080", NVIDIA, 0, 1440, 60);
        if let Some(g) = hw.gpu.as_mut() {
            g.budget_mb = None;
            g.dedicated_mb = 16 * 1024;
        }
        let rec = recommend(&hw);
        assert_eq!(
            (rec.budget_mb, rec.budget_known, rec.tier),
            (15_286, false, Tier::T3)
        );
        assert!(rec.reasons[0].contains("estimated"));
    }

    #[test]
    fn commit_notes() {
        let mut hw = pc("NVIDIA GeForce RTX 4080", NVIDIA, 15_280, 1440, 60);
        hw.commit_free_mb = 20 * 1024;
        let rec = recommend(&hw);
        assert!(
            rec.notes
                .iter()
                .any(|n| n.contains("DARNER_PIPELINE_WORKERS=2"))
        );
        assert!(rec.notes.iter().any(|n| n.contains("12-30 fps")));
        assert!(rec.settings.iter().all(|(k, _)| !k.contains("PIPELINE")));
    }

    #[test]
    fn the_players_own_rows_win() {
        let rec = recommend(&pc("NVIDIA GeForce RTX 4080", NVIDIA, 15_280, 1440, 165));
        let lines = settings::parse(
            "DARNER_MENU_DLSS=dlaa\r\nDARNER_MENU_FRAMEGEN=3\r\nDARNER_PANEL=1\r\n",
        );
        let (write, kept) = to_write(&rec, &lines, Fill::Unset);
        // A picture row saved: the whole preset group stays the player's.
        assert!(write.iter().all(|(k, _)| !picture_row(k)), "{write:?}");
        assert!(
            kept.contains(&DLSS) && kept.contains(&settings::PRESET) && kept.contains(&FRAMEGEN)
        );
        assert_eq!(write, [(FG_TYPE, "auto"), (FPS, "1000")]);
        // Nothing saved: all of it.
        let (all, none) = to_write(&rec, &[], Fill::Unset);
        assert_eq!((all, none.len()), (rec.settings.clone(), 0));
        // Asked to apply: all of it over the player's.
        let (all, none) = to_write(&rec, &lines, Fill::All);
        assert_eq!((all, none.len()), (rec.settings.clone(), 0));
    }

    #[test]
    fn written_through_the_menus_merge() {
        let dir = tempfile::tempdir().unwrap();
        let file = settings::file_in(dir.path());
        std::fs::write(&file, "DARNER_MENU_DLSS=dlaa\r\nDARNER_PANEL=1\r\n").unwrap();
        let rec = recommend(&pc("NVIDIA GeForce RTX 4080", NVIDIA, 15_280, 1440, 165));
        let (write, _) = to_write(&rec, &settings::read(&file).unwrap(), Fill::Unset);
        settings::write(&file, &write).unwrap();
        let lines = settings::read(&file).unwrap();
        assert_eq!(settings::saved(&lines, DLSS), Some("dlaa"));
        assert_eq!(settings::saved(&lines, "DARNER_PANEL"), Some("1"));
        assert_eq!(settings::saved(&lines, FG_TYPE), Some("auto"));
        assert_eq!(settings::saved(&lines, settings::PRESET), None);
        let (write, _) = to_write(&rec, &lines, Fill::All);
        settings::write(&file, &write).unwrap();
        let lines = settings::read(&file).unwrap();
        assert_eq!(settings::saved(&lines, DLSS), Some("quality"));
        assert_eq!(settings::saved(&lines, settings::PRESET), Some("custom"));
        assert_eq!(settings::saved(&lines, "DARNER_PANEL"), Some("1"));
    }
    #[test]
    fn the_auto_mark_says_what_is_still_auto() {
        let value = auto_mark_value(
            Tier::T1,
            &[
                (settings::PRESET, "low"),
                (DLSS, "performance"),
                (AUTO_KEY, "x"),
            ],
        );
        assert_eq!(
            value,
            "tier=1;DARNER_MENU_PRESET=low;DARNER_MENU_DLSS=performance"
        );
        let text = format!(
            "DARNER_MENU_PRESET=low
DARNER_MENU_DLSS=quality
DARNER_PANEL=1
{AUTO_KEY}={value}
"
        );
        let lines = settings::parse(&text);
        let mark = auto_mark(&lines).unwrap();
        assert_eq!((mark.tier, mark.pick(DLSS)), (Some(1), Some("performance")));
        assert_eq!(origin(settings::PRESET, &lines), Origin::Auto);
        assert_eq!(origin(DLSS, &lines), Origin::Player);
        assert_eq!(origin("DARNER_PANEL", &lines), Origin::Player);
        assert_eq!(origin(FPS, &lines), Origin::Unset);
        assert_eq!(auto_mark(&settings::parse("DARNER_PANEL=1")), None);
        let change = changes(&lines, &[(DLSS, "performance"), (settings::PRESET, "low")]);
        assert_eq!(
            change,
            [Change {
                key: DLSS,
                old: Some("quality".to_owned()),
                was: Origin::Player,
                new: "performance"
            }]
        );
        let rec = recommend(&pc(
            "NVIDIA GeForce RTX 2070 SUPER",
            NVIDIA,
            7_400,
            1440,
            144,
        ));
        assert!(summary(&rec).starts_with("Auto-detected base settings for your PC: tier 1"));
        assert!(summary(&rec).ends_with("You can change any of them, or run auto-detect again."));
        // F1's one line: no tier, no reasons, no jargon.
        assert_eq!(short_summary(&rec), format!("Preset {} for 7.2 GB video memory, RTX 20 series", rec.preset));
    }

    /// Resizable BAR from Vulkan's memory types: a CPU-writable video memory heap over 256 MB
    /// is on (full from 90 % of the card), 256 MB or none is off.
    #[test]
    fn resizable_bar_by_the_cpu_window() {
        const MB: u64 = 1 << 20;
        let (local, both) = (VK_DEVICE_LOCAL, VK_DEVICE_LOCAL | VK_HOST_VISIBLE);
        let host = VK_HOST_VISIBLE | 4; // host-visible, coherent: system memory
        // An 8 GB card without it: the old 256 MB window (NVIDIA shows 224-256 MB).
        let off = [(local, 8192 * MB), (host, 16384 * MB), (both, 256 * MB)];
        let (bar, why) = bar_of(&off, 8192);
        assert_eq!(bar, ResizableBar::Off);
        assert!(why.contains("256 MB"), "{why}");
        assert_eq!(
            bar_of(&[(local, 8192 * MB), (host, 16384 * MB)], 8192).0,
            ResizableBar::Off
        );
        // With it: the whole card (a little under, as drivers report it).
        let (bar, why) = bar_of(&[(local, 8192 * MB), (both, 8000 * MB)], 8192);
        assert_eq!(bar, ResizableBar::On);
        assert!(why.contains("8000 MB (full"), "{why}");
        let (bar, why) = bar_of(&[(both, 2048 * MB)], 16384);
        assert_eq!(bar, ResizableBar::On);
        assert!(why.contains("partial"), "{why}");
        assert_eq!(bar_of(&[(both, 257 * MB)], 0).0, ResizableBar::On);
    }

    /// GPU upload heaps: too old a Windows build says so (not the BIOS); a new one needs the
    /// Resizable BAR.
    #[test]
    fn upload_heaps_by_windows_build_and_bar() {
        let (heaps, why) = upload_heaps(Some(22631), ResizableBar::On);
        assert_eq!(heaps, UploadHeaps::No);
        assert!(why.contains("too old"), "{why}");
        assert_eq!(
            upload_heaps(Some(26079), ResizableBar::Off).0,
            UploadHeaps::No
        );
        assert_eq!(
            upload_heaps(Some(26080), ResizableBar::On).0,
            UploadHeaps::Yes
        );
        assert_eq!(
            upload_heaps(Some(26320), ResizableBar::Off).0,
            UploadHeaps::No
        );
        assert_eq!(
            upload_heaps(Some(26320), ResizableBar::Unknown).0,
            UploadHeaps::Unknown
        );
        assert_eq!(upload_heaps(None, ResizableBar::On).0, UploadHeaps::Unknown);
    }

    /// The Resizable BAR changes no pick; it is a note, tier 1's naming the measured PC.
    #[test]
    fn resizable_bar_is_only_a_note() {
        let mut hw = pc("NVIDIA GeForce RTX 2070 SUPER", NVIDIA, 7_300, 1080, 60);
        let unknown = recommend(&hw);
        hw.rebar = ResizableBar::Off;
        hw.rebar_why = "CPU window into video memory 256 MB, the old size (Vulkan)".to_owned();
        let off = recommend(&hw);
        assert_eq!(off.settings, unknown.settings);
        assert_eq!(off.reasons, unknown.reasons);
        assert!(
            off.notes
                .iter()
                .any(|n| n.starts_with("Resizable BAR off (CPU window")
                    && n.contains("measured tier 1")),
            "{:?}",
            off.notes
        );
        hw.rebar = ResizableBar::On;
        assert!(
            recommend(&hw)
                .notes
                .iter()
                .any(|n| n.starts_with("Resizable BAR on:"))
        );
    }
}
