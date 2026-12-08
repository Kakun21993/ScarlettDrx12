//! The F1 settings menu. F1 shows and hides it while our window has the
//! focus; Up/Down pick a setting, Left/Right change it, Enter runs the line
//! picked (save, save and restart, preload shaders, clear the shader cache,
//! reset, close), Esc closes. Preloading saves, ends this run and has the
//! launcher make every shader before the title starts again
//! (`DARNER_PRELOAD=1`, `darner preload`); clearing does the same but has it
//! delete the shaders and pipelines made so far instead
//! (`DARNER_CLEAR_SHADERS=1`, `darner clear-shaders`). Both ask for a second
//! Enter first. While it is
//! shown the title sees no keyboard (`crate::SETTINGS_MENU_OPEN`, read by the
//! input module). By default a pad still works. With `DARNER_MENU_PAD=1`,
//! press both stick buttons on the physical pad in slot 0 to toggle F1. Use the D-pad to
//! navigate, A to select, and B to go back.
//!
//! The settings are read once at start, so a change is saved at once (as well as by the save
//! lines) to the file
//! `DARNER_MENU_FILE` names (`scripts\build-darner.ps1` sets it to
//! `darner-settings.txt` in the repository's folder and applies it at every
//! start) and takes effect at the next start; "SAVE AND RESTART" starts the
//! launcher again (`DARNER_MENU_PLAY`, with `DARNER_MENU_ARGS`) and ends
//! this run. The `DARNER_MENU_...` settings are the launcher's own choices
//! (DLSS mode, frame generation, frame rate, console, picture size), which it
//! turns into the layer's switches; the others are the switches themselves.
//!
//! In every build, as the stats panel is. Drawn as that panel is (`font.rs`):
//! anti-aliased text in the theme's colours on a dark box, scaled by the
//! picture's height (95% to 275%; `DARNER_UI_PCT`, 50 or more, sets the scale
//! itself), copied onto the swap chain's buffer in the middle of the picture.
//! The mouse works it too: the row under it is picked, and a left click changes or runs a
//! target only when released over the same target where it began. A right click goes back;
//! the wheel scrolls the list as a desktop list scrolls (the list stays put under the mouse;
//! it moves only for the wheel or for a step past its edge). An arrow key held down repeats.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_DOWN, VK_ESCAPE, VK_F1, VK_LBUTTON, VK_LEFT, VK_RBUTTON, VK_RETURN, VK_RIGHT, VK_UP,
};

use super::font::{Canvas, Face, Rgb, border, bpp, glyph, layout_scale, s, shadow, text_px, theme, ui_scale};
use darner_core::i18n::{LANGUAGE, saved_language, text as tr};
use super::{Host, HostList, transition};

/// The longest line of text in the box, in characters: what a row does, a note.
const COLUMNS: u32 = 60;
/// The rows of the list shown at once: a longer list scrolls, the row picked in its middle.
/// The tabs (the PAGE row) and the actions' buttons are drawn apart from them.
const ROWS: usize = 9;

/// The lists the box shows, each scrolled on its own ([`Menu::tops`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum List {
    /// The settings of the page shown (between the tabs and the buttons).
    Main = 0,
    /// The saves IMPORT lists.
    Pick = 1,
    /// KEY BINDINGS.
    Binds = 2,
    /// AUTO-DETECT's changes.
    Auto = 3,
}

/// The first line shown of a list of `total` lines, `shown` at once, with line `at` picked
/// and line `top` shown first before: the list stays where it was, and moves only as far as
/// it must to show the line picked (a step past the bottom edge moves it one line, a jump
/// round the end moves it to that end), never past its end.
fn first_shown(top: usize, at: usize, total: usize, shown: usize) -> usize {
    top.clamp((at + 1).saturating_sub(shown), at).min(total.saturating_sub(shown))
}

/// The lines one wheel click scrolls, as Windows' mouse setting has it (3 by default;
/// "one screen at a time" scrolls the `shown` lines), at least one.
fn wheel_lines(shown: usize) -> usize {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SPI_GETWHEELSCROLLLINES, SystemParametersInfoW};
        const WHEEL_PAGESCROLL: u32 = u32::MAX;
        let mut lines: u32 = 3;
        // SAFETY: SPI_GETWHEELSCROLLLINES writes one UINT to the pointer given.
        let ok = unsafe { SystemParametersInfoW(SPI_GETWHEELSCROLLLINES, 0, (&raw mut lines).cast(), 0) };
        if ok != 0 {
            return if lines == WHEEL_PAGESCROLL { shown.max(1) } else { (lines as usize).max(1) };
        }
    }
    let _ = shown;
    3
}
/// The lines of the box as text (`View::lines`): a title, a help line, a blank, the rows
/// shown, a blank, what the line picked does (`ABOUT`, else blank), a note and the
/// repository's link.
#[cfg(test)]
const LINES: u32 = ROWS as u32 + 9;
/// The box's title.
const TITLE: &str = "menu.title";
/// The action that preloads shaders, and what is said of it while it is picked.
const PRELOAD: usize = 0;
const ABOUT_PRELOAD: [&str; 3] = [
    "menu.help.preload.1",
    "menu.help.preload.2",
    "menu.help.preload.3",
];
/// The action that deletes the shaders and pipelines made so far (`DARNER_CLEAR_SHADERS=1` at
/// the start it asks for, `darner clear-shaders`), and what is said of it while it is picked.
const CLEAR: usize = 1;
// The first start after a clear may draw without parts of the picture (a head, in a
// test of the same clear on an RTX 4070: pipelines not made yet, as on a fresh
// install); the next start, or a preload, has them (#629).
const ABOUT_CLEAR: [&str; 3] = [
    "menu.help.clear.1",
    "menu.help.clear.2",
    "menu.help.clear.3",
];
/// The note after the first Enter on it: the second one does it.
const CONFIRM_CLEAR: &str = "menu.confirm.clear_shaders";
/// The line that sets every setting back to the play defaults.
const RESET: usize = 2;
/// The actions that export and import the game's save (`crate::save_share`), and what is said
/// of them while they are picked.
const EXPORT: usize = 3;
const IMPORT: usize = 4;
/// The action that runs auto-detect again (`crate::rig`): it saves its picks for every row at
/// once and shows what changed, old -> new, with UNDO ([`AutoDone`]). No question first: the
/// change can be undone. An action the player picks, so no switch turns it on; auto-detect
/// never runs by itself in the game.
const AUTO: usize = 5;
/// The action that zips the logs for a bug report (`crate::log_zip`), and what is said of it
/// while it is picked.
const LOGS: usize = 6;
const ABOUT_LOGS: [&str; 3] = [
    "ZIPS THE NEWEST PLAY LOG AND CRASH LOGS AND SHOWS THE ZIP",
    "IN FILE EXPLORER: ATTACH THAT ZIP TO YOUR ISSUE REPORT.",
    "NO SAVES, SETTINGS OR GAME FILES GO IN IT.",
];
/// The note while the logs are zipped (on a thread of its own: a large log takes a moment).
const ZIPPING_LOGS: &str = "ZIPPING THE LOGS, ONE MOMENT";
/// The notes when the zip thread is done: the zip is made, no log was found, or it failed.
const ZIPPED_LOGS: &str = "FILE EXPLORER OPENS WITH THE ZIP";
const NO_LOGS_FOUND: &str = "NO LOG FOUND: NOTHING WAS ZIPPED";
/// What the zip thread says when it is done, taken by [`Menu::frame`] into the note.
static ZIP_DONE: Mutex<Option<String>> = Mutex::new(None);

/// The note for how zipping the logs went; `true`: the zip is made and should be shown.
fn zip_note(outcome: &std::io::Result<(PathBuf, Vec<String>)>) -> (String, bool) {
    use std::io::ErrorKind;
    match outcome {
        Ok((_, names)) if names.is_empty() => (NO_LOGS_FOUND.to_owned(), false),
        Ok(_) => (ZIPPED_LOGS.to_owned(), true),
        Err(e) if e.kind() == ErrorKind::NotFound && e.to_string() == "no logs found" => (NO_LOGS_FOUND.to_owned(), false),
        Err(e) => {
            let why = match e.kind() {
                ErrorKind::PermissionDenied => "ACCESS DENIED",
                ErrorKind::StorageFull | ErrorKind::QuotaExceeded => "DISK FULL",
                ErrorKind::NotFound => "A LOG OR FOLDER IS GONE",
                _ => "SEE THE LOG FILE",
            };
            (format!("ZIP FAILED: {why}"), false)
        }
    }
}
const AUTO_TITLE: &str = "AUTO-DETECT";
const AUTO_HELP: &str = "UP/DOWN PICK  ENTER SELECTS";
/// With a pad driving F1 (as IMPORT SAVE's list does).
const AUTO_HINT_PAD: &str = "ESC OR B/CIRCLE GOES BACK";
const AUTO_HELP_PAD: &str = "UP/DOWN PICK   ENTER OR A/CROSS SELECTS";
const AUTO_UNDO: &str = "UNDO: PUT MY OLD SETTINGS BACK";
const AUTO_SAME: &str = "NO SETTING CHANGED";
const ABOUT_AUTO: [&str; 3] = [
    "SETS EVERY SETTING AGAIN FROM THIS PC: ITS CARD, VIDEO",
    "MEMORY, RAM AND MONITOR. EACH CHANGE IS SHOWN, WITH UNDO.",
    "",
];
const ABOUT_AUTO_DONE: [&str; 3] = [
    "AMBER (YOURS): YOUR OWN VALUE WAS REPLACED.",
    "(AUTO): AUTO-DETECT SET THE OLD VALUE.",
    "UNDO WORKS UNTIL YOU LEAVE THIS LIST OR CLOSE F1.",
];
const ABOUT_EXPORT: [&str; 3] = [
    "menu.help.export.1",
    "menu.help.export.2",
    "menu.help.export.3",
];
const ABOUT_IMPORT: [&str; 3] = [
    "menu.help.import.1",
    "menu.help.import.2",
    "menu.help.import.3",
];
/// The list IMPORT SAVE opens: the saves in `Saves`, then a line back to the settings.
const PICK_TITLE: &str = "menu.import.title";
const PICK_HINT: &str = "menu.navigation.escape_back";
const PICK_HELP: &str = "menu.import.help";
const PICK_NONE: &str = "menu.import.none";
const PICK_BACK: &str = "menu.navigation.back_to_settings";
const ABOUT_PICK: [&str; 3] = [
    "menu.help.pick.1",
    "menu.help.pick.2",
    "menu.help.pick.3",
];
/// The note after the first Enter on a save in the list: the second one imports it.
const CONFIRM_IMPORT: &str = "menu.confirm.import";
/// The longest save name shown in the list.
const IMPORT_NAME: usize = 56;

/// A save's file name as the menu's letters can show it.
fn shown_name(name: &str) -> String {
    name.chars()
        .map(|c| c.to_ascii_uppercase())
        .map(|c| if c.is_ascii() && glyph(c as u8) != glyph(b'#') { c } else { '-' })
        .take(IMPORT_NAME)
        .collect()
}

/// The setting that turns MFG Unlocker on, and what is said of it while it is picked.
const MFG: &str = "DARNER_MFG_UNLOCKER";
/// The setting that forces 3x DLSS frame generation on an RTX 40 card through MFG Unlocker, and
/// what is said of it while it is picked.
const FORCE_MFG: &str = "DARNER_FORCE_MFG_RTX40";
const ABOUT_FORCE_MFG: [&str; 3] = [
    "menu.help.force_mfg.1",
    "menu.help.force_mfg.2",
    "menu.help.force_mfg.3",
];
const ABOUT_MFG: [&str; 3] = [
    "menu.help.mfg.1",
    "menu.help.mfg.2",
    "menu.help.mfg.3",
];
/// The DLSS setting, and what is said while it is picked on in a start without NVIDIA's files.
const DLSS: &str = "DARNER_MENU_DLSS";
const ABOUT_NO_DLSS: [&str; 3] = [
    "menu.help.no_dlss.1",
    "menu.help.no_dlss.2",
    "menu.help.no_dlss.3",
];
/// Frame generation that this run did not start with: it is made ready only at a start with it
/// on (a start with it ready but off held some PCs at 14 fps, #515, #574), so turning it on takes
/// a restart; a run started with it on changes it, or turns it off, live.
const ABOUT_FRAMEGEN_RESTART: [&str; 3] = [
    "menu.help.framegen_restart.1",
    "menu.help.framegen_restart.2",
    "menu.help.framegen_restart.3",
];
const FRAMEGEN: &str = "DARNER_MENU_FRAMEGEN";
const REFLEX: &str = "DARNER_REFLEX";
const ABOUT_REFLEX_RESTART: [&str; 3] = [
    "menu.help.reflex_restart.1",
    "menu.help.reflex_restart.2",
    "menu.help.reflex_restart.3",
];
/// The console, and the picture row of each: only the one of the console picked is shown.
const CONSOLE: &str = "DARNER_MENU_CONSOLE";
const X_RES: &str = "DARNER_MENU_RES";
/// The shape of the Series X 1440p picture (apps\darner\src\native_1440p.rs, `for_aspect`).
const ASPECT: &str = "DARNER_ASPECT";
const S_RES: &str = "DARNER_MENU_S_RES";
/// The Series S picture's size (the output; `S_RES` is the scene's).
const S_OUT: &str = "DARNER_MENU_S_OUT";
/// Shown when 3840x2160 is picked: the one run of it (2026-12-02) peaked at
/// 5.6 GB of the card's memory, too near an 8 GB card's budget to trust.
const S_OUT_4K_NOTE: &str = "menu.notice.series_s_4k";
/// The top row: a whole set of the rows below it at once (`PRESETS`).
const PRESET: &str = "DARNER_MENU_PRESET";
/// Which corner the frame-rate line and the stats panel are in ([`hud_right`], [`hud_bottom`]).
const HUD_SIDE: &str = "DARNER_HUD_SIDE";
/// Said while a preset is shown that Enter has not applied.
const PRESET_ASK: &str = "menu.notice.apply_preset";
/// Said once Enter applied one, so a preset never changes the picture rows unseen.
const PRESET_DONE: &str = "menu.notice.preset_applied";
/// Ray tracing in one row: off, the game's own in shaders (`DARNER_BVH_BUILDER`), or the
/// card's ray tracing cores (`DARNER_HW_RT`); apps\darner\src\play.rs sets the two.
const RT: &str = "DARNER_MENU_RT";
/// The row under PRESETS that picks the page of rows shown ([`page_of`]). Only the menu
/// reads it: it is never saved, and every start opens on the first page.
const PAGE: &str = "DARNER_MENU_PAGE";
const PRELOAD_JOBS: &str = "DARNER_PRELOAD_JOBS";

/// The page a row is on (PRESETS and PAGE are on every page).
fn page_of(var: &str) -> &'static str {
    match var {
        X_RES | ASPECT | S_RES | S_OUT | CONSOLE | DLSS | RT | REFLEX | ADAPTER | "DARNER_DLSS_PRESET" | SHARPEN | SHARPENER | MIP_BIAS | "DARNER_MENU_FPS" => "picture",
        "DARNER_NO_VIGNETTE" | "DARNER_NO_AIM_VIGNETTE" | "DARNER_NO_SCREEN_GRADIENT" | "DARNER_NO_SCREEN_OVERLAY" | "DARNER_NO_LENS_FLARE" | "DARNER_NO_DOF" | "DARNER_WEATHER" => "effects",
        "DARNER_AMBIENT" | "DARNER_SHADOW_LIFT" | "DARNER_EXPOSURE" | "DARNER_PROBE_NEUTRAL" | "DARNER_AMBIENT_SPECULAR"
        | "DARNER_AMBIENT_AIR" | "DARNER_WATER_LIGHT" | "DARNER_LEAVE_OUT" | "DARNER_PAINTED_EVERY" => "lighting",
        "DARNER_INPLACE_VIEW" | "DARNER_VRAM_BUDGET_MB" | "DARNER_SOFT_VIEWS" | "DARNER_TEXTURE_NO_WAIT"
        | "DARNER_TEXTURE_QUALITY" | "DARNER_WC_NO_BACK" | "DARNER_GPU_UPLOAD" => "memory",
        FRAMEGEN | "DARNER_MENU_FG_TYPE" | "DARNER_MOVIE_GATE" | MFG | FORCE_MFG => "framegen",
        "DARNER_ADVISOR" | "DARNER_FPS_LINE" | HUD_SIDE | "DARNER_FULLSCREEN" | "DARNER_HDR" | LANGUAGE | "DARNER_SKIP_BINK" => "display",
        v if v == "DARNER_PANEL" || v.starts_with("DARNER_PANEL_") => "stats",
        "DARNER_CONTROLS" | "DARNER_MOUSE_CAPTURE" | "DARNER_MNK" | BINDS | "DARNER_VEHICLE_AUTO_CENTER"
        | "DARNER_IME_ENGLISH" | "DARNER_KEY_STICK_MENU" => "controls",
        HOME_ROW | CACHE_ROW | PRELOAD_JOBS => "tools",
        // The rows of switches that had none (their block in `ITEMS`).
        "DARNER_HW_RT_HOST" | "DARNER_HW_RT_POSITIONS" | "DARNER_HW_RT_COMPACT" => "picture",
        "DARNER_TEARING" | "DARNER_PACE" | "DARNER_KEEP_AWAKE" | "DARNER_PAUSE_IDLE_SECS" | "DARNER_DARK_TITLE"
        | "DARNER_SKIP_START" | "DARNER_DSP_GAIN" => "display",
        "DARNER_MOUSE_INVERT_Y" | "DARNER_WHEEL_SCROLL_INVERT" | "DARNER_MAP_DRAG_INVERT" | "DARNER_NATIVE_MOUSE"
        | "DARNER_PROMPTS" | "DARNER_DUALSENSE" | "DARNER_DS_TRIGGERS" | "DARNER_DS_TRIGGER_STRENGTH" | "DARNER_DS_HAPTICS" | "DARNER_GENERIC_PADS"
        | "DARNER_HID_PADS" => "controls",
        "DARNER_AMBIENT_CHROMA_SCRUB" | "DARNER_MIRROR_AMBIENT" => "lighting",
        "DARNER_RAM_TRIM" | "DARNER_PIPELINE_RELEASE" | "DARNER_TEXSPK_PASS_MS" | "DARNER_AUDIO_HEAP_LOCK" => "memory",
        _ => "advanced",
    }
}
/// The Series S scene sizes and the DLSS mode of each (the picture is 1920x1080). Only DLSS
/// changes it: the title's own FidelityFX path from 540 stopped it at the start (0xc0000094,
/// a division by zero in the title, 2026-11-28), so with DLSS off the scene stays at 720.
/// No 1080 and no DLAA: with its scene at 1920x1080 the Series S title stops during the boot
/// screens (`streamline::Mode::on_console`, #707, #710).
const S_MODES: [(&str, &str); 4] = [("720", "quality"), ("626", "balanced"), ("540", "performance"), ("360", "ultraperformance")];
const ABOUT_S_RES: [&str; 3] = [
    "menu.help.s_res.1",
    "menu.help.s_res.2",
    "menu.help.s_res.3",
];
/// The note after the first Enter on it: the second one does it.
const CONFIRM_PRELOAD: &str = "menu.confirm.preload";
/// The last line of the box: where this build comes from.
const REPO: &str = "GIT.GTAHUB.ST/TRUSTNO1/DARNER";
const UPLOADS: usize = 4;

/// A setting: the variable, its name in the menu, the values it takes
/// (`""`: not set, the build's own default), and whether a change applies at once.
struct Item {
    var: &'static str,
    label: &'static str,
    values: &'static [(&'static str, &'static str)],
    live: bool,
}

impl Item {
    /// Cards, folders and precompile worker counts depend on the PC.
    fn values(&self) -> &'static [(&'static str, &'static str)] {
        match self.var {
            ADAPTER => adapters(),
            HOME_ROW => folder_choices(false),
            CACHE_ROW => folder_choices(true),
            PRELOAD_JOBS => preload_workers(),
            LANGUAGE => language_choices(),
            _ => self.values,
        }
    }
}

/// The Darner folder (settings, saves, logs, downloads; `DARNER_HOME`) and the shader cache
/// folder (`DARNER_CACHE_DIR`) picked here. They are kept in `%LOCALAPPDATA%\darner\folders.txt`,
/// not in the settings file (which lives in the Darner folder); the next start puts them in use
/// and moves the old folders' files (`darner_core::folders`).
const HOME_ROW: &str = "DARNER_MENU_HOME";
const CACHE_ROW: &str = "DARNER_MENU_CACHE_DIR";
/// The file and its keys (`darner_core::folders`).
const FOLDERS_FILE: &str = "folders.txt";
const FOLDER_KEYS: [(&str, &str, &str); 2] =
    [(HOME_ROW, "DARNER_HOME", "MOVE_HOME_FROM"), (CACHE_ROW, "DARNER_CACHE_DIR", "MOVE_CACHE_FROM")];

fn folders_file() -> Option<std::path::PathBuf> {
    std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()).map(|b| std::path::PathBuf::from(b).join("darner").join(FOLDERS_FILE))
}

/// The file's `KEY=value` lines, the last of a key kept.
fn folder_lines() -> Vec<(String, String)> {
    let text = folders_file().and_then(|f| std::fs::read_to_string(f).ok()).unwrap_or_default();
    let mut all: Vec<(String, String)> = Vec::new();
    for (k, v) in text.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.split_once('=')) {
        let (k, v) = (k.trim().to_owned(), v.trim().to_owned());
        all.retain(|(old, _)| *old != k);
        all.push((k, v));
    }
    all
}

/// The folder the file names for a row, empty for the default.
fn picked_folder(row: &str) -> String {
    let Some((_, key, _)) = FOLDER_KEYS.iter().find(|(r, _, _)| *r == row) else { return String::new() };
    folder_lines().into_iter().find(|(k, _)| k == key).map(|(_, v)| v).unwrap_or_default()
}

/// The home in use and the cache root selected at startup, including a cache set in darner.toml.
fn folders_in_use() -> (std::path::PathBuf, Option<std::path::PathBuf>) {
    let set = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(std::path::PathBuf::from);
    let home = set("DARNER_HOME").or_else(|| set("LOCALAPPDATA").map(|b| b.join("darner"))).unwrap_or_default();
    (home, crate::pipeline::cache_root())
}

/// A folder as the menu's letters can show it (they have no backslash).
fn shown_folder(path: &str) -> String {
    path.replace('\\', "/").chars().map(|c| if c.is_ascii() { c.to_ascii_uppercase() } else { '?' }).collect()
}

/// The choices of a folder row: the default, then a folder on each fixed drive with its free
/// space (`X:\darner`, or `X:\darner-cache` for the cache), and the picked one if it is none
/// of those.
fn folder_choices(cache: bool) -> &'static [(&'static str, &'static str)] {
    static HOME: std::sync::OnceLock<&'static [(&'static str, &'static str)]> = std::sync::OnceLock::new();
    static CACHE: std::sync::OnceLock<&'static [(&'static str, &'static str)]> = std::sync::OnceLock::new();
    (if cache { &CACHE } else { &HOME }).get_or_init(|| {
        let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
        let mut all: Vec<(&'static str, &'static str)> =
            vec![("", if cache { "menu.option.shader_cache_folder.default" } else { "menu.option.data_folder.default" })];
        for (letter, free_gb) in fixed_drives() {
            let path = if cache { format!("{letter}:\\darner-cache") } else { format!("{letter}:\\darner") };
            let shown = darner_core::i18n::format("menu.folder.available_space", &[&shown_folder(&path), &free_gb]);
            all.push((leak(path), leak(shown)));
        }
        let picked = picked_folder(if cache { CACHE_ROW } else { HOME_ROW });
        if !picked.is_empty() && !all.iter().any(|(v, _)| v.eq_ignore_ascii_case(&picked)) {
            let shown = shown_folder(&picked);
            all.push((leak(picked), leak(shown)));
        }
        Box::leak(all.into_boxed_slice())
    })
}

/// The PC's fixed drives (no USB sticks, network or CD drives) and their free space in GB.
#[cfg(windows)]
fn fixed_drives() -> Vec<(char, u64)> {
    use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives};
    const DRIVE_FIXED: u32 = 3;
    // SAFETY: no arguments.
    let mask = unsafe { GetLogicalDrives() };
    let mut all = Vec::new();
    for i in 0..26u8 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i) as char;
        let root: Vec<u16> = format!("{letter}:\\").encode_utf16().chain([0]).collect();
        // SAFETY: a NUL-terminated root path of ours.
        if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED {
            continue;
        }
        let mut free = 0u64;
        // SAFETY: as above; one out value of ours, the others may be null.
        if unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) } == 0 {
            continue;
        }
        all.push((letter, free >> 30));
    }
    all
}

#[cfg(not(windows))]
fn fixed_drives() -> Vec<(char, u64)> {
    Vec::new()
}

/// Writes the picked folders, and the ones this run uses for the next start to move from (an
/// earlier pick's, when no start has moved it yet, is kept).
fn save_folders(picked: &[(&str, String)]) -> io::Result<()> {
    let Some(file) = folders_file() else { return Err(io::Error::other("no %LOCALAPPDATA%")) };
    let mut lines = folder_lines();
    let (home, cache) = folders_in_use();
    for (row, value) in picked {
        let Some((_, key, from)) = FOLDER_KEYS.iter().find(|(r, _, _)| r == row) else { continue };
        lines.retain(|(k, _)| k != key);
        lines.push(((*key).to_owned(), value.clone()));
        let now = if *row == HOME_ROW { Some(&home) } else { cache.as_ref() };
        if let Some(now) = now && !lines.iter().any(|(k, _)| k == from) {
            lines.push(((*from).to_owned(), now.display().to_string()));
        }
    }
    // A cache in the Darner folder goes along when that folder moves.
    if let Some(cache) = cache
        && picked.iter().any(|(r, _)| *r == HOME_ROW)
        && !lines.iter().any(|(k, _)| k == "MOVE_CACHE_FROM")
    {
        lines.push(("MOVE_CACHE_FROM".to_owned(), cache.display().to_string()));
    }
    let mut text = String::from("# The folders picked in F1 (TOOLS). Empty: the default.\r\n");
    for (k, v) in &lines {
        text.push_str(&format!("{k}={v}\r\n"));
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    write_whole(&file, text.as_bytes())
}

fn language_choices() -> &'static [(&'static str, &'static str)] {
    static VALUES: OnceLock<Vec<(&'static str, &'static str)>> = OnceLock::new();
    VALUES.get_or_init(|| std::iter::once(("auto", "menu.language.system")).chain(darner_core::i18n::languages()).collect())
}

fn preload_workers() -> &'static [(&'static str, &'static str)] {
    static VALUES: OnceLock<Vec<(&'static str, &'static str)>> = OnceLock::new();
    VALUES.get_or_init(|| {
        let count = std::thread::available_parallelism().map_or(4, |n| n.get());
        let mut values = vec![("0", "menu.value.auto")];
        for jobs in 1..=count {
            let name: &'static str = Box::leak(jobs.to_string().into_boxed_str());
            values.push((name, name));
        }
        values
    })
}

/// The card the game runs on (`DARNER_ADAPTER`, a part of its name; empty: the one the monitor
/// is plugged into, else the one with the most memory). Read at the start: a change restarts.
const ADAPTER: &str = "DARNER_ADAPTER";

/// AUTO, then each card of the PC's with 2 GB of its own memory or more (no virtual displays,
/// no integrated GPUs), by its full name.
fn adapters() -> &'static [(&'static str, &'static str)] {
    static ALL: std::sync::OnceLock<&'static [(&'static str, &'static str)]> = std::sync::OnceLock::new();
    ALL.get_or_init(|| {
        let mut all: Vec<(&'static str, &'static str)> = vec![("", "menu.value.auto")];
        #[cfg(windows)]
        // SAFETY: a factory of our own, adapters only described.
        unsafe {
            use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1};
            if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
                for i in 0.. {
                    let Ok(adapter) = factory.EnumAdapters1(i) else { break };
                    let Ok(desc) = adapter.GetDesc1() else { continue };
                    if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 || (desc.DedicatedVideoMemory as u64) < (2 << 30) {
                        continue;
                    }
                    let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
                    let name = String::from_utf16_lossy(&desc.Description[..len]).trim().to_owned();
                    if all.iter().any(|(v, _)| *v == name) {
                        continue;
                    }
                    let gb = (desc.DedicatedVideoMemory as u64 + (512 << 20)) >> 30;
                    let shown = format!("{} {gb} GB", name.trim_start_matches("NVIDIA ").trim_start_matches("GeForce ").to_ascii_uppercase());
                    all.push((Box::leak(name.into_boxed_str()), Box::leak(shown.into_boxed_str())));
                }
            }
        }
        Box::leak(all.into_boxed_slice())
    })
}

/// Sharpening after DLSS (`crate::sharpen`) and which filter, live.
const SHARPEN: &str = crate::sharpen::SWITCH;
const SHARPENER: &str = crate::sharpen::SHARPENER;
/// A texture LOD bias added to the samplers the title makes (`crate::mip_bias`), live.
const MIP_BIAS: &str = crate::mip_bias::SWITCH;
const ON_UNSET: &[(&str, &str)] = &[("1", "menu.value.on"), ("", "menu.value.off")];
const UNSET_ON: &[(&str, &str)] = &[("", "menu.value.off"), ("1", "menu.value.on")];
/// A part of the stats panel: shown unless turned off.
const SHOWN_HIDDEN: &[(&str, &str)] = &[("", "menu.value.shown"), ("0", "menu.value.hidden")];
/// The values of a setting drawn as a switch ([`Row::Setting`]'s `toggle`).
const ON_OFF: [&str; 4] = ["menu.value.on", "menu.value.off", "menu.value.shown", "menu.value.hidden"];
const STAGES: &[(&str, &str)] = &[("2", "2"), ("1", "1"), ("0", "menu.value.stage_off")];
/// A switch on unless `0`.
const ON_UNLESS_0: &[(&str, &str)] = &[("", "menu.value.on"), ("0", "menu.value.off")];
/// A switch that follows the PC (the controller connected) unless `0`.
const AUTO_UNLESS_0: &[(&str, &str)] = &[("", "menu.value.auto"), ("0", "menu.value.off")];
/// The rows of hardware ray tracing's own switches: shown only with RAY TRACING HARDWARE.
const HW_RT_ROWS: [&str; 3] = ["DARNER_HW_RT_HOST", "DARNER_HW_RT_POSITIONS", "DARNER_HW_RT_COMPACT"];
const ABOUT_SHADOW_LIFT: [&str; 3] = [
    "menu.help.shadow_lift.1",
    "menu.help.shadow_lift.2",
    "menu.help.shadow_lift.3",
];

const ABOUT_EXPOSURE: [&str; 3] = [
    "menu.help.exposure.1",
    "menu.help.exposure.2",
    "menu.help.exposure.3",
];

/// The rows a preset sets. Water light and the two passes left out stay as the defaults
/// have them in every preset: turned on they show dark blocks underwater (#739) and smears.
const PRESET_ROWS: &[&str] = &[
    "DARNER_MENU_CONSOLE",
    X_RES,
    S_RES,
    DLSS,
    RT,
    "DARNER_AMBIENT",
    "DARNER_AMBIENT_SPECULAR",
    "DARNER_AMBIENT_AIR",
    "DARNER_PAINTED_EVERY",
    "DARNER_TEXTURE_QUALITY",
];

/// From the most frames to the best picture. ULTRA PERFORMANCE also keeps memory low and
/// turns off the gray shadow lift (apps\darner\src\play.rs, `ULTRA_OFF`).
#[rustfmt::skip]
const PRESETS: &[(&str, &[(&str, &str)])] = &[
    ("ultra", &[("DARNER_MENU_CONSOLE", "series-s"), (S_RES, "540"), (X_RES, "1080to1440"), (DLSS, "performance"), (RT, "off"),
        ("DARNER_AMBIENT", ""), ("DARNER_AMBIENT_SPECULAR", ""), ("DARNER_AMBIENT_AIR", ""), ("DARNER_PAINTED_EVERY", ""), ("DARNER_TEXTURE_QUALITY", "low")]),
    ("low", &[("DARNER_MENU_CONSOLE", "series-s"), (S_RES, "540"), (X_RES, "1080to1440"), (DLSS, "performance"), (RT, "off"),
        ("DARNER_AMBIENT", "0.8"), ("DARNER_AMBIENT_SPECULAR", "1"), ("DARNER_AMBIENT_AIR", "1"), ("DARNER_PAINTED_EVERY", ""), ("DARNER_TEXTURE_QUALITY", "half")]),
    ("medium", &[("DARNER_MENU_CONSOLE", "series-s"), (S_RES, "720"), (X_RES, "1080to1440"), (DLSS, "quality"), (RT, "off"),
        ("DARNER_AMBIENT", "0.8"), ("DARNER_AMBIENT_SPECULAR", "1"), ("DARNER_AMBIENT_AIR", "1"), ("DARNER_PAINTED_EVERY", ""), ("DARNER_TEXTURE_QUALITY", "half")]),
    ("high", &[("DARNER_MENU_CONSOLE", "series-x"), (X_RES, "1080to1440"), (S_RES, "720"), (DLSS, "quality"), (RT, "off"),
        ("DARNER_AMBIENT", "0.8"), ("DARNER_AMBIENT_SPECULAR", "1"), ("DARNER_AMBIENT_AIR", "1"), ("DARNER_PAINTED_EVERY", ""), ("DARNER_TEXTURE_QUALITY", "medium")]),
    ("veryhigh", &[("DARNER_MENU_CONSOLE", "series-x"), (X_RES, "1440"), (S_RES, "720"), (DLSS, "dlaa"), (RT, "software"),
        ("DARNER_AMBIENT", "0.8"), ("DARNER_AMBIENT_SPECULAR", "1"), ("DARNER_AMBIENT_AIR", "1"), ("DARNER_PAINTED_EVERY", ""), ("DARNER_TEXTURE_QUALITY", "")]),
    ("max", &[("DARNER_MENU_CONSOLE", "series-x"), (X_RES, "4k"), (S_RES, "720"), (DLSS, "dlaa"), (RT, "hardware"),
        ("DARNER_AMBIENT", "0.8"), ("DARNER_AMBIENT_SPECULAR", "1"), ("DARNER_AMBIENT_AIR", "1"), ("DARNER_PAINTED_EVERY", "4"), ("DARNER_TEXTURE_QUALITY", "")]),
];

/// SCREEN EFFECTS: each is the game's own (ON) unless its `DARNER_NO_...` switch is `1`.
const EFFECT: &[(&str, &str)] = &[("", "menu.value.on"), ("1", "menu.value.off")];

/// The first value of each is what the launcher starts with.
#[rustfmt::skip]
const ITEMS: &[Item] = &[
    // At the very top: a preset sets the rows it names (`PRESETS`); a row changed by hand
    // after that makes it CUSTOM.
    Item { var: PRESET, label: "menu.setting.presets", values: &[("custom", "menu.option.presets.custom"), ("ultra", "menu.option.presets.ultra"), ("low", "menu.option.presets.low"), ("medium", "menu.option.presets.medium"), ("high", "menu.option.presets.high"), ("veryhigh", "menu.option.presets.veryhigh"), ("max", "menu.option.presets.max")], live: false },
    // Which rows are shown under it (`page_of`).
    Item { var: PAGE, label: "menu.setting.page", values: &[("picture", "menu.page.picture"), ("effects", "menu.page.effects"), ("lighting", "menu.page.lighting"), ("memory", "menu.page.memory"), ("framegen", "menu.page.framegen"), ("display", "menu.page.display"), ("stats", "menu.page.stats"), ("controls", "menu.page.controls"), ("tools", "menu.page.tools"), ("advanced", "menu.page.advanced")], live: false },
    // The size the game draws at: the Series X sizes, or in their place the Series S ones.
    Item { var: X_RES, label: "menu.setting.resolution", values: &[("1440", "2560X1440"), ("1080to1440", "menu.option.series_x_resolution.1080to1440"), ("4k", "3840X2160")], live: false },
    Item { var: S_RES, label: "menu.setting.resolution", values: &[("720", "menu.option.series_s_resolution.720"), ("626", "1113X626"), ("540", "960X540"), ("360", "menu.option.series_s_resolution.360")], live: false },
    Item { var: "DARNER_MENU_CONSOLE", label: "menu.setting.console", values: &[("series-x", "menu.option.console.series_x"), ("series-s", "menu.option.console.series_s")], live: false },
    // The shape of the Series X 1440p picture, under the console it is for.
    Item { var: ASPECT, label: "menu.setting.aspect_ratio", values: &[("", "16:9"), ("16:10", "16:10 (2304X1440)"), ("21:9", "21:9 (3440X1440)"), ("32:9", "32:9 (5120X1440)"), ("4:3", "4:3 (1920X1440)")], live: false },
    // Series S's picture above 1920x1080 (DARNER_NATIVE_1440P, DARNER_NATIVE_SIZE): needs DLSS.
    Item { var: S_OUT, label: "menu.setting.output_size", values: &[("", "menu.option.output_size.default"), ("1440", "2560X1440"), ("4k", "3840X2160")], live: false },
    // At the top: what holds the frame rate back, and what helps (panel.rs, `Advisor`; F2).
    Item { var: "DARNER_ADVISOR", label: "menu.setting.advisor", values: &[("0", "menu.value.off"), ("1", "menu.value.on")], live: true },
    // The launcher's own choices.
    Item { var: "DARNER_MENU_DLSS", label: "menu.setting.dlss", values: &[("quality", "menu.option.dlss.quality"), ("balanced", "menu.option.dlss.balanced"), ("performance", "menu.option.dlss.performance"), ("ultraperformance", "menu.option.dlss.ultraperformance"), ("dlaa", "menu.option.dlss.dlaa"), ("off", "menu.value.off")], live: false },
    Item { var: "DARNER_MENU_FRAMEGEN", label: "menu.setting.frame_generation", values: &[("0", "menu.value.off"), ("2", "2X"), ("3", "3X"), ("4", "4X"), ("5", "5X"), ("6", "menu.option.frame_generation.6")], live: false },
    // DLSS Frame Generation where it runs (RTX 40 and later), else AMD's FSR 3 (2X only).
    Item { var: "DARNER_MENU_FG_TYPE", label: "menu.setting.frame_generation_type", values: &[("auto", "menu.value.auto"), ("dlss", "DLSS"), ("fsr", "menu.option.frame_generation_type.fsr"), ("fsr4", "menu.option.frame_generation_type.fsr4")], live: false },
    // Frame generation paused while the title works a Bink movie. In the world it does that
    // about every frame, so ON leaves frame generation off for the whole game (streamline.rs).
    Item { var: "DARNER_MOVIE_GATE", label: "menu.setting.frame_generation_movie_gate", values: UNSET_ON, live: false },
    // Someone else's mod (apps\darner\src\play.rs): downloaded at the next start, then loaded.
    Item { var: MFG, label: "menu.setting.mfg_unlocker", values: UNSET_ON, live: false },
    Item { var: FORCE_MFG, label: "menu.setting.force_mfg_rtx40", values: UNSET_ON, live: false },
    Item { var: "DARNER_MENU_FPS", label: "menu.setting.frame_rate_cap", values: &[("1000", "menu.value.none"), ("120", "120"), ("60", "60"), ("30", "menu.option.frame_rate_cap.30")], live: false },
    Item { var: REFLEX, label: "menu.setting.reflex", values: &[("", "menu.value.off"), ("on", "menu.value.on"), ("boost", "menu.option.reflex.boost")], live: false },
    Item { var: "DARNER_FPS_LINE", label: "menu.setting.fps_hud", values: &[("1", "menu.value.on"), ("0", "menu.value.off")], live: true },
    Item { var: HUD_SIDE, label: "menu.setting.hud_position", values: &[("left", "menu.option.hud_position.left"), ("right", "menu.option.hud_position.right"), ("bottom-left", "menu.option.hud_position.bottom_left"), ("bottom-right", "menu.option.hud_position.bottom_right")], live: true },
    Item { var: LANGUAGE, label: "menu.setting.interface_language", values: &[("auto", "menu.language.system")], live: false },
    // The logos and intro movies at the start (darner-hle bink.rs; bound at start only).
    Item { var: "DARNER_SKIP_BINK", label: "menu.setting.skip_intro", values: UNSET_ON, live: false },
    Item { var: "DARNER_PANEL", label: "menu.setting.stats_panel", values: &[("0", "menu.value.off"), ("1", "menu.value.on")], live: true },
    // What the stats panel shows, and how much of the game shows through it (panel.rs).
    Item { var: "DARNER_PANEL_SEE", label: "menu.setting.stats_transparency", values: &[("", "menu.option.stats_transparency.default"), ("25", "25%"), ("50", "50%"), ("75", "75%"), ("100", "100%")], live: true },
    Item { var: "DARNER_PANEL_FPS", label: "menu.setting.stats_fps", values: SHOWN_HIDDEN, live: true },
    Item { var: "DARNER_PANEL_GAME", label: "menu.setting.stats_game", values: SHOWN_HIDDEN, live: true },
    Item { var: "DARNER_PANEL_PICTURE", label: "menu.setting.stats_picture", values: SHOWN_HIDDEN, live: true },
    Item { var: "DARNER_PANEL_GPU", label: "menu.setting.stats_gpu", values: SHOWN_HIDDEN, live: true },
    Item { var: "DARNER_PANEL_MEMORY", label: "menu.setting.stats_memory", values: SHOWN_HIDDEN, live: true },
    Item { var: "DARNER_PANEL_CPU", label: "menu.setting.stats_cpu", values: SHOWN_HIDDEN, live: true },
    Item { var: "DARNER_PANEL_SPECS", label: "menu.setting.stats_specs", values: SHOWN_HIDDEN, live: true },
    Item { var: "DARNER_PANEL_GRAPHS", label: "menu.setting.stats_graphs", values: SHOWN_HIDDEN, live: true },
    Item { var: "DARNER_PANEL_COST", label: "menu.setting.stats_cost", values: UNSET_ON, live: true },
    Item { var: "DARNER_FULLSCREEN", label: "menu.setting.fullscreen", values: UNSET_ON, live: false },
    Item { var: "DARNER_HDR", label: "menu.setting.hdr", values: UNSET_ON, live: false },
    Item { var: "DARNER_CONTROLS", label: "menu.setting.controls", values: &[("", "menu.value.auto"), ("keyboard", "menu.option.controls.keyboard"), ("gamepad", "menu.option.controls.gamepad"), ("dualsense", "menu.option.controls.dualsense")], live: false },
    Item { var: "DARNER_MOUSE_CAPTURE", label: "menu.setting.mouse_capture", values: UNSET_ON, live: false },
    // Keys and sensitivity in bindings.ini in %LOCALAPPDATA%\darner (apps\darner\src\play.rs).
    Item { var: "DARNER_MNK", label: "menu.setting.mouse_keyboard", values: UNSET_ON, live: false },
    Item { var: BINDS, label: "menu.setting.key_bindings", values: &[("", "menu.option.key_bindings.default")], live: false },
    Item { var: "DARNER_VEHICLE_AUTO_CENTER", label: "menu.setting.vehicle_auto_center", values: UNSET_ON, live: true },
    Item { var: "DARNER_KEY_STICK_MENU", label: "menu.setting.map_key_speed", values: &[("0.25", "0.25"), ("0.4", "0.4"), ("", "menu.option.map_key_speed.default"), ("0.75", "0.75"), ("1", "menu.option.map_key_speed.1")], live: true },
    Item { var: "DARNER_IME_ENGLISH", label: "menu.setting.english_keyboard", values: UNSET_ON, live: false },
    Item { var: PRELOAD_JOBS, label: "menu.setting.precompile_workers", values: &[("0", "menu.value.auto")], live: false },
    // The PC's cards (`adapters`): the list here is only a stand-in.
    Item { var: ADAPTER, label: "menu.setting.gpu", values: &[("", "menu.value.auto")], live: false },
    // The layer's switches.
    // AUTO = what NVIDIA's own override recommends per the mode the picture
    // is actually upscaled at (M for performance, L for ultra performance,
    // K for the rest); DEFAULT is the model the game ships with.
    Item { var: "DARNER_DLSS_PRESET", label: "menu.setting.dlss_model", values: &[("", "menu.option.dlss_model.default"), ("auto", "menu.option.dlss_model.auto"), ("k", "K"), ("j", "J"), ("m", "M"), ("l", "L")], live: false },
    // Sharpening of the DLSS picture (crate::sharpen); nothing without DLSS.
    Item { var: SHARPEN, label: "menu.setting.sharpen_amount", values: &[("0", "menu.value.off"), ("0.05", "0.05"), ("0.1", "0.1"), ("0.15", "0.15"), ("0.2", "0.2"), ("0.25", "0.25"), ("0.3", "0.3"), ("0.35", "0.35"), ("0.4", "0.4"), ("0.45", "0.45"), ("0.5", "0.5"), ("0.55", "0.55"), ("0.6", "0.6"), ("0.65", "0.65"), ("0.7", "0.7"), ("0.75", "0.75"), ("0.8", "0.8"), ("0.85", "0.85"), ("0.9", "0.9"), ("0.95", "0.95"), ("1", "1.0"), ("1.1", "1.1"), ("1.2", "1.2"), ("1.3", "1.3"), ("1.4", "1.4"), ("1.5", "1.5"), ("1.6", "1.6"), ("1.7", "1.7"), ("1.8", "1.8"), ("1.9", "1.9"), ("2", "menu.option.sharpen_amount.2")], live: true },
    Item { var: SHARPENER, label: "menu.setting.sharpener", values: &[("", "NIS"), ("cas", "CAS")], live: true },
    // Texture LOD bias for the samplers the title makes (crate::mip_bias): OFF is the title's own.
    Item { var: MIP_BIAS, label: "TEXTURE LOD BIAS", values: &[("", "OFF"), ("auto", "AUTO (DLSS)"), ("auto-soft", "AUTO SOFT"), ("-3", "-3.00"), ("-2.75", "-2.75"), ("-2.5", "-2.50"), ("-2.25", "-2.25"), ("-2", "-2.00"), ("-1.75", "-1.75"), ("-1.5", "-1.50"), ("-1.25", "-1.25"), ("-1", "-1.00"), ("-0.75", "-0.75"), ("-0.5", "-0.50"), ("-0.25", "-0.25"), ("0", "0.00"), ("0.25", "+0.25"), ("0.5", "+0.50"), ("0.75", "+0.75"), ("1", "+1.00")], live: true },
    Item { var: "DARNER_AMBIENT", label: "menu.setting.light_estimate", values: &[("0.8", "0.8"), ("1", "1"), ("0.5", "0.5"), ("", "menu.value.off")], live: false },
    Item { var: "DARNER_SHADOW_LIFT", label: "menu.setting.gray_shadow_lift", values: &[("0", "menu.option.gray_shadow_lift.0"), ("0.03", "10%"), ("0.06", "20%"), ("0.09", "30%"), ("0.12", "40%"), ("0.15", "50%"), ("0.18", "60%"), ("0.21", "70%"), ("0.24", "80%"), ("0.27", "90%"), ("0.3", "menu.option.gray_shadow_lift.0_3")], live: true },
    Item { var: "DARNER_EXPOSURE", label: "menu.setting.exposure", values: &[("-1", "-1 EV"), ("-0.5", "-0.5 EV"), ("0", "menu.option.exposure.0"), ("0.5", "+0.5 EV"), ("1", "+1 EV")], live: true },
    Item { var: "DARNER_PROBE_NEUTRAL", label: "menu.setting.neutral_probe_light", values: &[("0.3", "menu.value.on"), ("0", "menu.value.off")], live: false },
    Item { var: "DARNER_AMBIENT_SPECULAR", label: "menu.setting.reflection_estimate", values: ON_UNSET, live: false },
    Item { var: "DARNER_AMBIENT_AIR", label: "menu.setting.fog_cap", values: &[("0.5", "0.5"), ("0.6", "0.6"), ("0.75", "0.75"), ("1", "1"), ("1.5", "1.5"), ("2", "2"), ("", "menu.value.none")], live: false },
    // Off by default; HARDWARE is being measured (crate::hwrt).
    Item { var: RT, label: "menu.setting.ray_tracing", values: &[("off", "menu.value.off"), ("software", "menu.option.ray_tracing.software"), ("hardware", "menu.option.ray_tracing.hardware")], live: false },
    // Run by default (folded on 32-lane hosts, no dark blocks: pipeline::make); "0" (OFF)
    // leaves them out, as before (#739).
    Item { var: "DARNER_WATER_LIGHT", label: "menu.setting.water_light", values: &[("", "menu.value.on"), ("0", "menu.value.off")], live: false },
    Item { var: "DARNER_LEAVE_OUT", label: "menu.setting.face_relocation_heat_haze", values: &[("", "menu.option.face_relocation_heat_haze.default"), ("02384a60fda6f2d0,731a39171b568298", "menu.option.face_relocation_heat_haze.02384a60fda6f2d0_731a39171b568298")], live: false },
    Item { var: "DARNER_EARLY_DEPTH", label: "menu.setting.early_depth_test", values: ON_UNSET, live: false },
    Item { var: "DARNER_WC_NO_BACK", label: "menu.setting.skip_big_copy_backs", values: ON_UNSET, live: false },
    // ReBAR (GPU upload heaps): the title's buffers live in card memory the processor writes straight
    // into. On unless switched off; read at the start. Off: the copies go through upload buffers.
    Item { var: "DARNER_GPU_UPLOAD", label: "menu.setting.rebar", values: &[("", "menu.value.on"), ("0", "menu.value.off")], live: false },
    // The card reads the game's memory where it is, in place of a copy (crate::inplace).
    Item { var: "DARNER_INPLACE_VIEW", label: "menu.setting.card_reads_game_memory", values: &[("", "menu.option.card_reads_game_memory.default"), ("1", "menu.option.card_reads_game_memory.1"), ("2", "menu.option.card_reads_game_memory.2")], live: false },
    Item { var: "DARNER_VRAM_BUDGET_MB", label: "menu.setting.vram_limit", values: &[("", "menu.value.auto"), ("4096", "4 GB"), ("6144", "6 GB"), ("8192", "8 GB"), ("10240", "10 GB"), ("12288", "12 GB")], live: false },
    Item { var: "DARNER_SOFT_VIEWS", label: "menu.setting.soft_views", values: &[("copies", "menu.value.on"), ("", "menu.value.off")], live: false },
    Item { var: "DARNER_TEXTURE_NO_WAIT", label: "menu.setting.texture_no_wait", values: ON_UNSET, live: false },
    // Large textures without their top level(s) on the card (crate::resource::quality).
    Item { var: "DARNER_TEXTURE_QUALITY", label: "menu.setting.texture_quality", values: &[("", "menu.option.texture_quality.default"), ("high", "menu.option.texture_quality.high"), ("medium", "menu.option.texture_quality.medium"), ("half", "menu.option.texture_quality.half"), ("low", "menu.option.texture_quality.low")], live: false },
    Item { var: "DARNER_PAINTED_EVERY", label: "menu.setting.repainted_textures", values: &[("", "menu.value.off"), ("1", "menu.option.repainted_textures.1"), ("4", "menu.option.repainted_textures.4")], live: false },
    Item { var: "DARNER_RELAY", label: "menu.setting.relay", values: STAGES, live: false },
    Item { var: "DARNER_CARD_STEPS", label: "menu.setting.card_steps", values: STAGES, live: false },
    Item { var: "DARNER_PLACED_FILLS", label: "menu.setting.constants_after_placed_copies", values: UNSET_ON, live: false },
    Item { var: "DARNER_NARROW_BARRIERS", label: "menu.setting.narrow_gpu_barriers", values: UNSET_ON, live: false },
    Item { var: "DARNER_INDIRECT_BATCH", label: "menu.setting.indirect_batch", values: STAGES, live: false },
    Item { var: "DARNER_CARD_BUFFERS_MIN_KB", label: "menu.setting.card_compare_threshold", values: &[("64", "64"), ("1024", "1024")], live: false },
    Item { var: "DARNER_PORT_CONSTANTS", label: "menu.setting.constants_heap_in_place", values: &[("", "menu.value.auto"), ("0", "menu.value.off"), ("1", "menu.value.on")], live: false },
    // THIN records the title's list calls on our threads: switches for it and for what goes with it.
    // Faces without skin come from the first start, before the pipelines are made, with THIN on or off
    // (PR 66: RTX 5070, 5070 Ti and 5080); on a Ryzen 5 9600X with an RTX 5080 THIN was the faster
    // (23.6 frames a second against 21.1, warm cache). Frame generation needs the line of submissions:
    // without THIN, ASYNC SUBMIT gives it.
    Item { var: "DARNER_THIN", label: "menu.setting.thin_lists", values: ON_UNSET, live: false },
    Item { var: "DARNER_JOIN_PARTS", label: "menu.setting.join_parts", values: &[("8", "8"), ("", "menu.option.join_parts.default")], live: false },
    Item { var: "DARNER_ASYNC_SUBMIT", label: "menu.setting.async_submit", values: UNSET_ON, live: false },
    // Switches that had no row: each read at the start, its default first (`page_of` puts them
    // on their pages; the three of hardware ray tracing show only with it, `Menu::hidden`).
    Item { var: "DARNER_HW_RT_HOST", label: "menu.setting.hw_rt_host", values: &[("", "menu.option.hw_rt_host.inplace"), ("legacy", "menu.option.hw_rt_host.legacy")], live: false },
    Item { var: "DARNER_HW_RT_POSITIONS", label: "menu.setting.hw_rt_positions", values: &[("", "menu.option.hw_rt_positions.auto"), ("1", "menu.value.on"), ("0", "menu.value.off")], live: false },
    Item { var: "DARNER_HW_RT_COMPACT", label: "menu.setting.hw_rt_compact", values: UNSET_ON, live: false },
    Item { var: "DARNER_TEARING", label: "menu.setting.tearing", values: ON_UNLESS_0, live: false },
    Item { var: "DARNER_PACE", label: "menu.setting.pace", values: &[("", "menu.value.off"), ("auto", "menu.value.auto"), ("1", "menu.option.pace.1"), ("2", "menu.option.pace.2"), ("4", "menu.option.pace.4")], live: false },
    Item { var: "DARNER_KEEP_AWAKE", label: "menu.setting.keep_awake", values: ON_UNLESS_0, live: false },
    Item { var: "DARNER_PAUSE_IDLE_SECS", label: "menu.setting.pause_idle", values: &[("", "menu.value.off"), ("60", "menu.option.pause_idle.60"), ("300", "menu.option.pause_idle.300")], live: false },
    Item { var: "DARNER_DARK_TITLE", label: "menu.setting.dark_title", values: &[("", "menu.value.auto"), ("1", "menu.value.on"), ("0", "menu.value.off")], live: false },
    Item { var: "DARNER_SKIP_START", label: "menu.setting.skip_start", values: UNSET_ON, live: false },
    Item { var: "DARNER_DSP_GAIN", label: "menu.setting.dsp_gain", values: &[("", "menu.option.dsp_gain.default"), ("1", "1"), ("1.5", "1.5"), ("3", "3"), ("4", "4")], live: false },
    Item { var: "DARNER_MOUSE_INVERT_Y", label: "menu.setting.mouse_invert_y", values: UNSET_ON, live: false },
    Item { var: "DARNER_WHEEL_SCROLL_INVERT", label: "menu.setting.wheel_invert", values: UNSET_ON, live: false },
    Item { var: "DARNER_MAP_DRAG_INVERT", label: "menu.setting.map_drag_invert", values: UNSET_ON, live: false },
    Item { var: "DARNER_NATIVE_MOUSE", label: "menu.setting.native_mouse", values: ON_UNLESS_0, live: false },
    Item { var: "DARNER_PROMPTS", label: "menu.setting.prompts", values: &[("", "menu.value.auto"), ("playstation", "menu.option.prompts.playstation"), ("xbox", "menu.option.prompts.xbox")], live: false },
    Item { var: "DARNER_DUALSENSE", label: "menu.setting.dualsense", values: &[("", "menu.value.auto"), ("1", "menu.option.dualsense.1"), ("0", "menu.value.off")], live: false },
    Item { var: "DARNER_DS_TRIGGERS", label: "menu.setting.ds_triggers", values: AUTO_UNLESS_0, live: false },
    Item { var: "DARNER_DS_TRIGGER_STRENGTH", label: "menu.setting.ds_trigger_strength", values: &[("", "menu.option.ds_trigger_strength.strong"), ("medium", "menu.option.ds_trigger_strength.medium"), ("weak", "menu.option.ds_trigger_strength.weak"), ("off", "menu.value.off")], live: false },
    Item { var: "DARNER_DS_HAPTICS", label: "menu.setting.ds_haptics", values: AUTO_UNLESS_0, live: false },
    Item { var: "DARNER_GENERIC_PADS", label: "menu.setting.generic_pads", values: ON_UNLESS_0, live: false },
    Item { var: "DARNER_HID_PADS", label: "menu.setting.hid_pads", values: ON_UNLESS_0, live: false },
    Item { var: "DARNER_AMBIENT_CHROMA_SCRUB", label: "menu.setting.chroma_scrub", values: UNSET_ON, live: false },
    Item { var: "DARNER_MIRROR_AMBIENT", label: "menu.setting.mirror_light", values: &[("", "menu.option.mirror_light.default"), ("0", "menu.value.off"), ("2", "2"), ("4", "4")], live: false },
    Item { var: "DARNER_RAM_TRIM", label: "menu.setting.ram_trim", values: &[("", "menu.option.ram_trim.driver_cache"), ("soft", "menu.option.ram_trim.soft"), ("whole", "menu.option.ram_trim.whole"), ("off", "menu.value.off")], live: false },
    Item { var: "DARNER_PIPELINE_RELEASE", label: "menu.setting.pipeline_release", values: ON_UNLESS_0, live: false },
    // The launcher sets `auto` (apps\darner\src\play.rs, `SETTINGS`): no empty value here.
    Item { var: "DARNER_TEXSPK_PASS_MS", label: "menu.setting.texture_pass_budget", values: &[("auto", "menu.value.auto"), ("8", "8 MS"), ("16", "16 MS")], live: false },
    Item { var: "DARNER_AUDIO_HEAP_LOCK", label: "menu.setting.audio_heap_lock", values: UNSET_ON, live: false },
    Item { var: "DARNER_RECORDING_THREADS", label: "menu.setting.recording_threads", values: &[("", "menu.option.recording_threads.machine"), ("title", "menu.option.recording_threads.title"), ("6", "6"), ("7", "7"), ("8", "8")], live: false },
    Item { var: "DARNER_BAKE_FLUSH_NARROW", label: "menu.setting.bake_flush_narrow", values: ON_UNLESS_0, live: false },
    Item { var: "DARNER_RAIN_RANGE", label: "menu.setting.rain_range", values: ON_UNLESS_0, live: false },
    Item { var: "DARNER_RECORD_GUARD", label: "menu.setting.record_guard", values: ON_UNLESS_0, live: false },
    Item { var: "DARNER_SKIP_TITLE_ASSERTS", label: "menu.setting.skip_title_asserts", values: UNSET_ON, live: false },
    // SCREEN EFFECTS: read at the start (`shader_cache`, `darner_loader::vi_patch`).
    Item { var: "DARNER_NO_VIGNETTE", label: "menu.setting.vignette", values: EFFECT, live: false },
    Item { var: "DARNER_NO_AIM_VIGNETTE", label: "menu.setting.aim_vignette", values: EFFECT, live: false },
    Item { var: "DARNER_NO_SCREEN_GRADIENT", label: "menu.setting.screen_gradient", values: EFFECT, live: false },
    Item { var: "DARNER_NO_SCREEN_OVERLAY", label: "menu.setting.screen_overlay", values: EFFECT, live: false },
    Item { var: "DARNER_NO_LENS_FLARE", label: "menu.setting.lens_flare", values: EFFECT, live: false },
    Item { var: "DARNER_NO_DOF", label: "menu.setting.depth_of_field", values: EFFECT, live: false },
    // The weather fix of VI-Patch, read at the start (`darner_loader::weather`).
    Item { var: "DARNER_WEATHER", label: "menu.setting.weather", values: &[("", "menu.option.weather.game"), ("classic", "menu.option.weather.varied")], live: false },
    // TOOLS: where our files are kept (`folder_choices`).
    Item { var: HOME_ROW, label: "menu.setting.data_folder", values: &[("", "menu.option.data_folder.default")], live: false },
    Item { var: CACHE_ROW, label: "menu.setting.shader_cache_folder", values: &[("", "menu.option.shader_cache_folder.default")], live: false },
];
/// What the HDR row says about this display, and in which colour; none when
/// Windows did not say (the row's own lines then).
fn about_hdr(display: super::hdr::DisplayHdr) -> Option<([&'static str; 3], Rgb)> {
    use super::hdr::DisplayHdr;
    Some(match display {
        DisplayHdr::On(nits) => {
            static LINES: std::sync::Mutex<Vec<(u32, &'static str)>> = std::sync::Mutex::new(Vec::new());
            let mut lines = LINES.lock().unwrap_or_else(|e| e.into_inner());
            let first = match lines.iter().find(|(n, _)| *n == nits) {
                Some((_, line)) => *line,
                None => {
                    let text = darner_core::i18n::format("menu.hdr.peak_brightness", &[&nits]);
                    let line: &'static str = Box::leak(text.into_boxed_str());
                    lines.push((nits, line));
                    line
                }
            };
            ([first, "menu.hdr.enabled_help", ""], theme::CYAN)
        }
        DisplayHdr::Off => (
            [
                "menu.hdr.disabled_in_windows",
                "menu.hdr.enable_in_windows",
                "menu.hdr.sdr_fallback",
            ],
            theme::AMBER,
        ),
        DisplayHdr::Unable => (
            ["menu.hdr.unsupported", "menu.hdr.setting_has_no_effect", ""],
            theme::AMBER,
        ),
        DisplayHdr::Unknown => return None,
    })
}

/// What the highlighted line does, in the three lines under the list (the more particular
/// notes, such as [`ABOUT_NO_DLSS`], go first). Every setting has one
/// (`every_line_says_what_it_does`).
fn about_item(var: &str) -> [&'static str; 3] {
    match var {
        PAGE => [
            "menu.setting.page.help.1",
            "menu.setting.page.help.2",
            "menu.setting.page.help.3",
        ],
        PRELOAD_JOBS => [
            "menu.setting.precompile_workers.help.1",
            "menu.setting.precompile_workers.help.2",
            "",
        ],
        "DARNER_PANEL_FPS" => [
            "menu.setting.stats_fps.help.1",
            "menu.setting.stats_fps.help.2",
            "",
        ],
        "DARNER_PANEL_GAME" => [
            "menu.setting.stats_game.help.1",
            "menu.setting.stats_game.help.2",
            "",
        ],
        "DARNER_PANEL_PICTURE" => [
            "menu.setting.stats_picture.help.1",
            "menu.setting.stats_picture.help.2",
            "",
        ],
        "DARNER_PANEL_GPU" => [
            "menu.setting.stats_gpu.help.1",
            "menu.setting.stats_gpu.help.2",
            "menu.setting.stats_gpu.help.3",
        ],
        "DARNER_PANEL_MEMORY" => [
            "menu.setting.stats_memory.help.1",
            "menu.setting.stats_memory.help.2",
            "",
        ],
        "DARNER_PANEL_CPU" => [
            "menu.setting.stats_cpu.help.1",
            "menu.setting.stats_cpu.help.2",
            "",
        ],
        "DARNER_PANEL_GRAPHS" => [
            "menu.setting.stats_graphs.help.1",
            "menu.setting.stats_graphs.help.2",
            "menu.setting.stats_graphs.help.3",
        ],
        "DARNER_PANEL_COST" => [
            "menu.setting.stats_cost.help.1",
            "menu.setting.stats_cost.help.2",
            "",
        ],
        "DARNER_PANEL_SEE" => [
            "menu.setting.stats_transparency.help.1",
            "menu.setting.stats_transparency.help.2",
            "",
        ],
        "DARNER_PANEL_SPECS" => [
            "menu.setting.stats_specs.help.1",
            "menu.setting.stats_specs.help.2",
            "",
        ],
        "DARNER_INPLACE_VIEW" => [
            "menu.setting.card_reads_game_memory.help.1",
            "menu.setting.card_reads_game_memory.help.2",
            "menu.setting.card_reads_game_memory.help.3",
        ],
        "DARNER_VRAM_BUDGET_MB" => [
            "menu.setting.vram_limit.help.1",
            "menu.setting.vram_limit.help.2",
            "menu.setting.vram_limit.help.3",
        ],
        PRESET => [
            "menu.setting.presets.help.1",
            "menu.setting.presets.help.2",
            "menu.setting.presets.help.3",
        ],
        "DARNER_ADVISOR" => [
            "menu.setting.advisor.help.1",
            "menu.setting.advisor.help.2",
            "menu.setting.advisor.help.3",
        ],
        DLSS => [
            "menu.setting.dlss.help.1",
            "menu.setting.dlss.help.2",
            "menu.setting.dlss.help.3",
        ],
        FRAMEGEN => [
            "menu.setting.frame_generation.help.1",
            "menu.setting.frame_generation.help.2",
            "menu.setting.frame_generation.help.3",
        ],
        "DARNER_MENU_FG_TYPE" => [
            "menu.setting.frame_generation_type.help.1",
            "menu.setting.frame_generation_type.help.2",
            "menu.setting.frame_generation_type.help.3",
        ],
        "DARNER_MOVIE_GATE" => [
            "menu.setting.frame_generation_movie_gate.help.1",
            "menu.setting.frame_generation_movie_gate.help.2",
            "menu.setting.frame_generation_movie_gate.help.3",
        ],
        "DARNER_MENU_FPS" => [
            "menu.setting.frame_rate_cap.help.1",
            "menu.setting.frame_rate_cap.help.2",
            "menu.setting.frame_rate_cap.help.3",
        ],
        REFLEX => [
            "menu.setting.reflex.help.1",
            "menu.setting.reflex.help.2",
            "menu.setting.reflex.help.3",
        ],
        "DARNER_SKIP_BINK" => [
            "menu.setting.skip_intro.help.1",
            "menu.setting.skip_intro.help.2",
            "",
        ],
        "DARNER_FPS_LINE" => [
            "menu.setting.fps_hud.help.1",
            "menu.setting.fps_hud.help.2",
            "",
        ],
        HUD_SIDE => [
            "menu.setting.hud_position.help.1",
            "menu.setting.hud_position.help.2",
            "menu.setting.hud_position.help.3",
        ],
        LANGUAGE => [
            "menu.setting.interface_language.help.1",
            "menu.setting.interface_language.help.2",
            "",
        ],
        "DARNER_PANEL" => [
            "menu.setting.stats_panel.help.1",
            "menu.setting.stats_panel.help.2",
            "menu.setting.stats_panel.help.3",
        ],
        "DARNER_FULLSCREEN" => [
            "menu.setting.fullscreen.help.1",
            "menu.setting.fullscreen.help.2",
            "",
        ],
        "DARNER_HDR" => [
            "menu.setting.hdr.help.1",
            "menu.setting.hdr.help.2",
            "",
        ],
        "DARNER_CONTROLS" => [
            "menu.setting.controls.help.1",
            "menu.setting.controls.help.2",
            "menu.setting.controls.help.3",
        ],
        "DARNER_MOUSE_CAPTURE" => [
            "menu.setting.mouse_capture.help.1",
            "menu.setting.mouse_capture.help.2",
            "",
        ],
        "DARNER_MNK" => [
            "menu.setting.mouse_keyboard.help.1",
            "menu.setting.mouse_keyboard.help.2",
            "menu.setting.mouse_keyboard.help.3",
        ],
        BINDS => [
            "menu.setting.key_bindings.help.1",
            "menu.setting.key_bindings.help.2",
            "menu.setting.key_bindings.help.3",
        ],
        "DARNER_VEHICLE_AUTO_CENTER" => [
            "menu.setting.vehicle_auto_center.help.1",
            "menu.setting.vehicle_auto_center.help.2",
            "",
        ],
        "DARNER_KEY_STICK_MENU" => [
            "menu.setting.map_key_speed.help.1",
            "menu.setting.map_key_speed.help.2",
            "menu.setting.map_key_speed.help.3",
        ],
        "DARNER_IME_ENGLISH" => [
            "menu.setting.english_keyboard.help.1",
            "menu.setting.english_keyboard.help.2",
            "",
        ],
        HOME_ROW => [
            "menu.setting.data_folder.help.1",
            "menu.setting.data_folder.help.2",
            "menu.setting.data_folder.help.3",
        ],
        CACHE_ROW => [
            "menu.setting.shader_cache_folder.help.1",
            "menu.setting.shader_cache_folder.help.2",
            "menu.setting.shader_cache_folder.help.3",
        ],
        ADAPTER => [
            "menu.setting.gpu.help.1",
            "menu.setting.gpu.help.2",
            "",
        ],
        "DARNER_MENU_CONSOLE" => [
            "menu.setting.console.help.1",
            "menu.setting.console.help.2",
            "menu.setting.console.help.3",
        ],
        X_RES => [
            "menu.setting.series_x_resolution.help.1",
            "menu.setting.series_x_resolution.help.2",
            "menu.setting.series_x_resolution.help.3",
        ],
        ASPECT => [
            "menu.setting.aspect_ratio.help.1",
            "menu.setting.aspect_ratio.help.2",
            "menu.setting.aspect_ratio.help.3",
        ],
        S_RES => ABOUT_S_RES,
        S_OUT => [
            "menu.setting.output_size.help.1",
            "menu.setting.output_size.help.2",
            "menu.setting.output_size.help.3",
        ],
        "DARNER_DLSS_PRESET" => [
            "menu.setting.dlss_model.help.1",
            "menu.setting.dlss_model.help.2",
            "menu.setting.dlss_model.help.3",
        ],
        "DARNER_AMBIENT" => [
            "menu.setting.light_estimate.help.1",
            "menu.setting.light_estimate.help.2",
            "menu.setting.light_estimate.help.3",
        ],
        "DARNER_PROBE_NEUTRAL" => [
            "menu.setting.neutral_probe_light.help.1",
            "menu.setting.neutral_probe_light.help.2",
            "menu.setting.neutral_probe_light.help.3",
        ],
        "DARNER_AMBIENT_SPECULAR" => [
            "menu.setting.reflection_estimate.help.1",
            "menu.setting.reflection_estimate.help.2",
            "menu.setting.reflection_estimate.help.3",
        ],
        "DARNER_AMBIENT_AIR" => [
            "menu.setting.fog_cap.help.1",
            "menu.setting.fog_cap.help.2",
            "",
        ],
        RT => [
            "menu.setting.ray_tracing.help.1",
            "menu.setting.ray_tracing.help.2",
            "menu.setting.ray_tracing.help.3",
        ],
        "DARNER_WATER_LIGHT" => [
            "menu.setting.water_light.help.1",
            "menu.setting.water_light.help.2",
            "",
        ],
        "DARNER_LEAVE_OUT" => [
            "menu.setting.face_relocation_heat_haze.help.1",
            "menu.setting.face_relocation_heat_haze.help.2",
            "menu.setting.face_relocation_heat_haze.help.3",
        ],
        "DARNER_EARLY_DEPTH" => [
            "menu.setting.early_depth_test.help.1",
            "menu.setting.early_depth_test.help.2",
            "menu.setting.early_depth_test.help.3",
        ],
        "DARNER_GPU_UPLOAD" => [
            "menu.setting.rebar.help.1",
            "menu.setting.rebar.help.2",
            "menu.setting.rebar.help.3",
        ],
        "DARNER_WC_NO_BACK" => [
            "menu.setting.skip_big_copy_backs.help.1",
            "menu.setting.skip_big_copy_backs.help.2",
            "menu.setting.skip_big_copy_backs.help.3",
        ],
        "DARNER_SOFT_VIEWS" => [
            "menu.setting.soft_views.help.1",
            "menu.setting.soft_views.help.2",
            "",
        ],
        "DARNER_TEXTURE_NO_WAIT" => [
            "menu.setting.texture_no_wait.help.1",
            "menu.setting.texture_no_wait.help.2",
            "menu.setting.texture_no_wait.help.3",
        ],
        "DARNER_TEXTURE_QUALITY" => [
            "menu.setting.texture_quality.help.1",
            "menu.setting.texture_quality.help.2",
            "menu.setting.texture_quality.help.3",
        ],
        "DARNER_PAINTED_EVERY" => [
            "menu.setting.repainted_textures.help.1",
            "menu.setting.repainted_textures.help.2",
            "menu.setting.repainted_textures.help.3",
        ],
        "DARNER_RELAY" => [
            "menu.setting.relay.help.1",
            "menu.setting.relay.help.2",
            "menu.setting.relay.help.3",
        ],
        "DARNER_CARD_STEPS" => [
            "menu.setting.card_steps.help.1",
            "menu.setting.card_steps.help.2",
            "menu.setting.card_steps.help.3",
        ],
        "DARNER_PLACED_FILLS" => [
            "menu.setting.constants_after_placed_copies.help.1",
            "menu.setting.constants_after_placed_copies.help.2",
            "",
        ],
        "DARNER_NARROW_BARRIERS" => [
            "menu.setting.narrow_gpu_barriers.help.1",
            "menu.setting.narrow_gpu_barriers.help.2",
            "menu.setting.narrow_gpu_barriers.help.3",
        ],
        "DARNER_INDIRECT_BATCH" => [
            "menu.setting.indirect_batch.help.1",
            "menu.setting.indirect_batch.help.2",
            "menu.setting.indirect_batch.help.3",
        ],
        "DARNER_CARD_BUFFERS_MIN_KB" => [
            "menu.setting.card_compare_threshold.help.1",
            "menu.setting.card_compare_threshold.help.2",
            "menu.setting.card_compare_threshold.help.3",
        ],
        "DARNER_PORT_CONSTANTS" => [
            "menu.setting.constants_heap_in_place.help.1",
            "menu.setting.constants_heap_in_place.help.2",
            "menu.setting.constants_heap_in_place.help.3",
        ],
        "DARNER_THIN" => [
            "menu.setting.thin_lists.help.1",
            "menu.setting.thin_lists.help.2",
            "menu.setting.thin_lists.help.3",
        ],
        "DARNER_JOIN_PARTS" => [
            "menu.setting.join_parts.help.1",
            "menu.setting.join_parts.help.2",
            "",
        ],
        "DARNER_ASYNC_SUBMIT" => [
            "menu.setting.async_submit.help.1",
            "menu.setting.async_submit.help.2",
            "",
        ],
        "DARNER_NO_VIGNETTE" => [
            "menu.setting.vignette.help.1",
            "menu.setting.vignette.help.2",
            "",
        ],
        "DARNER_NO_AIM_VIGNETTE" => [
            "menu.setting.aim_vignette.help.1",
            "menu.setting.aim_vignette.help.2",
            "",
        ],
        "DARNER_NO_SCREEN_GRADIENT" => [
            "menu.setting.screen_gradient.help.1",
            "menu.setting.screen_gradient.help.2",
            "",
        ],
        "DARNER_NO_SCREEN_OVERLAY" => [
            "menu.setting.screen_overlay.help.1",
            "menu.setting.screen_overlay.help.2",
            "",
        ],
        "DARNER_NO_DOF" => [
            "menu.setting.depth_of_field.help.1",
            "menu.setting.depth_of_field.help.2",
            "",
        ],
        "DARNER_NO_LENS_FLARE" => [
            "menu.setting.lens_flare.help.1",
            "menu.setting.lens_flare.help.2",
            "",
        ],
        "DARNER_WEATHER" => [
            "menu.setting.weather.help.1",
            "menu.setting.weather.help.2",
            "menu.setting.weather.help.3",
        ],
        MFG => ABOUT_MFG,
        FORCE_MFG => ABOUT_FORCE_MFG,
        "DARNER_SHADOW_LIFT" => ABOUT_SHADOW_LIFT,
        "DARNER_EXPOSURE" => ABOUT_EXPOSURE,
        SHARPEN => [
            "menu.setting.sharpen_amount.help.1",
            "menu.setting.sharpen_amount.help.2",
            "menu.setting.sharpen_amount.help.3",
        ],
        MIP_BIAS => [
            "ADDS TO THE GAME LOD BIAS. MINUS = SHARPER, MAY SHIMMER,",
            "MAY COST FPS (AUTO MOST). SOFT: 1 LESS.",
            "NEW SAMPLERS FOLLOW AT ONCE; FULL EFFECT AT NEXT START.",
        ],
        SHARPENER => [
            "menu.setting.sharpener.help.1",
            "menu.setting.sharpener.help.2",
            "menu.setting.sharpener.help.3",
        ],
        // The rows of switches that had none.
        "DARNER_HW_RT_HOST" => ["menu.setting.hw_rt_host.help.1", "menu.setting.hw_rt_host.help.2", "menu.setting.hw_rt_host.help.3"],
        "DARNER_HW_RT_POSITIONS" => ["menu.setting.hw_rt_positions.help.1", "menu.setting.hw_rt_positions.help.2", "menu.setting.hw_rt_positions.help.3"],
        "DARNER_HW_RT_COMPACT" => ["menu.setting.hw_rt_compact.help.1", "menu.setting.hw_rt_compact.help.2", "menu.setting.hw_rt_compact.help.3"],
        "DARNER_TEARING" => ["menu.setting.tearing.help.1", "menu.setting.tearing.help.2", "menu.setting.tearing.help.3"],
        "DARNER_PACE" => ["menu.setting.pace.help.1", "menu.setting.pace.help.2", "menu.setting.pace.help.3"],
        "DARNER_KEEP_AWAKE" => ["menu.setting.keep_awake.help.1", "menu.setting.keep_awake.help.2", "menu.setting.keep_awake.help.3"],
        "DARNER_PAUSE_IDLE_SECS" => ["menu.setting.pause_idle.help.1", "menu.setting.pause_idle.help.2", "menu.setting.pause_idle.help.3"],
        "DARNER_DARK_TITLE" => ["menu.setting.dark_title.help.1", "menu.setting.dark_title.help.2", ""],
        "DARNER_SKIP_START" => ["menu.setting.skip_start.help.1", "menu.setting.skip_start.help.2", ""],
        "DARNER_DSP_GAIN" => ["menu.setting.dsp_gain.help.1", "menu.setting.dsp_gain.help.2", ""],
        "DARNER_MOUSE_INVERT_Y" => ["menu.setting.mouse_invert_y.help.1", "menu.setting.mouse_invert_y.help.2", ""],
        "DARNER_WHEEL_SCROLL_INVERT" => ["menu.setting.wheel_invert.help.1", "menu.setting.wheel_invert.help.2", ""],
        "DARNER_MAP_DRAG_INVERT" => ["menu.setting.map_drag_invert.help.1", "menu.setting.map_drag_invert.help.2", ""],
        "DARNER_NATIVE_MOUSE" => ["menu.setting.native_mouse.help.1", "menu.setting.native_mouse.help.2", ""],
        "DARNER_PROMPTS" => ["menu.setting.prompts.help.1", "menu.setting.prompts.help.2", ""],
        "DARNER_DUALSENSE" => ["menu.setting.dualsense.help.1", "menu.setting.dualsense.help.2", ""],
        "DARNER_DS_TRIGGERS" => ["menu.setting.ds_triggers.help.1", "menu.setting.ds_triggers.help.2", ""],
        "DARNER_DS_TRIGGER_STRENGTH" => ["menu.setting.ds_trigger_strength.help.1", "menu.setting.ds_trigger_strength.help.2", ""],
        "DARNER_DS_HAPTICS" => ["menu.setting.ds_haptics.help.1", "menu.setting.ds_haptics.help.2", ""],
        "DARNER_GENERIC_PADS" => ["menu.setting.generic_pads.help.1", "menu.setting.generic_pads.help.2", ""],
        "DARNER_HID_PADS" => ["menu.setting.hid_pads.help.1", "menu.setting.hid_pads.help.2", ""],
        "DARNER_AMBIENT_CHROMA_SCRUB" => ["menu.setting.chroma_scrub.help.1", "menu.setting.chroma_scrub.help.2", ""],
        "DARNER_MIRROR_AMBIENT" => ["menu.setting.mirror_light.help.1", "menu.setting.mirror_light.help.2", ""],
        "DARNER_RAM_TRIM" => ["menu.setting.ram_trim.help.1", "menu.setting.ram_trim.help.2", "menu.setting.ram_trim.help.3"],
        "DARNER_PIPELINE_RELEASE" => ["menu.setting.pipeline_release.help.1", "menu.setting.pipeline_release.help.2", "menu.setting.pipeline_release.help.3"],
        "DARNER_TEXSPK_PASS_MS" => ["menu.setting.texture_pass_budget.help.1", "menu.setting.texture_pass_budget.help.2", "menu.setting.texture_pass_budget.help.3"],
        "DARNER_AUDIO_HEAP_LOCK" => ["menu.setting.audio_heap_lock.help.1", "menu.setting.audio_heap_lock.help.2", ""],
        "DARNER_RECORDING_THREADS" => ["menu.setting.recording_threads.help.1", "menu.setting.recording_threads.help.2", ""],
        "DARNER_BAKE_FLUSH_NARROW" => ["menu.setting.bake_flush_narrow.help.1", "menu.setting.bake_flush_narrow.help.2", ""],
        "DARNER_RAIN_RANGE" => ["menu.setting.rain_range.help.1", "menu.setting.rain_range.help.2", ""],
        "DARNER_RECORD_GUARD" => ["menu.setting.record_guard.help.1", "menu.setting.record_guard.help.2", "menu.setting.record_guard.help.3"],
        "DARNER_SKIP_TITLE_ASSERTS" => ["menu.setting.skip_title_asserts.help.1", "menu.setting.skip_title_asserts.help.2", "menu.setting.skip_title_asserts.help.3"],
        _ => [""; 3],
    }
}

/// What the action lines without a note of their own do.
const ABOUT_SAVE_RESTART: [&str; 3] = [
    "menu.help.save_restart.1",
    "menu.help.save_restart.2",
    "",
];
const ABOUT_SAVE_NEXT: [&str; 3] = [
    "menu.help.save_next.1",
    "menu.help.save_next.2",
    "",
];
const ABOUT_RESET: [&str; 3] = [
    "menu.help.reset.1",
    "menu.help.reset.2",
    "",
];
const ABOUT_CLOSE: [&str; 3] = [
    "menu.help.close.1",
    "",
    "",
];
const ABOUT_SAVE_QUIT: [&str; 3] = [
    "menu.help.save_quit.1",
    "menu.help.save_quit.2",
    "",
];
/// The lines after the settings; the three that save are the last.
const ACTIONS: [&str; 11] = [
    "menu.action.preload_shaders",
    "menu.action.clear_shader_cache",
    "menu.action.reset",
    "menu.action.export_save",
    "menu.action.import_save",
    "AUTO-DETECT: RUN AGAIN",
    "ZIP LOGS FOR A BUG REPORT",
    "menu.action.close",
    "menu.action.save_and_quit",
    "menu.action.save_and_restart",
    "menu.action.save",
];
/// The line that closes the menu, and the lines that save: and close the game, and start it
/// again, and no more.
const CLOSE: usize = 7;
const SAVE_QUIT: usize = 8;
const SAVE_RESTART: usize = 9;
const SAVE_NEXT: usize = 10;

/// What "AUTO-DETECT: RUN AGAIN" did, shown in place of the settings: UNDO, one line per change
/// (old -> new, and whether the old value was the player's or auto-detect's), the one-line
/// summary of what was found, then BACK last (as the other lists have it), picked at first
/// so a stray Enter undoes nothing. UNDO is kept until the list is left or F1 closes. The
/// summary and change lines are selectable and do nothing (the other lists have no
/// non-selectable line of their own text).
struct AutoDone {
    changes: Vec<crate::rig::Change>,
    /// [`crate::rig::short_summary`], on one line of the box.
    summary: String,
    undo: AutoUndo,
    /// The line picked.
    at: usize,
}

/// What UNDO puts back: the file's old values and its old mark ([`crate::rig::Written::undo`]),
/// and the menu's values as they were.
struct AutoUndo {
    file: Vec<(&'static str, String)>,
    values: Vec<String>,
    started: Vec<String>,
}

/// What Enter on the line picked in [`AutoDone`] does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AutoPick {
    Back,
    Undo,
    /// A line that only says something.
    Nothing,
}

impl AutoDone {
    const UNDO: usize = 0;

    /// The list after `done` wrote `rec`'s picks; `values` and `started` are the menu's before.
    fn new(rec: &crate::rig::Recommendation, done: &crate::rig::Written, values: Vec<String>, started: Vec<String>) -> AutoDone {
        let done = only_shown_changes(done.clone());
        let mut done = AutoDone {
            changes: done.changes.clone(),
            summary: drawn_text(&crate::rig::short_summary(rec)).chars().take(COLUMNS as usize - 2).collect(),
            undo: AutoUndo { file: done.undo(), values, started },
            at: 0,
        };
        done.at = done.back();
        done
    }

    /// Its lines: UNDO, the changes (or that there were none), the summary, BACK.
    fn len(&self) -> usize {
        3 + self.changes.len().max(1)
    }

    /// BACK's line, the last.
    fn back(&self) -> usize {
        self.len() - 1
    }

    fn step(&mut self, step: isize) {
        self.at = (self.at as isize + step).rem_euclid(self.len() as isize) as usize;
    }

    fn enter(&self) -> AutoPick {
        match self.at {
            Self::UNDO => AutoPick::Undo,
            at if at == self.back() => AutoPick::Back,
            _ => AutoPick::Nothing,
        }
    }

    /// Line `row` as text and its colour: UNDO in the colour of the actions, a change of the
    /// player's own value in a warning's (the help line says so).
    fn line(&self, row: usize) -> (String, Rgb) {
        if row == Self::UNDO {
            return (AUTO_UNDO.to_owned(), theme::CYAN);
        }
        if row == self.back() {
            return (BINDS_BACK.to_owned(), theme::PINK);
        }
        if row == self.back() - 1 {
            return (self.summary.clone(), theme::TEXT);
        }
        match self.changes.get(row - 1) {
            Some(change) => {
                let colour = if change.was == crate::rig::Origin::Player { theme::AMBER } else { theme::TEXT };
                (change_line(change), colour)
            }
            None => (AUTO_SAME.to_owned(), theme::TEXT),
        }
    }
}

/// `value` of row `key` as F1 shows it (an empty value: the row's own name for it, or NOT SET).
fn shown_for(key: &str, value: &str) -> String {
    let item = ITEMS.iter().find(|i| i.var == key);
    drawn_text(&item.map_or_else(|| value.to_ascii_uppercase(), |i| shown_value(i, value)))
}

/// `text` without its last word, or `None` when it is one word (or less).
fn without_last_word(text: &str) -> Option<&str> {
    text.trim_end().rsplit_once(' ').map(|(head, _)| head.trim_end())
}

/// `text` without a trailing ` (...)`, or `None` when it has none.
fn without_parenthetical(text: &str) -> Option<&str> {
    let text = text.trim_end();
    if !text.ends_with(')') {
        return None;
    }
    text.rfind(" (").map(|i| text[..i].trim_end())
}

/// A change as one line: `DLSS: QUALITY (YOURS) -> PERFORMANCE`. When too long, the old value
/// loses its trailing parenthetical (`(THE GAME)`) as a whole, then whole words, then the label is
/// shortened (its own parenthetical first): never part of a word, never the new value.
fn change_line(change: &crate::rig::Change) -> String {
    let width = COLUMNS as usize - 2;
    let item = ITEMS.iter().find(|i| i.var == change.key);
    let shown = |v: &str| shown_for(change.key, v);
    // Both resolution rows are called RESOLUTION in the list: say which console's.
    let label = match change.key {
        X_RES => "RESOLUTION (SERIES X)",
        S_RES => "RESOLUTION (SERIES S)",
        key => item.map_or(key, |i| i.label),
    };
    let label = drawn_text(label);
    let old = shown(change.old.as_deref().unwrap_or(""));
    let was = match change.was {
        crate::rig::Origin::Player => " (YOURS)",
        crate::rig::Origin::Auto => " (AUTO)",
        crate::rig::Origin::Unset => "",
    };
    let new = format!(" -> {}", shown(change.new));
    let line = |label: &str, old: &str| format!("{label}: {old}{was}{new}");
    let fits = |s: &str| s.chars().count() <= width;
    let (mut label, mut old) = (label.as_str(), old.as_str());
    if !fits(&line(label, old))
        && let Some(short) = without_parenthetical(old)
    {
        old = short;
    }
    // Whole words of the old value go before the label is touched, so "(SERIES X)" stays.
    while !fits(&line(label, old)) {
        match without_last_word(old) {
            Some(short) => old = short,
            None => break,
        }
    }
    while !fits(&line(label, old)) {
        match without_parenthetical(label).or_else(|| without_last_word(label)) {
            Some(short) => label = short,
            None => break,
        }
    }
    let out = line(label, old);
    // Still too long (one very long word): the front stays, the new value is kept whole.
    let over = out.chars().count().saturating_sub(width);
    if over == 0 {
        return out;
    }
    let keep = out.chars().count() - new.chars().count();
    let front: String = out.chars().take(keep.saturating_sub(over)).collect();
    format!("{front}{new}")
}

/// `done` without the changes that show the same value before and after (an unset row and an
/// empty pick both read OFF, say): they are not listed, counted or undone.
fn only_shown_changes(mut done: crate::rig::Written) -> crate::rig::Written {
    done.changes.retain(|c| shown_for(c.key, c.old.as_deref().unwrap_or("")) != shown_for(c.key, c.new));
    done
}

/// `text` in the box's letters: upper case, `;` as `,`, and anything the font lacks as a space.
fn drawn_text(text: &str) -> String {
    text.chars()
        .map(|c| match c.to_ascii_uppercase() {
            ';' => ',',
            c if c.is_ascii_alphanumeric() || "./%-><*:_=()+,!? ".contains(c) => c,
            _ => ' ',
        })
        .collect()
}

/// The read-only line under AUTO-DETECT: whether the settings are still as auto-detect set
/// them, from the file's `lines` ([`crate::rig::origin`]).
fn auto_status(lines: &[(String, String)]) -> String {
    let Some(mark) = crate::rig::auto_mark(lines) else {
        return "AUTO-DETECT HAS NOT SET THESE SETTINGS".to_owned();
    };
    let changed = mark.picks.iter().filter(|(k, _)| crate::rig::origin(k, lines) == crate::rig::Origin::Player).count();
    if changed == 0 {
        "ALL STILL AS AUTO-DETECT SET THEM".to_owned()
    } else {
        // (No apostrophe: the font has none.)
        format!("YOU CHANGED {changed} OF THE {} AUTO-DETECT SETTINGS", mark.picks.len())
    }
}
/// The line under MOUSE AND KEYBOARD that opens the list of key bindings ([`binds`]):
/// a setting of one value, never saved.
const BINDS: &str = "DARNER_MENU_KEY_BINDINGS";
const BINDS_TITLE: &str = "menu.bindings.title";
const BINDS_HINT: &str = "menu.navigation.escape_back";
const BINDS_HELP: &str = "menu.bindings.help";
const BINDS_BACK: &str = "menu.navigation.back_to_settings";
const BINDS_OFF: &str = "menu.bindings.keyboard_required";
/// A wait for a key ended because another program came in front ([`binds::Heard::Lost`]).
const BINDS_LOST: &str = "menu.bindings.focus_lost";
const ABOUT_BINDS: [&str; 3] = [
    "menu.help.binds.1",
    "menu.help.binds.2",
    "menu.help.binds.3",
];

/// What the start a restart asks for does before the game.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Then {
    /// Nothing: the game at once.
    Play,
    /// Makes every shader first (`DARNER_PRELOAD=1`, for that start alone).
    Preload,
    /// Deletes the shaders and pipelines made so far first (`DARNER_CLEAR_SHADERS=1`, for that
    /// start alone).
    ClearShaders,
}

impl Then {
    /// The PowerShell that sets the start's variable, before the launcher's command.
    fn switch(self) -> &'static str {
        match self {
            Then::Play => "",
            Then::Preload => "$env:DARNER_PRELOAD='1'; ",
            Then::ClearShaders => "$env:DARNER_CLEAR_SHADERS='1'; ",
        }
    }
}

fn get(var: &str) -> String {
    std::env::var(var).unwrap_or_default()
}

/// Where the menu saves: the file `DARNER_MENU_FILE` names (`darner play` sets it); else,
/// however the game was started (a script, another launcher), the one `darner play` reads at
/// every start, `darner-settings.txt` in `DARNER_HOME` or `%LOCALAPPDATA%\darner`.
pub(crate) fn settings_file() -> Option<std::path::PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(std::path::PathBuf::from);
    set("DARNER_MENU_FILE")
        .or_else(|| set("DARNER_HOME").map(|home| home.join("darner-settings.txt")))
        .or_else(|| set("LOCALAPPDATA").map(|base| base.join("darner").join("darner-settings.txt")))
}

/// The first start of a new darner.exe: the seconds it plays before it starts
/// again by itself (`DARNER_WARMUP_RESTART`, set by the launcher while the exe
/// has no mark under `%LOCALAPPDATA%\darner\warmed`). On the RTX 5070, every
/// new build's first run stayed at a flat 14 fps (Present ~40 ms) for as long as
/// it ran, and every later run was normal (27-29 fps), even after a first run of
/// 45 seconds; a copy of an exe already run was fast at once (2026-11-27). Likely
/// the driver's cache of the program; not ours to fix, so it is run through once.
/// Draws in a frame from which the warm-up's time counts: the game's scenes
/// (loading into the world: about 300, in the world: thousands), not its
/// title screen and menus (about 10).
const SCENE_DRAWS: u64 = 100;

pub(crate) fn warmup_seconds() -> Option<u64> {
    get("DARNER_WARMUP_RESTART").parse().ok().filter(|s| *s > 0)
}

/// Marks this darner.exe as warmed up, whether it went down. Only a
/// written mark can end the warm-up: the launcher arms a new one whenever
/// none exists (`apps/darner/src/play.rs`, `warmup_mark`), so the write's
/// result is what decides whether the restart is safe to do.
fn mark_written(mark: &std::path::Path) -> bool {
    if let Some(dir) = mark.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::write(mark, "this darner.exe was warmed up (its first start, then a restart)\r\n").is_ok()
}

/// The start's notice lines for the warm-up start ([`warmup_seconds`]).
pub(crate) fn warmup_notice(seconds: u64) -> Vec<String> {
    vec![
        tr("hud.warmup.title").to_owned(),
        darner_core::i18n::format("hud.warmup.restart_delay", &[&seconds]),
        tr("hud.warmup.load_game").to_owned(),
        tr("hud.warmup.once_per_version").to_owned(),
        tr("hud.warmup.slow_without_restart").to_owned(),
        String::new(),
    ]
}

/// Starts `command_line` in a console window of its own, with that console's input and output.
/// (`std::process::Command` always hands its child this process's standard handles: the restarted
/// launcher then wrote into the old launcher's pipe and log, not its own window, and kept the old
/// launcher waiting on that pipe.)
fn new_console(command_line: &str, cwd: Option<&std::ffi::OsStr>) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{CREATE_NEW_CONSOLE, CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW};
    let mut line: Vec<u16> = command_line.encode_utf16().chain(Some(0)).collect();
    let cwd = cwd.map(|p| p.encode_wide().chain(Some(0)).collect::<Vec<_>>());
    // SAFETY: plain structs, zero is their empty value.
    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut process: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `line` is a writable, terminated UTF-16 string; no handles inherited; this
    // process's environment. The optional directory stays alive through the call.
    let made = unsafe {
        CreateProcessW(
            std::ptr::null(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_NEW_CONSOLE,
            std::ptr::null(),
            cwd.as_ref().map_or(std::ptr::null(), |p| p.as_ptr()),
            &startup,
            &mut process,
        )
    };
    if made == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the two handles CreateProcessW gave, closed once.
    unsafe {
        CloseHandle(process.hThread);
        CloseHandle(process.hProcess);
    }
    Ok(())
}

/// Whether a change of `item` shows at once. Frame generation does when this run started with
/// it ready (the launcher asks for that whenever Streamline is there).
fn live(item: &Item) -> bool {
    item.live
        || (item.var == "DARNER_MENU_FRAMEGEN" && crate::streamline::framegen_live())
        || (item.var == REFLEX && crate::streamline::reflex_ready())
}

/// Whether the frame-rate line is shown at the top while the menu is closed
/// (`DARNER_FPS_LINE=0`: not; the menu changes it).
/// `DARNER_HUD_SIDE=right` (F1, FPS AND STATS POSITION): the frame-rate line and the stats
/// panel in the top right corner. They sat top left only, over what the title shows there
/// (asked for in the v2026.12.01.02 discussion).
pub(super) fn hud_right() -> &'static AtomicBool {
    static ON: OnceLock<AtomicBool> = OnceLock::new();
    ON.get_or_init(|| AtomicBool::new(std::env::var(HUD_SIDE).is_ok_and(|v| hud_side_right(&v))))
}

/// `DARNER_HUD_SIDE=bottom-left` or `bottom-right`: the frame-rate line and the stats panel in a
/// bottom corner. In the top corners they covered the title's health (left) and its cash and
/// ammunition (right).
pub(super) fn hud_bottom() -> &'static AtomicBool {
    static ON: OnceLock<AtomicBool> = OnceLock::new();
    ON.get_or_init(|| AtomicBool::new(std::env::var(HUD_SIDE).is_ok_and(|v| hud_side_bottom(&v))))
}

/// Whether a `DARNER_HUD_SIDE` value puts them on the right.
fn hud_side_right(value: &str) -> bool {
    matches!(value, "right" | "bottom-right")
}

/// Whether a `DARNER_HUD_SIDE` value puts them at the bottom.
fn hud_side_bottom(value: &str) -> bool {
    value.starts_with("bottom")
}

/// The top edge of a box `h` high in a picture `height` high, `margin` from the edge the
/// frame-rate line and the panel are at ([`hud_bottom`]); at the picture's edge where it does
/// not fit.
pub(super) fn hud_y(bottom: bool, h: u32, height: u32, margin: u32) -> u32 {
    let room = height.saturating_sub(h);
    if bottom { room.saturating_sub(margin) } else { margin.min(room) }
}

/// The left edge of a box `w` wide in a picture `width` wide, `margin` from the side the
/// frame-rate line and the panel are on ([`hud_right`]); at the picture's edge where it
/// does not fit.
pub(super) fn hud_x(right: bool, w: u32, width: u32, margin: u32) -> u32 {
    let room = width.saturating_sub(w);
    if right { room.saturating_sub(margin) } else { margin.min(room) }
}

fn fps_line_on() -> &'static AtomicBool {
    static ON: OnceLock<AtomicBool> = OnceLock::new();
    ON.get_or_init(|| AtomicBool::new(std::env::var_os("DARNER_FPS_LINE").is_none_or(|v| v != "0")))
}

/// That line: the frames rendered a second and, while frame generation shows more, those shown.
fn fps_line() -> Option<(u32, u32)> {
    if !fps_line_on().load(Ordering::Relaxed) {
        return None;
    }
    // The stats panel has that corner (F3), and says the same.
    if super::panel::shown().load(Ordering::Relaxed) {
        return None;
    }
    let tenths = super::METER_FPS_TENTHS.load(Ordering::Relaxed);
    if tenths == 0 {
        return None;
    }
    Some((tenths, crate::streamline::shown_per_frame()))
}

fn format_fps_line(tenths: u32, per: u32) -> String {
    let fps = f64::from(tenths) / 10.0;
    let label = tr("hud.fps");
    match per {
        1 => format!("{label} {fps:.1}"),
        per => format!("{label} {fps:.1}  {} {:.1}", tr("hud.frame_generation"), fps * f64::from(per)),
    }
}

/// The index of `value` among the item's values (an unknown value: shown as
/// itself, at the end).
fn index_of(item: &Item, value: &str) -> Option<usize> {
    if matches!(item.var, "DARNER_SHADOW_LIFT" | SHARPEN | PRELOAD_JOBS) && value.is_empty() {
        return Some(0);
    }
    // Unset is OFF, the middle step.
    if item.var == "DARNER_EXPOSURE" && value.is_empty() {
        return item.values().iter().position(|(v, _)| *v == "0");
    }
    item.values().iter().position(|(v, _)| *v == value)
}

/// What the menu shows for `value`: its label, an unknown value as itself,
/// and a value the launcher did not set (a start without play.ps1) as
/// "menu.value.not_set" rather than a blank.
fn setting_value<'a>(item: &Item, value: &'a str) -> (&'a str, &'a str) {
    match index_of(item, value) {
        Some(i) => {
            let label = item.values()[i].1;
            (label, menu_text(label))
        }
        None if value.is_empty() => ("menu.value.not_set", tr("menu.value.not_set")),
        None => (value, value),
    }
}

/// At larger Series S outputs the saved numbers select upscaling modes. Show the
/// size the launcher targets with DLSS. A missing SDK or the PC FSR path
/// can keep the smaller output at startup, so the preview is conditional.
fn large_series_s_resolution(
    scene: &str, picture: &str, dlss: &str, pc_fsr: bool, streamline_configured: bool,
) -> Option<(String, Option<String>)> {
    let output = match picture {
        "1440" => [2560, 1440],
        "4k" => [3840, 2160],
        _ => return None,
    };
    let (_, mut mode) = *S_MODES.iter().find(|(size, _)| *size == scene)?;
    if matches!(dlss, "" | "off") {
        if !pc_fsr {
            return Some((tr("menu.option.series_s_resolution.720").to_owned(), None));
        }
        mode = "quality";
    }
    let item = ITEMS.iter().find(|i| i.var == DLSS)?;
    let choice = shown_value(item, mode);
    if pc_fsr || !streamline_configured {
        return Some((choice, None));
    }
    let target = crate::streamline::Mode::from_name(mode)?.for_series_s_output(output);
    let [width, height] = target.render_size(output);
    let effective = shown_value(item, target.name());
    let detail = darner_core::i18n::format("menu.look.selected_dlss", &[&choice]);
    Some((format!("{effective} ({width}X{height})"), Some(detail)))
}

/// [`setting_value`]'s shown text, owned, with an unknown value in capitals (the menu's own
/// rows, AUTO-DETECT's list of changes).
fn shown_value(item: &Item, value: &str) -> String {
    match index_of(item, value) {
        Some(_) => setting_value(item, value).1.to_owned(),
        None if value.is_empty() => tr("menu.value.not_set").to_owned(),
        None => value.to_ascii_uppercase(),
    }
}

// Some menu text is already formatted, such as folder paths, adapter names and status messages.
fn menu_text(text: &str) -> &str {
    if text.starts_with("menu.") { tr(text) } else { text }
}
/// Q and E: the tab before and the tab after.
const VK_Q: u16 = 0x51;
const VK_E: u16 = 0x45;

#[derive(Clone, Copy)]
enum MenuKey {
    Keyboard(u16),
    Pad(u16),
    // Keep the sampled position on both edges so a short click is tested where it began and ended.
    Mouse {
        vk: u16,
        down: bool,
        position: Option<(i32, i32, i32, i32)>,
    },
}

static MENU_KEYS: Mutex<Vec<MenuKey>> = Mutex::new(Vec::new());

// The target under the left button, retained until release so dragging off cancels the click.
static MOUSE_LEFT_PRESS: Mutex<Option<MouseTarget>> = Mutex::new(None);

// A toggle stays pending until the frame has applied it or focus loss cancels it.
// The input sampler can run many times before a single presented frame.
static PAD_TOGGLES: AtomicUsize = AtomicUsize::new(0);
// Invalidate pad events even if a frame has already taken them out of the queue.
static PAD_GENERATION: AtomicUsize = AtomicUsize::new(0);

/// Whether F1 is open, and whether a controller toggle is queued or being processed.
pub fn settings_pad_capture() -> (bool, bool) {
    let pending = PAD_TOGGLES.load(Ordering::Acquire) != 0;
    (crate::SETTINGS_MENU_OPEN.load(Ordering::Relaxed), pending)
}

/// Queue a controller action from GameInput's pad sampler. When the pad loses
/// focus or disconnects, cancel its unconsumed actions. Keyboard events retain
/// their original order in both cases.
pub fn settings_pad_key(key: Option<u16>) {
    let mut keys = MENU_KEYS.lock().unwrap_or_else(|e| e.into_inner());
    match key {
        Some(vk) => {
            if vk == VK_F1 {
                PAD_TOGGLES.fetch_add(1, Ordering::Relaxed);
            }
            keys.push(MenuKey::Pad(vk));
        }
        None => {
            PAD_GENERATION.fetch_add(1, Ordering::Release);
            keys.retain(|key| {
                if matches!(key, MenuKey::Pad(VK_F1)) {
                    PAD_TOGGLES.fetch_sub(1, Ordering::Release);
                }
                matches!(key, MenuKey::Keyboard(_))
            });
        }
    }
}

fn focused() -> bool {
    let mut process = 0;
    // SAFETY: plain queries; room for the answer.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return false;
        }
        GetWindowThreadProcessId(hwnd, Some(&mut process));
    }
    process == std::process::id()
}

/// How long an arrow key is held before it repeats, and how often it repeats from then on.
const REPEAT_DELAY: Duration = Duration::from_millis(300);
const REPEAT_EVERY: Duration = Duration::from_millis(60);

/// How many presses a key held down for `held` has made by now: one as it goes down and,
/// if it `repeats`, one more at [`REPEAT_DELAY`] and at every [`REPEAT_EVERY`] after that.
fn presses_due(held: Duration, repeats: bool) -> u32 {
    if !repeats || held < REPEAT_DELAY {
        return 1;
    }
    2 + ((held - REPEAT_DELAY).as_millis() / REPEAT_EVERY.as_millis()) as u32
}

/// Whether a watched key makes a press at this look. `held`: since when it is down and the
/// presses it has made (none while it is up); `down`: whether it is held `now`; `repeats`:
/// whether it may repeat now (an arrow, the menu open). A look that comes late makes one
/// press, not all it missed. A key that may not repeat at some look while it is held (it
/// went down with the menu closed, or the menu closed under it) makes no more presses
/// until it is let go: an arrow held from the game does not run through the rows.
fn key_press(held: &mut Option<(Instant, u32)>, down: bool, now: Instant, repeats: bool) -> bool {
    if !down {
        *held = None;
        return false;
    }
    match held {
        None => {
            *held = Some((now, if repeats { 1 } else { u32::MAX }));
            true
        }
        Some((_, made)) if !repeats => {
            *made = u32::MAX;
            false
        }
        Some((since, made)) => {
            let due = presses_due(now.saturating_duration_since(*since), true);
            let press = due > *made;
            *made = (*made).max(due);
            press
        }
    }
}

/// Cursor client coordinates and client-area size, sampled at a mouse-button transition.
fn mouse_client_position() -> Option<(i32, i32, i32, i32)> {
    // SAFETY: plain foreground-window and cursor queries.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }

        let mut process = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut process));
        if process != std::process::id() {
            return None;
        }

        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_err() || !ScreenToClient(hwnd, &mut pt).as_bool() {
            return None;
        }

        let mut rect = RECT::default();
        if GetClientRect(hwnd, &mut rect).is_err() {
            return None;
        }

        Some((pt.x, pt.y, rect.right - rect.left, rect.bottom - rect.top))
    }
}

/// Samples input every 10 ms so short presses are not lost between presented frames.
/// Mouse transitions retain their positions; held arrows repeat while the menu is open.
fn watch_keys() {
    static WATCH: std::sync::Once = std::sync::Once::new();
    WATCH.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("settings menu keys".into())
            .spawn(|| {
                const WATCHED: [u16; 11] = [
                    VK_F1, VK_UP, VK_DOWN, VK_LEFT, VK_RIGHT, VK_RETURN, VK_ESCAPE, VK_LBUTTON,
                    VK_RBUTTON, VK_Q, VK_E,
                ];

                let now = Instant::now();
                let mut held: [Option<(Instant, u32)>; WATCHED.len()] = [None; WATCHED.len()];

                // A key or mouse button already held when the watcher starts is not a press.
                let ours = focused();
                for (i, &vk) in WATCHED.iter().enumerate() {
                    // SAFETY: a plain query.
                    if ours && unsafe { GetAsyncKeyState(i32::from(vk)) } < 0 {
                        held[i] = Some((now, u32::MAX));
                    }
                }

                loop {
                    std::thread::sleep(Duration::from_millis(10));

                    let ours = focused();
                    let open = Menu::open();
                    let now = Instant::now();

                    for (i, &vk) in WATCHED.iter().enumerate() {
                        // SAFETY: a plain query.
                        let down = ours && unsafe { GetAsyncKeyState(i32::from(vk)) } < 0;
                        let is_mouse = vk == VK_LBUTTON || vk == VK_RBUTTON;
                        let repeats = open && matches!(vk, VK_UP | VK_DOWN | VK_LEFT | VK_RIGHT);
                        let was_down = held[i].is_some();
                        let pressed = key_press(&mut held[i], down, now, repeats);

                        if is_mouse {
                            if was_down != down && open {
                                MENU_KEYS.lock().unwrap_or_else(|e| e.into_inner()).push(MenuKey::Mouse {
                                    vk,
                                    down,
                                    position: mouse_client_position(),
                                });
                            }
                        } else if pressed {
                            MENU_KEYS.lock().unwrap_or_else(|e| e.into_inner()).push(MenuKey::Keyboard(vk));
                        }
                    }
                }
            });
    });
}

/// The settings box's size at a scale. Its parts are laid out in units of [`Layout::k`] (one
/// unit a pixel at 1080 lines); the picture is drawn by them ([`render_hits`]) and the mouse
/// is mapped by where they were drawn ([`Hits`]), so a click lands on the part drawn there at
/// every scale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    /// The scale in percent ([`ui_scale`]).
    pct: u32,
    width: u32,
    height: u32,
}

/// The box in units: its size, the list (its left and right, the first row's top, a row's
/// height), the buttons under it, and the description beside it.
const BOX_W: f32 = 1180.0;
const BOX_H: f32 = 700.0;
const LIST_LEFT: f32 = 24.0;
const LIST_RIGHT: f32 = 760.0;
const LIST_TOP: f32 = 136.0;
const ROW_H: f32 = 44.0;
const BUTTONS_TOP: f32 = 548.0;
const BUTTON_H: f32 = 36.0;
const ABOUT_LEFT: f32 = 800.0;
/// The tabs: one for each page of the PAGE row, in its order.
const TABS: [&str; 10] = [
    "menu.tab.picture",
    "menu.tab.effects",
    "menu.tab.lighting",
    "menu.tab.memory",
    "menu.tab.framegen",
    "menu.tab.display",
    "menu.tab.stats",
    "menu.tab.controls",
    "menu.tab.tools",
    "menu.tab.advanced",
];

impl Layout {
    fn new(pct: u32) -> Layout {
        let k = Self::unit(pct);
        Layout { pct, width: (BOX_W * k).round() as u32, height: (BOX_H * k).round() as u32 }
    }

    /// Pixels a unit at `pct` percent: 1 at 1080 lines.
    fn unit(pct: u32) -> f32 {
        layout_scale(pct) as f32 / 117.0
    }

    fn k(&self) -> f32 {
        Self::unit(self.pct)
    }

    /// Where the box lies in a picture of `width` x `height`: in the middle, as much of it
    /// as the picture holds. Its left, its top, and the size shown.
    fn placed(&self, (width, height): (u32, u32)) -> (u32, u32, u32, u32) {
        let (w, h) = (self.width.min(width), self.height.min(height));
        ((width - w) / 2, (height - h) / 2, w, h)
    }

    /// The frame-rate line's box in the corner while the menu is closed: its room for the
    /// text (the box is as wide as the text needs, this at the most), its height, and its
    /// margin from the picture's edges.
    fn pill(&self) -> (u32, u32, u32) {
        let lp = layout_scale(self.pct);
        (s(340, lp).min(self.width), s(30, lp), s(10, lp))
    }
}

/// Maps client-area coordinates `(cx, cy)` inside `(client_w, client_h)` to swap-chain
/// coordinates `(bx, by)` inside `(width, height)`.
fn client_to_backbuffer(cx: i32, cy: i32, client_w: i32, client_h: i32, width: u32, height: u32) -> Option<(u32, u32)> {
    if client_w <= 0 || client_h <= 0 || width == 0 || height == 0 {
        return None;
    }
    if cx < 0 || cy < 0 || cx >= client_w || cy >= client_h {
        return None;
    }
    let bx = ((cx as u64 * u64::from(width)) / client_w as u64) as u32;
    let by = ((cy as u64 * u64::from(height)) / client_h as u64) as u32;
    Some((bx.min(width - 1), by.min(height - 1)))
}

/// The mouse in one of our windows in front, in coordinates of a swap chain of
/// `(width, height)`; none outside it or with another window in front.
pub(super) fn cursor_on((width, height): (u32, u32)) -> Option<(u32, u32)> {
    if width == 0 || height == 0 {
        return None;
    }
    // SAFETY: plain window and cursor queries against the foreground window.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }
        let mut process = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut process));
        if process != std::process::id() {
            return None;
        }
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_err() || !ScreenToClient(hwnd, &mut pt).as_bool() {
            return None;
        }
        let mut rect = RECT::default();
        if GetClientRect(hwnd, &mut rect).is_err() {
            return None;
        }
        client_to_backbuffer(pt.x, pt.y, rect.right - rect.left, rect.bottom - rect.top, width, height)
    }
}

/// What is under the mouse: a row and its step, or a tab's destination and exact hit rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BoxHit {
    row: usize,
    step: isize,
    /// Destination page for a tab or Q/E hit.
    tab: Option<usize>,
    /// Index in `Hits::tabs`, distinguishing a tab from Q/E even when they share a destination.
    tab_hit: Option<usize>,
}

/// Row numbers are local to each of the menu's lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuList {
    Settings,
    Imports,
    Bindings,
    AutoDetect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MouseTarget {
    list: MenuList,
    hit: BoxHit,
}

/// Where the parts of a drawn box are, in pixels from its upper left corner.
#[derive(Clone, Debug, Default, PartialEq)]
struct Hits {
    /// A row of the view (its index in [`View::rows`]), its rectangle, and the stretch of
    /// it (left and right) that steps a setting back.
    rows: Vec<(usize, [u32; 4], Option<(u32, u32)>)>,
    /// The Q and E boxes, then the tabs: the page each turns to, and its rectangle.
    tabs: Vec<(usize, [u32; 4])>,
    /// The lowest line of the description beside the list ends this many pixels from the
    /// box's top.
    about_bottom: u32,
}

fn inside(r: [u32; 4], (x, y): (u32, u32)) -> bool {
    x >= r[0] && x < r[2] && y >= r[1] && y < r[3]
}

/// Maps swap-chain coordinates `(bx, by)` to the part of the box drawn there: `visible_rows`
/// are the menu's rows behind the view's rows, `hits` where the box `layout` lays out in the
/// middle of the picture drew them.
fn hit_test_menu_box((bx, by): (u32, u32), (width, height): (u32, u32), layout: &Layout, hits: &Hits, visible_rows: &[usize]) -> Option<BoxHit> {
    if width == 0 || height == 0 {
        return None;
    }
    let (box_x, box_y, w, h) = layout.placed((width, height));
    if bx < box_x || bx >= box_x + w || by < box_y || by >= box_y + h {
        return None;
    }
    let at = (bx - box_x, by - box_y);
    // Keep the destination and rectangle index: Q/E can lead to the same page as a tab.
    if let Some(tab_hit) = hits.tabs.iter().position(|(_, r)| inside(*r, at)) {
        let (tab, _) = &hits.tabs[tab_hit];
        let row = ITEMS.iter().position(|i| i.var == PAGE)?;
        return Some(BoxHit {
            row,
            step: 0,
            tab: Some(*tab),
            tab_hit: Some(tab_hit),
        });
    }
    let (index, _, back) = hits.rows.iter().find(|(_, r, _)| inside(*r, at))?;
    let step = if back.is_some_and(|(l, r)| at.0 >= l && at.0 < r) { -1 } else { 1 };
    Some(BoxHit { row: *visible_rows.get(*index)?, step, tab: None, tab_hit: None })
}

/// An action's name on its button: without what it says in brackets (the panel beside the
/// list says that while it is picked).
fn button_name(text: &str) -> &str {
    // A Chinese text's brackets are full width, with no space before them.
    let cut = [" (", "\u{ff08}"].iter().filter_map(|open| text.find(open)).min();
    cut.map_or(text, |at| &text[..at])
}

/// A row of the list as it is drawn.
#[derive(Clone, Debug, PartialEq)]
enum Row {
    /// A setting: its name, the value shown in `colour`, and its mark (`*`: changed, `LIVE`:
    /// applies at once). `var` names it; an on/off one is drawn as a switch (`toggle`), the
    /// others with their place among the values (`place`, from 1) and arrows.
    Setting { label: &'static str, value: String, detail: Option<String>, colour: Rgb, mark: &'static str, var: &'static str, toggle: Option<bool>, place: Option<(usize, usize)> },
    /// A key binding: its name and its keys.
    Bind { label: &'static str, value: String },
    /// A line that does something when picked (an action, a save to import, the way back);
    /// an action of the settings is drawn as a button under the list.
    Line { text: String, colour: Rgb, strong: bool, action: bool },
}

/// What the box shows, top to bottom. The picture is drawn from it, and the tests read it
/// as lines of text.
#[derive(Clone, Debug, PartialEq)]
struct View {
    title: &'static str,
    hint: &'static str,
    help: &'static str,
    /// A line in the first row's place (the list of saves, while it is empty).
    lead: Option<&'static str>,
    rows: Vec<Row>,
    /// Which of `rows` is picked.
    picked: Option<usize>,
    /// What the row picked does, and the colour it is said in.
    about: [&'static str; 3],
    about_colour: Rgb,
    note: String,
    /// The settings' tabs: the page shown, by its place among [`TABS`], and whether the
    /// tabs themselves are picked (the PAGE row). None in the lists of saves and keys.
    tabs: Option<(usize, bool)>,
    /// The tab (or the Q or E box) under the mouse, by its place in [`Hits::tabs`]: drawn
    /// lit, as a desktop tab is on hover.
    hover_tab: Option<usize>,
    /// The list's first row shown and how many rows it has (a scroll bar when they do not
    /// all fit).
    scroll: (usize, usize),
}

impl View {
    /// The slot of the first row: after the lead, if there is one.
    fn first_slot(&self) -> usize {
        usize::from(self.lead.is_some())
    }

    /// The box as lines of text: a title, a help line, a blank, the rows (the one picked
    /// after `>`), a blank, what the row picked does, a note and the link.
    #[cfg(test)]
    fn lines(&self) -> Vec<String> {
        let mut out = vec![format!("{}  {}", tr(self.title), tr(self.hint)), tr(self.help).to_owned(), String::new()];
        out.extend(self.lead.map(|lead| format!("  {}", tr(lead))));
        for (i, row) in self.rows.iter().enumerate() {
            let cursor = if self.picked == Some(i) { '>' } else { ' ' };
            let line = match row {
                Row::Setting { label, value, mark, .. } => {
                    format!("{cursor} {:<27} < {value} >{}{}", tr(label), if mark.is_empty() { "" } else { " " }, menu_text(mark))
                }
                Row::Bind { label, value } => format!("{cursor} {:<27} {value}", tr(label)),
                Row::Line { text, .. } => format!("{cursor} {text}"),
            };
            out.push(line.chars().take(COLUMNS as usize).collect());
        }
        while out.len() < 3 + ROWS {
            out.push(String::new());
        }
        out.push(String::new());
        out.extend(self.about.iter().map(|l| menu_text(l).to_owned()));
        out.push(menu_text(&self.note).to_owned());
        out.push(REPO.to_owned());
        out
    }
}

/// The colour a setting's value is shown in: what is on, what is off, the picture's choices,
/// and the rest.
fn value_colour(var: &str, shown: &str) -> Rgb {
    if var == PAGE {
        return theme::PINK;
    }
    match shown {
        "menu.value.on" | "menu.value.shown" | "menu.option.reflex.boost" | "2X" | "3X" | "4X" | "5X" | "menu.option.frame_generation.6" => theme::MINT,
        "menu.value.off" | "menu.value.hidden" | "menu.value.none" | "menu.option.gray_shadow_lift.0" | "menu.option.exposure.0"
        | "menu.option.stats_transparency.default" | "menu.value.stage_off" | "menu.option.join_parts.default" | "menu.value.not_set" => theme::MUTED,
        _ if matches!(var, PRESET | DLSS | X_RES | S_RES | CONSOLE | BINDS) => theme::CYAN,
        _ => theme::TEXT,
    }
}

/// The colour of an action's line, picked or not.
fn action_colour(action: usize, picked: bool) -> Rgb {
    match action {
        SAVE_RESTART | SAVE_QUIT => theme::PINK,
        SAVE_NEXT | EXPORT | IMPORT | AUTO | LOGS => theme::CYAN,
        CLEAR | RESET => theme::AMBER,
        _ if picked => theme::TEXT,
        _ => theme::LABEL,
    }
}

/// Words kept in capitals when a text is shown in ordinary letters ([`nice`], [`sentence`]).
const CAPITALS: &[&str] = &[
    "DLSS", "DLAA", "NIS", "FPS", "GPU", "CPU", "RAM", "VRAM", "RTX", "MFG", "FSR", "HUD", "KB", "MB", "GB", "PC", "UI", "NVIDIA", "AMD", "IME",
    "ESC", "HDR", "BVH", "SSR", "LB", "RB", "LT", "RT", "LS", "RS", "DARNER", "NOT", "II",
];

/// `text` (in capitals, as the menu's texts are) in ordinary letters: each word with a capital
/// first (`title`) or only a sentence's first (else). The names in [`CAPITALS`], a letter
/// before a digit (F1, L3) and a single letter (SERIES X) stay as they are; a letter after a
/// digit (2X, 2560X1440) is made small, but not the K of 4K.
fn cased(text: &str, title: bool) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut start_of_sentence = true;
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].is_ascii_alphabetic() {
            if (chars[i] == '.' || chars[i] == ':') && !chars.get(i + 1).is_some_and(char::is_ascii_alphanumeric) {
                start_of_sentence = true;
            } else if chars[i].is_ascii_digit() {
                start_of_sentence = false;
            }
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let begin = i;
        while i < chars.len() && chars[i].is_ascii_alphabetic() {
            i += 1;
        }
        let word: String = chars[begin..i].iter().collect();
        let after_digit = begin > 0 && chars[begin - 1].is_ascii_digit();
        let before_digit = chars.get(i).is_some_and(char::is_ascii_digit);
        let upper = word.to_ascii_uppercase();
        // A name (darner.exe), or the end of a word after an apostrophe (STEP'S, DON'T).
        let in_a_name = begin > 0 && matches!(chars[begin - 1], '.' | '\'');
        let shown = if in_a_name {
            word.to_ascii_lowercase()
        } else if after_digit {
            if upper == "K" || upper == "GB" || upper == "MB" || upper == "KB" { upper } else { word.to_ascii_lowercase() }
        } else if before_digit || CAPITALS.contains(&upper.as_str()) || (word.len() == 1 && (title || upper != "A")) {
            upper
        } else if title || start_of_sentence {
            let mut w = word.to_ascii_lowercase();
            w[..1].make_ascii_uppercase();
            w
        } else {
            word.to_ascii_lowercase()
        };
        out.push_str(&shown);
        start_of_sentence = false;
    }
    out
}

fn nice(text: &str) -> String {
    cased(menu_text(text), true)
}

fn sentence(text: &str) -> String {
    cased(menu_text(text), false)
}

/// `text` broken into lines at most `room` pixels wide in `face`.
fn wrapped(c: &mut Canvas, text: &str, face: Face, room: i32) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for (word, spaced) in words_of(text) {
        let tried = match (line.is_empty(), spaced) {
            (true, _) => word.to_owned(),
            (false, true) => format!("{line} {word}"),
            (false, false) => format!("{line}{word}"),
        };
        if !line.is_empty() && c.text_width(&tried, face) > room {
            lines.push(std::mem::replace(&mut line, word.to_owned()));
        } else {
            line = tried;
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// `text` as it is when it is at most `room` pixels wide in `face`, else cut short and ended
/// with "\u{2026}" (nothing, when not even that fits).
fn cut(c: &mut Canvas, text: &str, face: Face, room: i32) -> String {
    if c.text_width(text, face) <= room {
        return text.to_owned();
    }
    let mark = c.text_width("\u{2026}", face);
    let mut keep = c.fitted(text, face, room - mark).trim_end();
    // The face is picked by the text (Chinese in its own), so the cut text is measured whole.
    loop {
        let shown = format!("{keep}\u{2026}");
        if c.text_width(&shown, face) <= room {
            return shown;
        }
        match keep.char_indices().next_back() {
            Some((at, _)) => keep = keep[..at].trim_end(),
            None => return String::new(),
        }
    }
}

/// Line `n` of `lines` as the description shows it with its top at `top`: None when it would
/// reach below `floor`; when it is the last that does (`step` pixels between lines) and more
/// lines follow, it ends with "\u{2026}".
fn about_line(c: &mut Canvas, lines: &[String], n: usize, face: Face, room: i32, (top, floor): (i32, i32), step: i32) -> Option<String> {
    let lh = c.text_size(&lines[n], face).1;
    if top + lh > floor {
        return None;
    }
    if n + 1 < lines.len() && top + 2 * lh + step > floor {
        return Some(cut(c, &format!("{} \u{2026}", lines[n]), face, room));
    }
    Some(lines[n].clone())
}

/// The values `item` takes as the description lists them, each with whether it is the
/// current one (`at`, from 1, as [`Row::Setting::place`] counts).
fn about_values(item: &Item, at: usize) -> Vec<(String, bool)> {
    item.values().iter().enumerate().map(|(i, (value, _))| (nice(&shown_value(item, value)), i + 1 == at)).collect()
}

/// The pieces a line of `text` may break between, each with whether a space comes before it:
/// its words, and each Chinese character on its own (Chinese has no spaces between words).
/// Closing punctuation (，。、） and the like) stays with the character before it: a line
/// never begins with it.
fn words_of(text: &str) -> Vec<(&str, bool)> {
    let wide = |ch: char| ('\u{3000}'..='\u{9fff}').contains(&ch) || ('\u{ff00}'..='\u{ffef}').contains(&ch);
    let closing = |ch: char| "，。、：；！？）」』】〉》".contains(ch);
    let mut out: Vec<(&str, bool)> = Vec::new();
    for word in text.split_whitespace() {
        let mut spaced = true;
        let mut start = 0;
        // Where the last piece of this word begins.
        let mut last: Option<usize> = None;
        for (at, ch) in word.char_indices() {
            if wide(ch) {
                if start < at {
                    out.push((&word[start..at], spaced));
                    last = Some(start);
                    spaced = false;
                }
                let end = at + ch.len_utf8();
                match last {
                    Some(from) if closing(ch) => {
                        if let Some(piece) = out.last_mut() {
                            piece.0 = &word[from..end];
                        }
                    }
                    _ => {
                        out.push((&word[at..end], spaced));
                        last = Some(at);
                    }
                }
                spaced = false;
                start = end;
            }
        }
        if start < word.len() {
            out.push((&word[start..], spaced));
        }
    }
    out
}

/// The box's picture: `view` drawn by `layout`.
#[cfg(test)]
fn render(view: &View, layout: &Layout) -> Option<Canvas> {
    render_hits(view, layout).map(|(canvas, _)| canvas)
}

/// The box's picture, `view` drawn by `layout`, and where its parts are. Dark, with the
/// accents' gradient (pink running into cyan) along the top, on the tab and the button
/// picked, on a switch that is on and behind the row picked.
fn render_hits(view: &View, layout: &Layout) -> Option<(Canvas, Hits)> {
    let k = layout.k();
    let mut c = Canvas::new(layout.width, layout.height)?;
    let mut hits = Hits::default();
    let p = |v: f32| v * k;
    let px = |v: f32| (v * k).round() as i32;
    let font = |size: f32, bold: bool| Face::ui(((size * k).round() as u32).max(8), bold);
    let rect = |x0: f32, y0: f32, x1: f32, y1: f32| [p(x0).round().max(0.0) as u32, p(y0).round().max(0.0) as u32, p(x1).round() as u32, p(y1).round() as u32];
    let (w, h) = (BOX_W, BOX_H);
    let hair = p(1.0).max(1.0);

    // The ground: dark, a little more violet to the right, a frame and the gradient on top.
    c.clear(theme::BG);
    c.shade((0.0, 0.0, p(w), p(h)), theme::BG, theme::ROW_HI, 1.0, 1.0);
    c.stroke_border(border(layout.pct), layout.height, theme::BORDER);
    c.shade((0.0, 0.0, p(w), p(4.0)), theme::PINK, theme::CYAN, 1.0, 1.0);

    // The title, and how the box closes.
    c.text_mid(px(36.0), px(44.0), &nice(view.title), font(32.0, true), theme::TEXT, false);
    c.text_mid(px(w - 36.0), px(44.0), &sentence(view.hint), font(15.0, false), theme::MUTED, true);

    // The tabs, or the list's help line.
    let (tab_top, tab_bottom) = (78.0, 112.0);
    let tab_mid = px((tab_top + tab_bottom) / 2.0);
    if let Some((tab, focused)) = view.tabs {
        let n = TABS.len();
        let small = font(13.0, true);
        for (box_at, (x0, key, to)) in [(30.0, "Q", (tab + n - 1) % n), (w - 60.0, "E", (tab + 1) % n)].into_iter().enumerate() {
            let fill = if view.hover_tab == Some(box_at) { theme::TEXT } else { theme::LABEL };
            c.round_rect((p(x0), p(tab_top + 6.0), p(x0 + 30.0), p(tab_bottom - 6.0)), p(5.0), fill, fill, 0.9, None);
            let kw = c.text_size(key, small).0;
            c.text_mid(px(x0 + 15.0) - kw / 2, tab_mid, key, small, theme::BG, false);
            hits.tabs.push((to, rect(x0, tab_top, x0 + 30.0, tab_bottom)));
        }
        let (first, last) = (70.0, w - 70.0);
        let each = (last - first) / n as f32;
        let face = font(15.0, true);
        for (i, name) in TABS.iter().map(|t| tr(t)).enumerate() {
            let (x0, x1) = (first + i as f32 * each, first + (i + 1) as f32 * each);
            let tw = c.text_size(name, face).0;
            let centre = px((x0 + x1) / 2.0) - tw / 2;
            if i == tab {
                c.round_rect((p(x0 + 2.0), p(tab_top), p(x1 - 2.0), p(tab_bottom)), p(7.0), theme::PINK, theme::CYAN, 1.0, None);
                if focused {
                    c.round_rect((p(x0 - 1.0), p(tab_top - 3.0), p(x1 + 1.0), p(tab_bottom + 3.0)), p(9.0), theme::TEXT, theme::TEXT, 1.0, Some(p(2.0)));
                }
                c.text_mid(centre, tab_mid, name, face, theme::BG, false);
            } else {
                // Under the mouse: a soft pill inside the dividers, and the name lit.
                let lit = view.hover_tab == Some(2 + i);
                if lit {
                    c.round_rect((p(x0 + 8.0), p(tab_top + 5.0), p(x1 - 8.0), p(tab_bottom - 5.0)), p(6.0), theme::MUTED, theme::MUTED, 0.3, None);
                }
                c.text_mid(centre, tab_mid, name, face, if lit { theme::TEXT } else { theme::LABEL }, false);
                if i + 1 < n && i + 1 != tab {
                    c.shade((p(x1) - hair / 2.0, p(tab_top + 9.0), p(x1) + hair / 2.0, p(tab_bottom - 9.0)), theme::MUTED, theme::MUTED, 0.6, 0.6);
                }
            }
            hits.tabs.push((i, rect(x0, tab_top, x1, tab_bottom)));
        }
    } else {
        c.text_mid(px(36.0), tab_mid, &sentence(&view.help.replace("  ", ". ")), font(15.0, false), theme::MUTED, false);
    }
    c.shade((p(LIST_LEFT), p(124.0), p(w - LIST_LEFT), p(124.0) + hair), theme::PINK, theme::CYAN, 0.8, 0.8);

    // The list.
    let row_face = |picked: bool| font(19.0, picked);
    let mut slot = view.first_slot();
    if let Some(lead) = view.lead {
        c.text_mid(px(LIST_LEFT + 16.0), px(LIST_TOP + ROW_H / 2.0), &sentence(lead), row_face(false), theme::AMBER, false);
    }
    let mut buttons = Vec::new();
    for (i, row) in view.rows.iter().enumerate() {
        match row {
            Row::Setting { var: PAGE, .. } => continue,
            Row::Line { action: true, .. } => {
                buttons.push(i);
                continue;
            }
            _ => {}
        }
        if slot >= ROWS {
            break;
        }
        let picked = view.picked == Some(i);
        let top = LIST_TOP + slot as f32 * ROW_H;
        let mid = px(top + ROW_H / 2.0);
        slot += 1;
        if picked {
            c.shade((p(LIST_LEFT), p(top + 1.0), p(LIST_RIGHT), p(top + ROW_H - 1.0)), theme::PINK, theme::CYAN, 0.5, 0.06);
            c.shade((p(LIST_LEFT), p(top + 1.0), p(LIST_LEFT + 4.0), p(top + ROW_H - 1.0)), theme::PINK, theme::PINK, 1.0, 1.0);
        } else {
            c.shade((p(LIST_LEFT), p(top + ROW_H) - hair, p(LIST_RIGHT), p(top + ROW_H)), theme::BORDER, theme::BORDER, 0.9, 0.9);
        }
        let ink = if picked { theme::TEXT } else { theme::LABEL };
        let face = row_face(picked);
        let label_x = px(LIST_LEFT + 16.0);
        let right = LIST_RIGHT - 16.0;
        let mut back = None;
        // What lies right of the name: where the name must end.
        let value_left = match row {
            Row::Setting { value, colour, toggle: Some(on), .. } => {
                let (x0, x1) = (right - 48.0, right);
                let (t0, t1) = (top + ROW_H / 2.0 - 12.0, top + ROW_H / 2.0 + 12.0);
                if *on {
                    c.round_rect((p(x0), p(t0), p(x1), p(t1)), p(12.0), theme::PINK, theme::CYAN, 1.0, None);
                    c.round_rect((p(x1 - 21.0), p(t0 + 3.0), p(x1 - 3.0), p(t1 - 3.0)), p(9.0), theme::TEXT, theme::TEXT, 1.0, None);
                } else {
                    c.round_rect((p(x0), p(t0), p(x1), p(t1)), p(12.0), theme::MUTED, theme::MUTED, 0.2, None);
                    c.round_rect((p(x0), p(t0), p(x1), p(t1)), p(12.0), theme::MUTED, theme::MUTED, 1.0, Some(p(1.5)));
                    c.round_rect((p(x0 + 4.0), p(t0 + 4.0), p(x0 + 20.0), p(t1 - 4.0)), p(8.0), theme::MUTED, theme::MUTED, 1.0, None);
                }
                let shown = nice(value);
                px(x0 - 14.0) - c.text_mid(px(x0 - 14.0), mid, &shown, face, *colour, true)
            }
            Row::Setting { value, colour, place, .. } => {
                c.text_mid(px(right), mid, ">", face, *colour, true);
                c.text_mid(px(right - 26.0), mid, "<", face, *colour, true);
                back = Some((p(right - 40.0) as u32, p(right - 14.0) as u32));
                let mut end = px(right - 48.0);
                if let Some((at, of)) = place {
                    let count = format!("{at}/{of}");
                    end -= c.text_mid(end, mid, &count, font(13.0, false), if picked { theme::LABEL } else { theme::MUTED }, true) + px(12.0);
                }
                let shown = nice(value);
                let shown = cut(&mut c, &shown, face, px(330.0));
                end - c.text_mid(end, mid, &shown, face, *colour, true)
            }
            Row::Bind { value, .. } => {
                let colour = if value == tr("menu.value.none") { theme::MUTED } else { theme::CYAN };
                let shown = cut(&mut c, &nice(value), face, px(330.0));
                px(right) - c.text_mid(px(right), mid, &shown, face, colour, true)
            }
            Row::Line { .. } => px(right),
        };
        let room = value_left - px(16.0) - label_x;
        match row {
            Row::Setting { label, mark, .. } => {
                let name = if matches!(*mark, "*" | "menu.mark.changed_live") { format!("{} *", nice(label)) } else { nice(label) };
                let name = cut(&mut c, &name, face, room);
                c.text_mid(label_x, mid, &name, face, ink, false);
            }
            Row::Bind { label, .. } => {
                let name = cut(&mut c, &nice(label), face, room);
                c.text_mid(label_x, mid, &name, face, ink, false);
            }
            Row::Line { text, colour, strong, .. } => {
                let shown = cut(&mut c, text, font(19.0, *strong || picked), room);
                c.text_mid(label_x, mid, &shown, font(19.0, *strong || picked), *colour, false);
            }
        }
        hits.rows.push((i, rect(LIST_LEFT, top, LIST_RIGHT, top + ROW_H), back));
    }
    // A scroll bar when not every row fits.
    let (first, total) = view.scroll;
    if total > ROWS {
        let (top, height) = (LIST_TOP, ROWS as f32 * ROW_H);
        c.round_rect((p(LIST_RIGHT + 6.0), p(top), p(LIST_RIGHT + 9.0), p(top + height)), p(1.5), theme::BORDER, theme::BORDER, 1.0, None);
        let part = height * ROWS as f32 / total as f32;
        let at = top + height * first as f32 / total as f32;
        c.round_rect((p(LIST_RIGHT + 5.0), p(at), p(LIST_RIGHT + 10.0), p(at + part)), p(2.5), theme::PINK, theme::CYAN, 1.0, None);
    }

    // The actions, as buttons under the list (a second line if they do not fit in one).
    let face = font(15.0, true);
    let (mut x, mut y) = (LIST_LEFT + 8.0, BUTTONS_TOP);
    for &i in &buttons {
        let Row::Line { text, colour, .. } = &view.rows[i] else { continue };
        let shown = nice(button_name(text));
        let bw = c.text_size(&shown, face).0 as f32 / k + 32.0;
        if x + bw > w - LIST_LEFT && x > LIST_LEFT + 8.0 {
            (x, y) = (LIST_LEFT + 8.0, y + BUTTON_H + 10.0);
        }
        let (x0, x1, y0, y1) = (x, x + bw, y, y + BUTTON_H);
        let mid = px(y + BUTTON_H / 2.0);
        if view.picked == Some(i) {
            c.round_rect((p(x0), p(y0), p(x1), p(y1)), p(BUTTON_H / 2.0), theme::PINK, theme::CYAN, 1.0, None);
            c.text_mid(px(x0 + 16.0), mid, &shown, face, theme::BG, false);
        } else {
            c.round_rect((p(x0), p(y0), p(x1), p(y1)), p(BUTTON_H / 2.0), *colour, *colour, 0.9, Some(p(1.5)));
            c.text_mid(px(x0 + 16.0), mid, &shown, face, *colour, false);
        }
        hits.rows.push((i, rect(x0, y0, x1, y1), None));
        x = x1 + 10.0;
    }

    // Beside the list: what the row picked is and does.
    let picked = view.picked.and_then(|i| view.rows.get(i));
    let (heading, now, live) = match picked {
        Some(Row::Setting { var: PAGE, .. }) => (sentence("menu.look.pages"), None, None),
        Some(Row::Setting { label, value, mark, .. }) => (nice(label), Some(value.clone()), Some(matches!(*mark, "menu.mark.live" | "menu.mark.changed_live"))),
        Some(Row::Bind { label, value }) => (nice(label), Some(value.clone()), None),
        Some(Row::Line { text, .. }) => (sentence(text), None, None),
        None => (nice(view.title), None, None),
    };
    let right = px(w - 36.0);
    let left = px(ABOUT_LEFT);
    let head = font(23.0, true);
    let mut top = px(140.0);
    // The description stops above the buttons.
    let floor = px(BUTTONS_TOP - 8.0);
    let lines = wrapped(&mut c, &heading, head, right - left);
    for n in 0..lines.len() {
        let Some(line) = about_line(&mut c, &lines, n, head, right - left, (top, floor), 0) else {
            top = floor;
            break;
        };
        let lh = c.text_size(&line, head).1;
        c.text_mid(left, top + lh / 2, &line, head, theme::TEXT, false);
        top += lh;
        hits.about_bottom = hits.about_bottom.max(top as u32);
    }
    top += px(8.0);
    c.shade((left as f32, top as f32, right as f32, top as f32 + hair), theme::PINK, theme::CYAN, 0.9, 0.9);
    top += px(14.0);
    let body = font(17.0, false);
    let about = view.about.iter().filter(|l| !l.is_empty()).map(|l| menu_text(l)).collect::<Vec<_>>().join(" ");
    let lines = wrapped(&mut c, &sentence(&about), body, right - left);
    for n in 0..lines.len() {
        let Some(line) = about_line(&mut c, &lines, n, body, right - left, (top, floor), px(2.0)) else {
            top = floor;
            break;
        };
        let lh = c.text_size(&line, body).1;
        c.text_mid(left, top + lh / 2, &line, body, theme::LABEL, false);
        hits.about_bottom = hits.about_bottom.max((top + lh) as u32);
        top += lh + px(2.0);
    }
    top += px(12.0);
    if let Some(live) = live {
        let (said, colour) = if live { (sentence("menu.look.applies_now"), theme::MINT) } else { (sentence("menu.look.applies_next_start"), theme::AMBER) };
        let lh = c.text_size(&said, body).1;
        if top + lh <= floor {
            c.text_mid(left, top + lh / 2, &said, body, colour, false);
            hits.about_bottom = hits.about_bottom.max((top + lh) as u32);
            top += lh + px(4.0);
        }
    }
    if let Some(Row::Setting { detail: Some(detail), .. }) = picked {
        let lines = wrapped(&mut c, &nice(detail), body, right - left);
        for n in 0..lines.len() {
            let Some(line) = about_line(&mut c, &lines, n, body, right - left, (top, floor), px(2.0)) else { break };
            let lh = c.text_size(&line, body).1;
            c.text_mid(left, top + lh / 2, &line, body, theme::CYAN, false);
            hits.about_bottom = hits.about_bottom.max((top + lh) as u32);
            top += lh + px(2.0);
        }
    } else if let Some(now) = now {
        // "Now: X"; no space after a full-width colon ("当前：X").
        let label = sentence("menu.look.now");
        let space = if label.ends_with('\u{ff1a}') { "" } else { " " };
        let said = format!("{label}{space}{}", nice(&now));
        let said = cut(&mut c, &said, body, right - left);
        let lh = c.text_size(&said, body).1;
        if top + lh <= floor {
            c.text_mid(left, top + lh / 2, &said, body, theme::CYAN, false);
            hits.about_bottom = hits.about_bottom.max((top + lh) as u32);
        }
        top += lh + px(10.0);
    }
    // The values the row takes, the one it has marked (a short list, as many as fit).
    if let Some(Row::Setting { var, place: Some((at, of)), detail: None, .. }) = picked
        && !matches!(*var, PAGE | PRESET)
        && (3..=12).contains(of)
        && let Some(item) = ITEMS.iter().find(|i| i.var == *var)
    {
        let values = about_values(item, *at);
        let step = c.text_size("0", body).1 + px(2.0);
        let fit = (((floor - top) / step.max(1)).max(0) as usize).min(values.len());
        let first = values.iter().position(|(_, current)| *current).unwrap_or(0).saturating_sub(fit / 2).min(values.len() - fit);
        for (n, (value, current)) in values[first..first + fit].iter().enumerate() {
            let face = if *current { font(17.0, true) } else { body };
            let lh = c.text_size(value, face).1;
            let line = top + n as i32 * step;
            if *current {
                c.shade((left as f32, line as f32, (left + px(4.0)) as f32, (line + lh) as f32), theme::PINK, theme::PINK, 1.0, 1.0);
            }
            let shown = cut(&mut c, value, face, right - left - px(14.0));
            c.text_mid(left + px(14.0), line + lh / 2, &shown, face, if *current { theme::TEXT } else { theme::LABEL }, false);
            hits.about_bottom = hits.about_bottom.max((line + lh) as u32);
        }
    }

    // The note, and where this build comes from.
    let foot = font(14.0, false);
    c.shade((p(LIST_LEFT), p(652.0), p(w - LIST_LEFT), p(652.0) + hair), theme::BORDER, theme::BORDER, 1.0, 1.0);
    let link = REPO.to_ascii_lowercase();
    let link_w = c.text_mid(px(w - 36.0), px(674.0), &link, foot, theme::MUTED, true);
    // The build, as the F3 panel names it, left of the link: what a report should say.
    let build = format!("darner {}", crate::start_notice::BUILD);
    let link_w = link_w + px(18.0) + c.text_mid(px(w - 36.0) - link_w - px(18.0), px(674.0), &build, foot, theme::LABEL, true);
    let note = sentence(&view.note);
    let note = cut(&mut c, &note, foot, px(w - 72.0) - link_w - px(24.0));
    c.text_mid(px(36.0), px(674.0), &note, foot, theme::AMBER, false);
    Some((c, hits))
}

/// The frame-rate line's picture, shown in the corner while the menu is closed: a small box
/// as wide as its text, in a picture as wide as the menu's buffers. The picture, and the
/// size of the box in it.
fn render_pill(text: &str, layout: &Layout) -> Option<(Canvas, (u32, u32))> {
    let (room, height, _) = layout.pill();
    let lp = layout_scale(layout.pct);
    let mut c = Canvas::new(layout.width, height)?;
    let face = Face::mono(text_px(14, layout.pct), true);
    let pad = s(10, lp);
    let width = (c.text_width(text, face).max(0) as u32 + 2 * pad).min(room);
    let bar = s(2, lp).max(2);
    c.clear(theme::BG);
    c.fill_rect(0, 0, width, height, theme::BORDER);
    let line = border(layout.pct);
    c.fill_rect(line, line, width - line, height - line, theme::BG);
    c.top_gradient_bar(width, bar, theme::PINK, theme::CYAN);
    let text = c.fitted(text, face, (width - 2 * pad) as i32);
    c.text(pad as i32, (bar + s(5, lp)) as i32, text, face, theme::CYAN, shadow(layout.pct));
    Some((c, (width, height)))
}

struct Buffers {
    /// Painted as 8-bit RGBA with alpha for [`super::overlay`], not in `format`.
    blend: bool,
    format: DXGI_FORMAT,
    /// The scale they were made for ([`Layout::new`]), and the box's size at it.
    pct: u32,
    width: u32,
    height: u32,
    pitch: u32,
    uploads: Vec<(ID3D12Resource, *mut u8)>,
    card: ID3D12Resource,
    turn: usize,
    fresh: bool,
    /// The card's buffer was copied into before (in the copy-source state when
    /// solid, or pixel-shader-resource when blended; at first it is in common).
    used: bool,
    /// The size of the picture written last, from the buffers' upper left corner (the whole
    /// box, or the frame-rate line's); none before the first.
    drawn: Option<(u32, u32)>,
}

// SAFETY: free-threaded resources, and memory only written under the presenter's lock.
unsafe impl Send for Buffers {}

impl Buffers {
    fn new(host: &Host, format: DXGI_FORMAT, pct: u32) -> Option<Buffers> {
        let layout = Layout::new(pct);
        Self::new_for(host, format, pct, layout.width, layout.height, false)
    }

    fn new_pill_blend(host: &Host, format: DXGI_FORMAT, pct: u32) -> Option<Buffers> {
        let layout = Layout::new(pct);
        let (_, height, _) = layout.pill();
        Self::new_for(host, format, pct, layout.width, height, true)
    }

    fn new_for(host: &Host, format: DXGI_FORMAT, pct: u32, width: u32, height: u32, blend: bool) -> Option<Buffers> {
        let bytes_each = if blend { 4 } else { bpp(format)? };
        let pitch = (width * bytes_each).next_multiple_of(256);
        let bytes = u64::from(pitch) * u64::from(height);
        let uploads = (0..UPLOADS).map(|_| host.upload_buffer(bytes)).collect::<Option<Vec<_>>>()?;
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut card: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a buffer.
        unsafe {
            host.device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut card)
                .ok()?;
        }
        let card = card?;
        crate::cardledger::made(&host.device, &card, crate::cardledger::Kind::OtherLocal);
        Some(Buffers { blend, format, pct, width, height, pitch, uploads, card, turn: 0, fresh: false, used: false, drawn: None })
    }

    /// Writes the picture `canvas`, as wide as the buffers and no higher, of which `drawn`
    /// is shown.
    fn write(&mut self, canvas: &Canvas, drawn: (u32, u32)) {
        if canvas.width != self.width || canvas.height > self.height {
            return;
        }
        let picture = if self.blend { canvas.pack_see(self.pitch as usize, theme::BG) } else { canvas.pack(self.format, self.pitch as usize) };
        let Some(picture) = picture else { return };
        self.drawn = Some((drawn.0.min(canvas.width), drawn.1.min(canvas.height)));
        self.turn = (self.turn + 1) % UPLOADS;
        // SAFETY: a mapped upload buffer of the picture's size or more, which the card read frames ago.
        unsafe { std::ptr::copy_nonoverlapping(picture.as_ptr(), self.uploads[self.turn].1, picture.len()) };
        self.fresh = true;
    }
}

/// The menu of a presenter.
pub(super) struct Menu {
    /// The values chosen, by item (as at start until changed).
    values: Vec<String>,
    /// The values at start, then at the last save: [`Menu::save`] writes what differs.
    started: Vec<String>,
    /// The values at start, never changed: one the list lacks stays in [`Menu::change`]'s cycle.
    launched: Vec<String>,
    /// The line picked: an item, or an action after them.
    at: usize,
    note: String,
    changed: bool,
    /// What the buffer holds: the frame-rate line, or (none) the menu's lines.
    painted: Option<(u32, u32)>,
    buffers: Option<Buffers>,
    failed: bool,
    /// The picture the failed buffers were for: a change of it tries again.
    failed_at: Option<(DXGI_FORMAT, u32)>,
    /// Dedicated see-through RGBA8 buffers for the frame-rate pill (`DARNER_PANEL_SEE`),
    /// kept separate from the menu's buffers so toggling F1 does not recreate them.
    pill: PillBlend,
    /// The saves in `Saves` that can be imported (read when the menu opens), and the line
    /// picked in their list (`imports.len()`: the line back), shown while `picking`.
    imports: Vec<String>,
    import_at: usize,
    picking: bool,
    /// The key bindings list, while it is shown.
    binds: Option<binds::Binds>,
    /// The swap chain's size, as the last draw had it: the mouse is mapped by it.
    backbuffer: (u32, u32),
    /// Last mapped swap-chain cursor position, so stationary cursor doesn't fight Up/Down.
    last_cursor: Option<(u32, u32)>,
    /// The first line each list ([`List`]) shows, and (`.1`) the page the settings' one is
    /// for: another page starts at its top. A list stays where it was left: hovering a row,
    /// the tabs or a button, or stepping within the box, does not move it; a step past its
    /// edge moves it by that line only, and the wheel moves it ([`Menu::scroll`]). (Each
    /// list used to be centred on the line picked, so a row picked by the mouse slid away
    /// under it.) `Cell`s, as drawing reads them: kept in step there ([`Menu::first_shown`]).
    tops: ([std::cell::Cell<usize>; 4], std::cell::Cell<usize>),
    /// The tab (or Q or E box) under the mouse, by its place in [`Hits::tabs`] ([`View::hover_tab`]).
    hover_tab: Option<usize>,
    /// The preset shown on the PRESETS row but not applied yet: left and right only pick one,
    /// Enter applies it (a stray press must not change resolution and ray tracing).
    preset_pick: Option<String>,
    /// Where the last picture put its parts, for the scale and the view it showed.
    hits: std::cell::RefCell<Option<(u32, View, Hits)>>,
    /// AUTO-DETECT: RUN AGAIN's state.
    auto: AutoRun,
}

#[derive(Default)]
struct PillBlend {
    painted: Option<(u32, u32)>,
    buffers: Option<Buffers>,
    failed: bool,
    failed_at: Option<(DXGI_FORMAT, u32)>,
}

/// AUTO-DETECT: RUN AGAIN's list of changes, and the line that says whether the settings are
/// still auto-detect's.
#[derive(Default)]
struct AutoRun {
    /// The list of changes (with UNDO), while it is shown.
    done: Option<AutoDone>,
    /// [`auto_status`] of the file as the menu last read or wrote it.
    status: String,
}

impl Menu {
    pub(super) fn new() -> Menu {
        // Start the key thread now: F1 must be seen while the menu is closed.
        watch_keys();
        // `DARNER_MENU_OPEN=1`: shown from the start (to look at it in a run nobody presses keys in).
        if std::env::var_os("DARNER_MENU_OPEN").is_some_and(|v| v == "1") {
            crate::SETTINGS_MENU_OPEN.store(true, Ordering::Relaxed);
        }
        let values: Vec<String> = ITEMS
            .iter()
            .map(|i| {
                let v = get(i.var);
                if i.var == LANGUAGE {
                    saved_language().filter(|tag| !tag.is_empty()).map_or_else(
                        || "auto".to_owned(),
                        |tag| {
                            if tag.eq_ignore_ascii_case("system") || tag.eq_ignore_ascii_case("auto") {
                                "auto".to_owned()
                            } else {
                                darner_core::i18n::language_tag(&tag).map_or(tag, str::to_owned)
                            }
                        },
                    )
                } else if i.var == REFLEX {
                    match crate::streamline::ReflexMode::from_env_value(&v) {
                        crate::streamline::ReflexMode::Off => String::new(),
                        crate::streamline::ReflexMode::On => "on".to_owned(),
                        crate::streamline::ReflexMode::Boost => "boost".to_owned(),
                    }
                } else if i.var == "DARNER_VEHICLE_AUTO_CENTER" && v != "1" {
                    String::new()
                } else if i.var == HOME_ROW || i.var == CACHE_ROW {
                    picked_folder(i.var)
                } else if i.var == PAGE && v.is_empty() {
                    // Never saved: every start opens on the first page, shown by its name.
                    "picture".to_owned()
                } else {
                    v
                }
            })
            .collect();
        Menu { started: values.clone(), launched: values.clone(), values, at: 0, note: String::new(), changed: true, painted: None, buffers: None, failed: false, failed_at: None, imports: Vec::new(), import_at: 0, picking: false, binds: None, backbuffer: (0, 0), last_cursor: None, tops: Default::default(), hover_tab: None, preset_pick: None, pill: PillBlend::default(), auto: AutoRun::default(), hits: Default::default() }
    }

    fn open() -> bool {
        crate::SETTINGS_MENU_OPEN.load(Ordering::Relaxed)
    }

    /// The value of the setting `var` as the menu holds it now.
    fn value(&self, var: &str) -> &str {
        ITEMS.iter().position(|i| i.var == var).map_or("", |i| self.values[i].as_str())
    }

    /// Row `row` is left out: the picture row of the console not picked.
    fn hidden(&self, row: usize) -> bool {
        let series_s = self.value(CONSOLE) == "series-s";
        let page = match self.value(PAGE) {
            "" => "picture",
            page => page,
        };
        // The tools (shaders, saves, reset) are on their own page; close and save on every page.
        if let Some(action) = row.checked_sub(ITEMS.len()) {
            return action < CLOSE && page != "tools";
        }
        ITEMS.get(row).is_some_and(|i| {
            (if series_s { i.var == X_RES || i.var == ASPECT } else { i.var == S_RES || i.var == S_OUT })
                || (HW_RT_ROWS.contains(&i.var) && self.value(RT) != "hardware")
                || (i.var != PRESET && i.var != PAGE && page_of(i.var) != page)
        })
    }

    /// The rows shown, settings then actions.
    fn rows(&self) -> Vec<usize> {
        (0..ITEMS.len() + ACTIONS.len()).filter(|r| !self.hidden(*r)).collect()
    }

    /// The settings of the page shown (the list under the tabs), the first of them in the
    /// scroll window, and the rows shown: the PAGE row (the tabs), the settings in the window
    /// and the actions (the buttons). The window stays where it was ([`first_shown`]): it
    /// moves only to show a setting picked, and not for the tabs or a button picked.
    fn main_window(&self) -> (Vec<usize>, usize, Vec<usize>) {
        let rows = self.rows();
        let page = ITEMS.iter().position(|i| i.var == PAGE);
        let list: Vec<usize> = rows.iter().copied().filter(|&r| r < ITEMS.len() && Some(r) != page).collect();
        let tab = self.tab();
        if self.tops.1.replace(tab) != tab {
            self.tops.0[List::Main as usize].set(0);
        }
        let first = match list.iter().position(|&r| r == self.at) {
            Some(at) => self.first_shown(List::Main, at, list.len(), ROWS),
            None => self.first_shown(List::Main, usize::MAX, list.len(), ROWS),
        };
        let shown = page
            .into_iter()
            .chain(list[first..(first + ROWS).min(list.len())].iter().copied())
            .chain(rows.iter().copied().filter(|&r| r >= ITEMS.len()))
            .collect();
        (list, first, shown)
    }

    /// The first line `list` shows, with the line at `at` of its `total` picked (`usize::MAX`:
    /// none of its lines) and `shown` lines on screen: where it was left ([`first_shown`]),
    /// kept for the next frame.
    fn first_shown(&self, list: List, at: usize, total: usize, shown: usize) -> usize {
        let top = &self.tops.0[list as usize];
        let first = if at == usize::MAX { top.get().min(total.saturating_sub(shown)) } else { first_shown(top.get(), at, total, shown) };
        top.set(first);
        first
    }

    /// The list open, the lines it shows at once and how many it has.
    fn list(&self) -> (List, usize, usize) {
        if self.picking {
            (List::Pick, ROWS - usize::from(self.imports.is_empty()), self.imports.len() + 1)
        } else if self.binds.is_some() {
            (List::Binds, ROWS, binds::ROWS.len() + 1)
        } else if let Some(done) = &self.auto.done {
            (List::Auto, ROWS, done.len())
        } else {
            (List::Main, ROWS, self.main_window().0.len())
        }
    }

    /// The open list's line picked, counted among its lines; none with the tabs or a button
    /// picked.
    fn picked_line(&self) -> Option<usize> {
        match self.list().0 {
            List::Pick => Some(self.import_at),
            List::Binds => self.binds.as_ref().map(|b| b.at),
            List::Auto => self.auto.done.as_ref().map(|d| d.at),
            List::Main => self.main_window().0.iter().position(|&r| r == self.at),
        }
    }

    /// Picks the open list's line `line` (as [`Menu::picked_line`] counts them).
    fn pick_line(&mut self, line: usize) {
        match self.list().0 {
            List::Pick => self.import_at = line,
            List::Binds => {
                if let Some(b) = self.binds.as_mut() {
                    b.at = line;
                }
            }
            List::Auto => {
                if let Some(d) = self.auto.done.as_mut() {
                    d.at = line;
                }
            }
            List::Main => {
                if let Some(&row) = self.main_window().0.get(line) {
                    self.at = row;
                }
            }
        }
    }

    /// Picks `row` of the open list (as [`Menu::visible_layout`] gives them); true when the
    /// line picked changed.
    fn pick_row(&mut self, row: usize) -> bool {
        let picked = if self.picking {
            &mut self.import_at
        } else if let Some(b) = self.binds.as_mut() {
            &mut b.at
        } else if let Some(done) = self.auto.done.as_mut() {
            &mut done.at
        } else {
            &mut self.at
        };
        std::mem::replace(picked, row) != row
    }

    /// Visible main-menu rows: the tabs, the settings in the current scroll window, the buttons.
    fn main_visible_rows(&self) -> Vec<usize> {
        self.main_window().2
    }

    /// Turns to the page `step` (+1 / -1) from the one shown, the tabs picked.
    fn turn_page(&mut self, step: isize) {
        let Some(page) = ITEMS.iter().position(|i| i.var == PAGE) else { return };
        self.change(page, step);
        self.at = page;
        self.preset_pick = None;
        self.note.clear();
    }

    /// Shows the page in place `tab` of [`TABS`], the tabs picked.
    fn show_page(&mut self, tab: usize) {
        let Some(page) = ITEMS.iter().position(|i| i.var == PAGE) else { return };
        if let Some((value, _)) = ITEMS[page].values.get(tab) {
            (*value).clone_into(&mut self.values[page]);
        }
        self.at = page;
        self.preset_pick = None;
        self.note.clear();
    }

    /// The page shown, by its place among [`TABS`].
    fn tab(&self) -> usize {
        ITEMS.iter().position(|i| i.var == PAGE).and_then(|page| index_of(&ITEMS[page], &self.values[page])).unwrap_or(0)
    }

    /// The slot of the first save's row and the save-list rows shown (`picking` mode): while
    /// there are no saves, the first slot says so ([`PICK_NONE`]).
    fn pick_visible_layout(&self) -> (usize, Vec<usize>) {
        let first_slot = usize::from(self.imports.is_empty());
        let rows = ROWS - first_slot;
        let total = self.imports.len() + 1;
        let first = self.first_shown(List::Pick, self.import_at, total, rows);
        (first_slot, (first..(first + rows).min(total)).collect())
    }

    /// Visible rows of AUTO-DETECT's list of changes in the current scroll window.
    fn auto_visible_rows(&self, ask: &AutoDone) -> Vec<usize> {
        let total = ask.len();
        let first = self.first_shown(List::Auto, ask.at, total, ROWS);
        (first..(first + ROWS).min(total)).collect()
    }

    /// Visible key-binding rows in the current scroll window.
    fn bind_visible_rows(&self, b: &binds::Binds) -> Vec<usize> {
        let total = binds::ROWS.len() + 1;
        let first = self.first_shown(List::Binds, b.at, total, ROWS);
        (first..(first + ROWS).min(total)).collect()
    }

    /// The slot of the first row and the rows shown, for whichever list is open. The picture
    /// is drawn from it ([`Menu::view`]) and the mouse is mapped by it ([`Menu::hit_test`]).
    fn visible_layout(&self) -> (usize, Vec<usize>) {
        if self.picking {
            self.pick_visible_layout()
        } else if let Some(b) = &self.binds {
            (0, self.bind_visible_rows(b))
        } else if let Some(ask) = &self.auto.done {
            (0, self.auto_visible_rows(ask))
        } else {
            (0, self.main_visible_rows())
        }
    }

    /// The row shown `step` (+1 / -1) from the one picked, round the ends.
    fn step(&self, step: isize) -> usize {
        // In the order they are drawn: the PAGE row (the tabs) above the list.
        let mut rows = self.rows();
        if let Some(at) = rows.iter().position(|&r| ITEMS.get(r).is_some_and(|i| i.var == PAGE)) {
            let page = rows.remove(at);
            rows.insert(0, page);
        }
        let n = rows.len() as isize;
        match rows.iter().position(|r| *r == self.at) {
            Some(p) => rows[(p as isize + step).rem_euclid(n) as usize],
            None => rows.iter().copied().find(|r| *r > self.at).unwrap_or(rows[0]),
        }
    }

    /// What the box shows now ([`View`]).
    fn view(&self) -> View {
        self.view_with(std::env::var_os("DARNER_STREAMLINE_DIR").is_some(), crate::hwrt::active_mode)
    }

    #[cfg(test)]
    fn lines(&self) -> Vec<String> {
        self.view().lines()
    }

    #[cfg(test)]
    fn lines_with_streamline(&self, streamline_configured: bool) -> Vec<String> {
        self.view_with(streamline_configured, crate::hwrt::active_mode).lines()
    }

    fn view_with(&self, streamline_configured: bool, ray_mode: impl Fn() -> crate::hwrt::Mode) -> View {
        if self.picking {
            return self.pick_view();
        }
        if let Some(b) = &self.binds {
            return self.bind_view(b);
        }
        if let Some(ask) = &self.auto.done {
            return self.auto_view(ask);
        }
        let (list, first, visible) = self.main_window();
        let pad_help = "menu.navigation.change_with_pad";
        let (hint, help) = match crate::settings_pad_mode() {
            crate::SettingsPadMode::StickShortcut => ("menu.navigation.close_with_sticks", pad_help),
            crate::SettingsPadMode::MenuOnly => ("menu.navigation.close_with_pad", pad_help),
            crate::SettingsPadMode::Off => ("menu.navigation.close_with_keyboard", "menu.navigation.change_with_keyboard"),
        };
        let picked = visible.iter().position(|row| *row == self.at);
        let rows = visible
            .iter()
            .map(|&row| {
                if let Some(item) = ITEMS.get(row) {
                    let value = &self.values[row];
                    let pick = self.preset_pick.as_ref().filter(|_| item.var == PRESET);
                    let (label, _) = setting_value(item, value);
                    let (mut shown, mut detail) = match pick {
                        Some(pick) => (darner_core::i18n::format("menu.preset.press_enter", &[&shown_value(item, pick)]), None),
                        None if item.var == S_RES => large_series_s_resolution(
                            value, self.value(S_OUT), self.value(DLSS),
                            self.value("DARNER_MENU_FG_TYPE") == "fsr4", streamline_configured,
                        )
                        .unwrap_or_else(|| (shown_value(item, value), None)),
                        None => (shown_value(item, value), None),
                    };
                    if item.var == RT {
                        // Keep the editable choice for the next start. The launcher can
                        // promote SOFTWARE to DXR, and a pending edit can differ as well.
                        let running = ray_mode().label();
                        if !value.eq_ignore_ascii_case(running) {
                            shown = format!("{shown} (NOW: {running})");
                        }
                        if value == "hardware" && crate::hwrt::card_supported() == Some(false) {
                            detail = Some(tr("menu.option.ray_tracing.no_dxr").to_owned());
                        }
                    }
                    let mark = if item.var == PAGE {
                        ""
                    } else if *value != self.started[row] { if live(item) { "menu.mark.changed_live" } else { "*" } } else if live(item) { "menu.mark.live" } else { "" };
                    let listed = item.values();
                    let place = index_of(item, value).map(|at| (at + 1, listed.len())).filter(|(_, of)| *of > 1);
                    // An on/off setting is a switch: two values, one of them ON or SHOWN.
                    let on_off = listed.len() == 2 && listed.iter().all(|(_, s)| ON_OFF.contains(s));
                    let toggle = (on_off && pick.is_none()).then_some(matches!(label, "menu.value.on" | "menu.value.shown"));
                    Row::Setting { label: item.label, colour: value_colour(item.var, label), value: shown, detail, mark, var: item.var, toggle, place }
                } else {
                    let action = row - ITEMS.len();
                    Row::Line { text: menu_text(ACTIONS[action]).to_owned(), colour: action_colour(action, row == self.at), strong: true, action: true }
                }
            })
            .collect();
        let (about, about_colour) = self.about(streamline_configured);
        let note = if !self.note.is_empty() {
            self.note.clone()
        } else if self.at == ITEMS.len() + AUTO && !self.auto.status.is_empty() {
            // Read only: whether the settings are still as auto-detect set them.
            self.auto.status.clone()
        } else {
            "menu.notice.changes_apply_next_start".to_owned()
        };
        let tabs = Some((self.tab(), ITEMS.get(self.at).is_some_and(|i| i.var == PAGE)));
        View { title: TITLE, hint, help, lead: None, rows, picked, about, about_colour, note, tabs, hover_tab: self.hover_tab, scroll: (first, list.len()) }
    }

    /// The list AUTO-DETECT: RUN AGAIN shows after it saved ([`AutoDone`]).
    fn auto_view(&self, done: &AutoDone) -> View {
        let visible = self.auto_visible_rows(done);
        let picked = visible.iter().position(|row| *row == done.at);
        let rows = visible
            .iter()
            .map(|&row| {
                let (text, colour) = done.line(row);
                Row::Line { text, colour, strong: row == AutoDone::UNDO || row == done.back(), action: false }
            })
            .collect();
        let note = if self.note.is_empty() { self.auto.status.clone() } else { self.note.clone() };
        let (hint, help) = if crate::settings_pad_mode() != crate::SettingsPadMode::Off { (AUTO_HINT_PAD, AUTO_HELP_PAD) } else { (BINDS_HINT, AUTO_HELP) };
        let scroll = (visible.first().copied().unwrap_or(0), done.len());
        View { title: AUTO_TITLE, hint, help, lead: None, rows, picked, about: ABOUT_AUTO_DONE, about_colour: theme::CYAN, note, tabs: None, hover_tab: None, scroll }
    }

    /// What the row picked does, in the three lines under the list, and the colour it is
    /// said in: a warning's for what costs something, an accent's for what saves or shares.
    fn about(&self, streamline_configured: bool) -> ([&'static str; 3], Rgb) {
        if self.at == ITEMS.len() + AUTO {
            (ABOUT_AUTO, theme::CYAN)
        } else if self.at == ITEMS.len() + PRELOAD {
            (ABOUT_PRELOAD, theme::CYAN)
        } else if self.at == ITEMS.len() + CLEAR {
            (ABOUT_CLEAR, theme::AMBER)
        } else if self.at == ITEMS.len() + EXPORT {
            (ABOUT_EXPORT, theme::CYAN)
        } else if self.at == ITEMS.len() + IMPORT {
            (ABOUT_IMPORT, theme::CYAN)
        } else if self.at == ITEMS.len() + LOGS {
            (ABOUT_LOGS, theme::CYAN)
        } else if ITEMS.get(self.at).is_some_and(|i| i.var == MFG) {
            (ABOUT_MFG, theme::AMBER)
        } else if ITEMS.get(self.at).is_some_and(|i| i.var == S_RES) {
            (ABOUT_S_RES, theme::CYAN)
        } else if ITEMS.get(self.at).is_some_and(|i| i.var == FORCE_MFG) {
            (ABOUT_FORCE_MFG, theme::AMBER)
        } else if ITEMS.get(self.at).is_some_and(|i| i.var == "DARNER_SHADOW_LIFT") {
            (ABOUT_SHADOW_LIFT, theme::CYAN)
        } else if ITEMS.get(self.at).is_some_and(|i| i.var == "DARNER_HDR")
            && let Some(about) = about_hdr(super::hdr::display_hdr())
        {
            about
        } else if ITEMS.get(self.at).is_some_and(|i| i.var == DLSS)
            && !matches!(self.values[self.at].as_str(), "" | "off")
            && !streamline_configured
        {
            (ABOUT_NO_DLSS, theme::AMBER)
        } else if ITEMS.get(self.at).is_some_and(|i| i.var == FRAMEGEN && !live(i))
            && !matches!(self.values[self.at].as_str(), "" | "0")
        {
            (ABOUT_FRAMEGEN_RESTART, theme::AMBER)
        } else if ITEMS.get(self.at).is_some_and(|i| i.var == REFLEX)
            && !matches!(self.values[self.at].as_str(), "" | "off")
            && !streamline_configured
        {
            (ABOUT_NO_DLSS, theme::AMBER)
        } else if ITEMS.get(self.at).is_some_and(|i| i.var == REFLEX && !live(i))
            && !matches!(self.values[self.at].as_str(), "" | "off")
        {
            (ABOUT_REFLEX_RESTART, theme::AMBER)
        } else if self.at == ITEMS.len() + SAVE_RESTART {
            (ABOUT_SAVE_RESTART, theme::PINK)
        } else if self.at == ITEMS.len() + SAVE_NEXT {
            (ABOUT_SAVE_NEXT, theme::CYAN)
        } else if self.at == ITEMS.len() + SAVE_QUIT {
            (ABOUT_SAVE_QUIT, theme::PINK)
        } else if self.at == ITEMS.len() + RESET {
            (ABOUT_RESET, theme::AMBER)
        } else if self.at == ITEMS.len() + CLOSE {
            (ABOUT_CLOSE, theme::MUTED)
        } else {
            (ITEMS.get(self.at).map_or([""; 3], |i| about_item(i.var)), theme::CYAN)
        }
    }

    /// The list KEY BINDINGS opens.
    fn bind_view(&self, b: &binds::Binds) -> View {
        let visible = self.bind_visible_rows(b);
        let picked = visible.iter().position(|row| *row == b.at);
        let rows = visible
            .iter()
            .map(|&row| match binds::ROWS.get(row) {
                Some((name, label)) => {
                    let value = b.value(name);
                    Row::Bind { label, value: if value.is_empty() { tr("menu.value.none").to_owned() } else { value } }
                }
                None => Row::Line { text: tr(BINDS_BACK).to_owned(), colour: theme::PINK, strong: true, action: false },
            })
            .collect();
        let note = if self.note.is_empty() { "menu.notice.changes_apply_next_start".to_owned() } else { self.note.clone() };
        let scroll = (visible.first().copied().unwrap_or(0), binds::ROWS.len() + 1);
        View { title: BINDS_TITLE, hint: BINDS_HINT, help: BINDS_HELP, lead: None, rows, picked, about: ABOUT_BINDS, about_colour: theme::CYAN, note, tabs: None, hover_tab: None, scroll }
    }

    /// While a binding waits for its key: the key or button pressed is written.
    fn hear_binding(&mut self) {
        let Some(b) = self.binds.as_mut() else { return };
        let vk = match b.heard() {
            binds::Heard::Key(vk) => vk,
            binds::Heard::Lost => {
                self.note = BINDS_LOST.to_owned();
                self.changed = true;
                return;
            }
            binds::Heard::Nothing => return,
        };
        let (name, label) = binds::ROWS[b.at];
        let key = binds::name(vk);
        self.note = if b.set(name, &key) { darner_core::i18n::format("menu.bindings.saved_key", &[&tr(label), &key.to_ascii_uppercase()]) } else { "menu.bindings.save_failed".to_owned() };
        self.changed = true;
    }

    /// The list IMPORT SAVE opens.
    fn pick_view(&self) -> View {
        let (hint, help) = if crate::settings_pad_mode() != crate::SettingsPadMode::Off {
            ("menu.import.back_with_pad", "menu.import.help_with_pad")
        } else {
            (PICK_HINT, PICK_HELP)
        };
        let (_, visible) = self.pick_visible_layout();
        let picked = visible.iter().position(|row| *row == self.import_at);
        let rows = visible
            .iter()
            .map(|&row| match self.imports.get(row) {
                Some(name) => {
                    let picked = row == self.import_at;
                    Row::Line { text: shown_name(name), colour: if picked { theme::CYAN } else { theme::TEXT }, strong: picked, action: false }
                }
                None => Row::Line { text: tr(PICK_BACK).to_owned(), colour: theme::PINK, strong: true, action: false },
            })
            .collect();
        let scroll = (visible.first().copied().unwrap_or(0), self.imports.len() + 1);
        let note = if self.note.is_empty() { darner_core::i18n::format("menu.import.count", &[&self.imports.len()]) } else { self.note.clone() };
        View {
            title: PICK_TITLE,
            hint,
            help,
            lead: self.imports.is_empty().then_some(PICK_NONE),
            rows,
            picked,
            about: ABOUT_PICK,
            about_colour: theme::CYAN,
            note,
            tabs: None,
            hover_tab: None,
            scroll,
        }
    }

    /// Changes item `i` by `step` (+1 / -1) through its values, and the one it started with if
    /// the list lacks it (set by hand, as `DARNER_AMBIENT=1.5`): after the last one.
    fn change(&mut self, i: usize, step: isize) {
        let item = &ITEMS[i];
        if item.var == PRESET {
            self.pick_preset(i, step);
            return;
        }
        let listed = item.values();
        let own = self.launched.get(i).filter(|v| index_of(item, v).is_none());
        let n = (listed.len() + usize::from(own.is_some())) as isize;
        let now = index_of(item, &self.values[i])
            .or_else(|| (own == Some(&self.values[i])).then_some(listed.len()))
            .map_or(-1, |x| x as isize);
        let mut next = if now < 0 { if step > 0 { 0 } else { n - 1 } } else { (now + step).rem_euclid(n) };
        // No DLAA on Series S (`S_MODES`): the DLSS line goes past it.
        if item.var == DLSS && listed.get(next as usize).is_some_and(|(v, _)| *v == "dlaa") && self.value(CONSOLE) == "series-s" {
            next = (next + step.signum()).rem_euclid(n);
        }
        // No HARDWARE ray tracing on a card without DXR 1.1: the line goes past it.
        if item.var == RT && listed.get(next as usize).is_some_and(|(v, _)| *v == "hardware") && crate::hwrt::card_supported() == Some(false) {
            next = (next + step.signum()).rem_euclid(n);
        }
        // Past the list: `own`, the only value there.
        self.values[i] = listed.get(next as usize).map_or_else(|| own.cloned().unwrap_or_default(), |(v, _)| (*v).to_owned());
        if live(item) {
            self.apply_live(i);
        }
        self.note.clear();
        if item.var == FRAMEGEN && !live(item) && !matches!(self.values[i].as_str(), "" | "0") {
            "menu.notice.frame_generation_restart_required".clone_into(&mut self.note);
        }
        if item.var == REFLEX && !live(item) && !matches!(self.values[i].as_str(), "" | "off") {
            "menu.notice.reflex_restart_required".clone_into(&mut self.note);
        }
        if item.var == S_OUT && self.values[i] == "4k" {
            S_OUT_4K_NOTE.clone_into(&mut self.note);
        }
        self.match_series_s(item.var);
        if PRESET_ROWS.contains(&item.var)
            && let Some(p) = ITEMS.iter().position(|i| i.var == PRESET)
        {
            "custom".clone_into(&mut self.values[p]);
            self.preset_pick = None;
        }
    }

    /// Left and right on PRESETS only pick the preset shown; nothing is set until Enter
    /// ([`Menu::apply_picked_preset`]). The row stops at its ends: one press left from CUSTOM
    /// was MAX (4K, hardware ray tracing), applied at once, and a start with it stopped
    /// before the menu could be opened (2026-12-01).
    fn pick_preset(&mut self, i: usize, step: isize) {
        let listed = ITEMS[i].values();
        let shown = self.preset_pick.as_deref().unwrap_or(&self.values[i]);
        let now = listed.iter().position(|(v, _)| *v == shown).unwrap_or(0) as isize;
        let Some((next, _)) = usize::try_from(now + step).ok().and_then(|n| listed.get(n)) else {
            return;
        };
        self.preset_pick = (*next != self.values[i]).then(|| (*next).to_owned());
        self.note.clear();
        if self.preset_pick.is_some() {
            PRESET_ASK.clone_into(&mut self.note);
        }
    }

    /// Enter on PRESETS: the preset picked becomes the row's value and sets its rows. Whether
    /// there was one to apply.
    fn apply_picked_preset(&mut self) -> bool {
        let (Some(pick), Some(p)) = (self.preset_pick.take(), ITEMS.iter().position(|i| i.var == PRESET)) else {
            return false;
        };
        self.values[p] = pick;
        self.apply_preset();
        true
    }

    /// The preset picked sets its rows (`PRESETS`); CUSTOM leaves them as they are.
    fn apply_preset(&mut self) {
        let Some(rows) = PRESETS.iter().find(|(name, _)| *name == self.value(PRESET)).map(|(_, rows)| *rows) else {
            return;
        };
        for (var, value) in rows {
            if let Some(i) = ITEMS.iter().position(|i| i.var == *var) {
                // A preset that asks for hardware ray tracing takes the software path on
                // a card without DXR 1.1 (the hardware choice is not offered there).
                let value = if *var == RT && *value == "hardware" && crate::hwrt::card_supported() == Some(false) { &"software" } else { value };
                (*value).clone_into(&mut self.values[i]);
            }
        }
    }

    /// On Series S the scene's size and DLSS's mode are one choice: a change of either
    /// (`changed`) sets the other. DLSS off is the game's 720, and 720 picked leaves it off.
    fn match_series_s(&mut self, changed: &str) {
        let (Some(dlss), Some(res)) = (ITEMS.iter().position(|i| i.var == DLSS), ITEMS.iter().position(|i| i.var == S_RES)) else {
            return;
        };
        if self.value(CONSOLE) != "series-s" {
            return;
        }
        // DLAA, picked on Series X before the console changed: the game's 720 at quality.
        if self.values[dlss] == "dlaa" {
            "quality".clone_into(&mut self.values[dlss]);
            "720".clone_into(&mut self.values[res]);
            return;
        }
        let off = matches!(self.values[dlss].as_str(), "" | "off");
        if changed == DLSS {
            let size = S_MODES.iter().find(|(_, m)| *m == self.values[dlss]).map_or("720", |(s, _)| *s);
            size.clone_into(&mut self.values[res]);
        } else if changed == S_RES
            && !(off && self.values[res] == "720")
            && let Some((_, mode)) = S_MODES.iter().find(|(s, _)| *s == self.values[res])
        {
            (*mode).clone_into(&mut self.values[dlss]);
        }
    }

    /// A setting the build reads at each use: changed in this run's environment at once.
    fn apply_live(&self, i: usize) {
        let (var, value) = (ITEMS[i].var, &self.values[i]);
        // SAFETY: the variables changed here are read by this build with
        // std::env::var at each use; Windows' environment block is locked by
        // the process heap's routines, and std holds its own lock.
        unsafe {
            if value.is_empty() {
                std::env::remove_var(var);
            } else {
                std::env::set_var(var, value);
            }
        }
        match var {
            // Off (0) or the frames shown for each one rendered, from the next present on.
            "DARNER_MENU_FRAMEGEN" => crate::streamline::set_framegen(value.parse().unwrap_or(0)),
            REFLEX => crate::streamline::set_reflex_mode(value),
            "DARNER_FPS_LINE" => fps_line_on().store(value != "0", Ordering::Relaxed),
            HUD_SIDE => {
                hud_right().store(hud_side_right(value), Ordering::Relaxed);
                hud_bottom().store(hud_side_bottom(value), Ordering::Relaxed);
            }
            "DARNER_PANEL" => super::panel::shown().store(value == "1", Ordering::Relaxed),
            "DARNER_ADVISOR" => super::panel::advisor_shown().store(value == "1", Ordering::Relaxed),
            "DARNER_KEY_STICK_MENU" => crate::set_key_stick_menu(value),
            SHARPEN => crate::sharpen::set(value),
            SHARPENER => crate::sharpen::set_sharpener(value),
            MIP_BIAS => crate::mip_bias::set(value),
            _ => {}
        }
    }

    /// Writes the changed values over those in the settings file.
    fn save(&mut self) -> bool {
        let Some(path) = settings_file() else {
            self.note = "menu.notice.settings_folder_unknown".to_owned();
            return false;
        };
        self.save_to(&path)
    }

    fn write_settings(&self, path: &Path) -> io::Result<()> {
        let target = followed(path)?;
        let path = target.as_path();
        let previous = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error),
        };
        let changed: Vec<(&str, &str)> = ITEMS
            .iter()
            .enumerate()
            .filter(|(i, item)| self.values[*i] != self.started[*i] && saved_row(item.var))
            .map(|(i, item)| (item.var, self.values[i].as_str()))
            .collect();
        let text = merged_settings(&previous, &changed);
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        write_whole(path, text.as_bytes())
    }

    fn save_to(&mut self, path: &Path) -> bool {
        let folders: Vec<(&str, String)> = ITEMS
            .iter()
            .enumerate()
            .filter(|(i, item)| (item.var == HOME_ROW || item.var == CACHE_ROW) && self.values[*i] != self.started[*i])
            .map(|(i, item)| (item.var, self.values[i].clone()))
            .collect();
        if !folders.is_empty() {
            if let Err(e) = save_folders(&folders) {
                tracing::warn!(error = %e, "settings menu: folders not saved");
                self.note = "menu.notice.folder_save_failed".to_owned();
                return false;
            }
            tracing::info!(?folders, "settings menu: folders picked; the next start moves them");
        }
        match self.write_settings(path) {
            Ok(()) => {
                tracing::info!(path = %path.display(), "settings menu: saved");
                self.started = self.values.clone();
                self.refresh_auto_status(path);
                self.note = if std::env::var_os("DARNER_MENU_FILE").is_some() {
                    "menu.notice.saved_for_next_start"
                } else {
                    // Started some other way (a script, another launcher): the file `darner play`
                    // reads at every start, which this start did not.
                    "menu.notice.saved_for_darner_start"
                }
                .to_owned();
                true
            }
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "settings menu: not saved");
                self.note = "menu.notice.settings_save_failed".to_owned();
                false
            }
        }
    }

    /// Starts the launcher again in a new console, a few seconds on, and ends this run.
    /// `then` says what that start does before the game ([`Then::switch`]).
    fn restart(&mut self, then: Then) {
        self.restart_as(then, false);
    }

    /// [`Menu::restart`]; `own_command`: without the launcher's line (a start of darner.exe by
    /// hand), with the command this process was started with (a save import, which must not
    /// leave the game running; the settings' restarts keep asking for the launcher).
    fn restart_as(&mut self, then: Then, own_command: bool) {
        let quoted = |s: &std::ffi::OsStr| format!("'{}'", s.to_string_lossy().replace('\'', "''"));
        let (play, args) = match std::env::var_os("DARNER_MENU_PLAY") {
            // By its variable, not its text: PowerShell also reads typographic quotes as quotes,
            // and a launcher's path with one broke the quoted command (#563).
            Some(_) => ("$env:DARNER_MENU_PLAY".to_owned(), get("DARNER_MENU_ARGS")),
            None => {
                let Some(exe) = std::env::current_exe().ok().filter(|_| own_command) else {
                    self.note = "menu.notice.restart_manually".to_owned();
                    return;
                };
                let args: Vec<String> = std::env::args_os().skip(1).map(|a| quoted(&a)).collect();
                (quoted(exe.as_os_str()), args.join(" "))
            }
        };
        let cwd = std::env::var_os("DARNER_MENU_CWD").filter(|p| !p.is_empty());
        // What that start does first is asked by a variable both launchers read (darner.exe's
        // preload is `--preload`, the script's `-Preload`: the script's flag given to darner.exe
        // was refused, and the window closed before it could be read, 2026-11-27). A launcher that
        // fails keeps its window until Enter.
        let prompt = tr("menu.restart.failure_prompt").replace('\'', "''");
        let command = format!(
            "Start-Sleep 3; {}& {play} {args}; if ($LASTEXITCODE) {{ Read-Host '{prompt}' }}",
            then.switch()
        );
        let shell = format!(
            "powershell.exe -NoProfile -ExecutionPolicy Bypass -Command \"{}\"",
            command.replace('"', "\\\"")
        );
        match new_console(&shell, cwd.as_deref()) {
            Ok(()) => {
                tracing::info!(command, ?then, "settings menu: restarting");
                // The pipelines made since the last save would go with the process.
                crate::pipeline::save_library_now();
                crate::bench::flush_frame_csv_on_exit();
                // Ended at once: std::process::exit runs the DLLs' unloading, which with
                // Streamline loaded did not come back (a windowless leftover process).
                // SAFETY: this process, with nothing of its own left to save.
                unsafe {
                    use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
                    TerminateProcess(GetCurrentProcess(), 0);
                }
                std::process::exit(0);
            }
            Err(e) => {
                tracing::warn!(error = %e, "settings menu: restart failed");
                self.note = "menu.notice.restart_failed".to_owned();
            }
        }
    }

    /// The warm-up start ([`warmup_seconds`]): once the game has drawn whole
    /// scenes for that long, this exe is marked as warmed up
    /// (`DARNER_WARMUP_MARK`) and the game starts again. The time counts
    /// from the first frame of [`SCENE_DRAWS`] draws or more, not from the
    /// start: a player who waited on the title screen ("press A", about ten
    /// draws a frame) was restarted after 20 seconds and still had the 14 fps
    /// first run after it (2026-11-27).
    fn warmup(&mut self) {
        static BEGAN: OnceLock<std::time::Instant> = OnceLock::new();
        static DONE: AtomicBool = AtomicBool::new(false);
        static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let Some(seconds) = warmup_seconds() else { return };
        if DONE.load(Ordering::Relaxed) {
            return;
        }
        let ever = crate::list::draws_ever();
        let this_frame = ever.saturating_sub(LAST.swap(ever, Ordering::Relaxed));
        if BEGAN.get().is_none() && this_frame < SCENE_DRAWS {
            return;
        }
        if BEGAN.get_or_init(std::time::Instant::now).elapsed() < Duration::from_secs(seconds) {
            return;
        }
        DONE.store(true, Ordering::Relaxed);
        let mark = std::path::PathBuf::from(get("DARNER_WARMUP_MARK"));
        let marked = mark.as_os_str().is_empty() || mark_written(&mark);
        if marked {
            tracing::info!(seconds, mark = %mark.display(), "first start of this darner.exe: warmed up; the game starts again");
            self.restart(Then::Play);
        } else {
            // The launcher arms a warm-up whenever no mark exists: one the
            // host could not write would have the game come back here for
            // ever, so this start goes on at its slow pace instead.
            tracing::warn!(mark = %mark.display(), "first start: the warmed mark could not be written; the game goes on, no restart");
            self.note = "menu.notice.warmup_mark_failed".to_owned();
        }
    }

    /// Reads which saves `Saves` holds, keeping the one picked if it is still there.
    fn read_imports(&mut self) {
        let picked = self.imports.get(self.import_at).cloned();
        self.imports = crate::save_share::share().map(|s| crate::save_share::exports(&s)).unwrap_or_default();
        self.import_at = picked.and_then(|p| self.imports.iter().position(|n| *n == p)).unwrap_or(0);
    }

    /// Zips the logs for a bug report into `reports` in the home folder and shows the zip in
    /// File Explorer, on a thread of its own: level-9 deflate of a long play log takes a while,
    /// and the game keeps drawing meanwhile. The outcome goes to the log.
    fn zip_logs(&mut self) {
        let Some(home) = crate::log_zip::home() else {
            self.note = "NO HOME FOLDER FOR THE LOGS IN THIS START".to_owned();
            return;
        };
        let titles: Vec<_> = crate::save_share::data().into_iter().collect();
        let current = crate::log_zip::current_log();
        let zipping = std::thread::Builder::new().name("darner-log-zip".to_owned()).spawn(move || {
            // In the game a log is tailed at a lower cap than the command's: the zip is built
            // in the game's own memory.
            let outcome = crate::log_zip::make_capped(&home, &titles, current.as_deref(), crate::log_zip::MOST_IN_GAME, crate::log_zip::TAIL);
            match &outcome {
                Ok((zip, names)) => {
                    if names.is_empty() {
                        tracing::warn!(zip = %zip.display(), "settings menu: the logs zip holds no log file");
                    }
                    tracing::info!(zip = %zip.display(), files = ?names, "settings menu: logs zipped for a report");
                }
                Err(e) => tracing::warn!(error = %e, home = %home.display(), "settings menu: logs not zipped"),
            }
            let (note, show) = zip_note(&outcome);
            if let (true, Ok((zip, _))) = (show, &outcome) {
                crate::log_zip::show(zip);
            }
            *ZIP_DONE.lock().unwrap_or_else(|e| e.into_inner()) = Some(note);
        });
        self.note = match zipping {
            Ok(_) => ZIPPING_LOGS,
            Err(_) => "THE LOGS COULD NOT BE ZIPPED",
        }
        .to_owned();
    }

    /// Writes the game's save into a new zip in `Saves`.
    fn export_save(&mut self) {
        let (Some(data), Some(share)) = (crate::save_share::data(), crate::save_share::share()) else {
            self.note = "menu.notice.save_folders_unknown".to_owned();
            return;
        };
        let name = format!("save {}", crate::save_share::stamp());
        match crate::save_share::export(&data, &share, &name) {
            Ok(to) => {
                tracing::info!(to = %to.display(), "settings menu: save exported");
                self.note = darner_core::i18n::format("menu.export.success", &[&shown_name(&name)]);
                self.read_imports();
            }
            Err(e) => {
                tracing::warn!(error = %e, share = %share.display(), "settings menu: save not exported");
                self.note = if e.kind() == std::io::ErrorKind::NotFound {
                    "menu.export.no_save"
                } else {
                    "menu.export.failed"
                }
                .to_owned();
            }
        }
    }

    /// Stages the save picked to be put in place at the next start, and starts the game again.
    fn import_save(&mut self) {
        let (Some(data), Some(share)) = (crate::save_share::data(), crate::save_share::share()) else {
            self.note = "menu.notice.save_folders_unknown".to_owned();
            return;
        };
        let Some(name) = self.imports.get(self.import_at).cloned() else {
            self.note = "menu.import.missing".to_owned();
            return;
        };
        if let Err(e) = crate::save_share::stage(&data, &share, &name) {
            tracing::warn!(error = %e, name, "settings menu: save import not staged");
            self.note = if e.kind() == std::io::ErrorKind::NotFound {
                "menu.import.zip_has_no_save"
            } else {
                "menu.import.invalid_zip"
            }
            .to_owned();
            return;
        }
        tracing::info!(name, "settings menu: save import staged; put in place at the next start");
        // At once, before an autosave of this run (the staged save replaces the live one at
        // the start, so the import itself is safe either way). Back here only if it failed.
        self.note.clear();
        self.restart_as(Then::Play, true);
        if !self.note.is_empty() {
            self.note = "menu.import.restart_failed".to_owned();
        }
    }

    /// Removes the settings file: the launcher's own settings at the next start.
    fn reset(&mut self) {
        if let Some(path) = settings_file() {
            self.reset_at(&path);
        } else {
            self.note = "menu.notice.settings_folder_unknown".to_owned();
        }
    }

    fn reset_at(&mut self, path: &Path) {
        if let Err(error) = std::fs::remove_file(path)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(path = %path.display(), %error, "settings menu: reset failed");
            self.note = "menu.notice.reset_failed".to_owned();
            return;
        }
        // A restart inherits this run's worker count, so reset must save Auto over it.
        if let Some(i) = ITEMS.iter().position(|item| item.var == PRELOAD_JOBS) {
            self.values[i] = "0".to_owned();
            self.started[i].clear();
        }
        self.note = "menu.notice.reset".to_owned();
    }

    /// AUTO-DETECT: RUN AGAIN: looks at the PC (`crate::rig::detect_in_game`: DXGI, the
    /// registry and a display query, all local and quick; no D3D12 device, no Vulkan) and saves
    /// its picks.
    fn run_auto(&mut self) {
        let Some(path) = settings_file() else {
            self.note = "NO FOLDER FOR THE SETTINGS FILE".to_owned();
            return;
        };
        let rec = crate::rig::recommend(&crate::rig::detect_in_game());
        self.run_auto_at(&path, &rec);
    }

    /// Saves `rec`'s picks for every row into the file at `path` ([`crate::rig::Fill::All`],
    /// with the mark, as the launcher's run-again does), sets them in the menu (the live ones
    /// at once), and shows what changed with UNDO ([`AutoDone`]).
    fn run_auto_at(&mut self, path: &Path, rec: &crate::rig::Recommendation) {
        let (values, started) = (self.values.clone(), self.started.clone());
        let done = match crate::rig::apply(path, rec, crate::rig::Fill::All, &[]) {
            Ok(done) => done,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "settings menu: auto-detect not saved");
                self.note = "COULD NOT SAVE THE SETTINGS FILE".to_owned();
                return;
            }
        };
        let list = AutoDone::new(rec, &done, values, started);
        tracing::info!(tier = rec.tier.number(), preset = rec.preset, changed = list.changes.len(), "settings menu: auto-detect saved its picks");
        let restart = self.set_values(done.written.iter().map(|(k, v)| (*k, *v)));
        self.preset_pick = None;
        self.refresh_auto_status(path);
        self.note = if restart { "SAVED. SOME APPLY AFTER SAVE AND RESTART NOW" } else { "SAVED. ON NOW" }.to_owned();
        self.auto.done = Some(list);
    }

    /// Sets the rows `pairs` names in the menu as saved, the live ones at once. Whether one that
    /// changed needs a restart.
    fn set_values<'a>(&mut self, pairs: impl Iterator<Item = (&'a str, &'a str)>) -> bool {
        let mut restart = false;
        for (key, value) in pairs {
            let Some(i) = ITEMS.iter().position(|item| item.var == key) else { continue };
            if self.values[i] != value {
                value.clone_into(&mut self.values[i]);
                if live(&ITEMS[i]) {
                    self.apply_live(i);
                } else {
                    restart = true;
                }
            }
            self.started[i] = self.values[i].clone();
        }
        restart
    }

    /// Enter on the line picked in AUTO-DETECT's list.
    fn auto_enter(&mut self) {
        let Some(done) = &self.auto.done else { return };
        match done.enter() {
            AutoPick::Back => {
                self.auto.done = None;
                self.note.clear();
            }
            AutoPick::Undo => match settings_file() {
                Some(path) => self.undo_auto_at(&path),
                None => self.note = "NO FOLDER FOR THE SETTINGS FILE".to_owned(),
            },
            AutoPick::Nothing => {}
        }
    }

    /// UNDO: the file's old values and old mark back at `path`, and the menu's values as they
    /// were; the list closes.
    fn undo_auto_at(&mut self, path: &Path) {
        let Some(done) = self.auto.done.take() else { return };
        let undo = done.undo;
        let pairs: Vec<(&str, &str)> = undo.file.iter().map(|(k, v)| (*k, v.as_str())).collect();
        if let Err(error) = crate::settings::write(path, &pairs) {
            tracing::warn!(path = %path.display(), %error, "settings menu: auto-detect not undone");
            self.note = "COULD NOT SAVE THE SETTINGS FILE".to_owned();
            self.auto.done = Some(AutoDone { undo, ..done });
            return;
        }
        tracing::info!("settings menu: auto-detect undone");
        for (i, item) in ITEMS.iter().enumerate() {
            if self.values[i] != undo.values[i] {
                self.values[i] = undo.values[i].clone();
                if live(item) {
                    self.apply_live(i);
                }
            }
        }
        self.started = undo.started;
        self.refresh_auto_status(path);
        self.note = "UNDONE: YOUR OLD SETTINGS ARE BACK".to_owned();
    }

    /// Reads [`auto_status`] from the file at `path` (nothing shown if it cannot be read).
    fn refresh_auto_status(&mut self, path: &Path) {
        self.auto.status = crate::settings::read(path).map(|lines| auto_status(&lines)).unwrap_or_default();
    }

    /// Changes a setting and saves it at once: many players changed settings and closed the
    /// menu without the save lines, and lost them. The save lines stay (and restart, preload).
    fn change_and_save(&mut self, i: usize, step: isize) {
        self.change(i, step);
        if ITEMS[i].var == PRESET {
            return;
        }
        if self.save() && live(&ITEMS[i]) {
            self.note = "menu.notice.saved_live".to_owned();
        }
    }

    /// Closes the F1 menu and clears transient menu state.
    fn close_menu(&mut self) {
        crate::SETTINGS_MENU_OPEN.store(false, Ordering::Relaxed);
        crate::SETTINGS_MENU_WHEEL.store(0, Ordering::Relaxed);
        *MOUSE_LEFT_PRESS.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.note.clear();
        self.picking = false;
        self.binds = None;
        self.last_cursor = None;
        self.hover_tab = None;
        self.preset_pick = None;
        // UNDO lasts until F1 closes.
        self.auto.done = None;
        self.changed = true;
    }

    fn mouse_list(&self) -> MenuList {
        if self.picking {
            MenuList::Imports
        } else if self.binds.is_some() {
            MenuList::Bindings
        } else if self.auto.done.is_some() {
            MenuList::AutoDetect
        } else {
            MenuList::Settings
        }
    }

    fn mouse_target(&self, position: Option<(i32, i32, i32, i32)>) -> Option<MouseTarget> {
        let pos = self.mouse_backbuffer_pos(position)?;
        let hit = self.hit_test(pos)?;
        Some(MouseTarget { list: self.mouse_list(), hit })
    }

    /// Bounds of the control currently held, using its hit identity rather than its destination.
    fn pressed_rect(&self, hits: &Hits) -> Option<[u32; 4]> {
        let target = (*MOUSE_LEFT_PRESS.lock().unwrap_or_else(|e| e.into_inner()))?;
        if target.list != self.mouse_list() {
            return None;
        }
        let hit = target.hit;
        if let Some(tab_hit) = hit.tab_hit {
            return hits.tabs.get(tab_hit).map(|(_, rect)| *rect);
        }
        let (_, visible) = self.visible_layout();
        let row = visible.iter().position(|&row| row == hit.row)?;
        hits.rows.iter().find(|(index, _, _)| *index == row).map(|(_, rect, _)| *rect)
    }

    fn mouse_backbuffer_pos(&self, position: Option<(i32, i32, i32, i32)>) -> Option<(u32, u32)> {
        let (cx, cy, client_w, client_h) = position?;
        client_to_backbuffer(cx, cy, client_w, client_h, self.backbuffer.0, self.backbuffer.1)
    }

    /// Queries the foreground window cursor and maps it to swap-chain coordinates `(bx, by)`.
    fn cursor(&self) -> Option<(u32, u32)> {
        cursor_on(self.backbuffer)
    }

    /// The box's measures in the picture the last draw had.
    fn layout(&self) -> Layout {
        Layout::new(ui_scale(self.backbuffer.1))
    }

    /// Maps swap-chain coordinates `(bx, by)` to the part of the box drawn there: by where the
    /// last picture of this view put its parts (drawn again here, unseen, if the view has
    /// changed since).
    fn hit_test(&self, pos: (u32, u32)) -> Option<BoxHit> {
        let layout = self.layout();
        let view = self.view();
        let (_, visible) = self.visible_layout();
        let mut drawn = self.hits.borrow_mut();
        if !drawn.as_ref().is_some_and(|(pct, shown, _)| *pct == layout.pct && *shown == view) {
            let hits = render_hits(&view, &layout).map(|(_, hits)| hits).unwrap_or_default();
            *drawn = Some((layout.pct, view, hits));
        }
        let (_, _, hits) = drawn.as_ref()?;
        hit_test_menu_box(pos, self.backbuffer, &layout, hits, &visible)
    }

    /// The tab (or Q or E box) at swap-chain coordinates `pos`, by its place in
    /// [`Hits::tabs`], as the last picture drew them ([`Menu::hit_test`] keeps it current).
    fn tab_at(&self, pos: (u32, u32)) -> Option<usize> {
        let (box_x, box_y, ..) = self.layout().placed(self.backbuffer);
        let at = (pos.0.checked_sub(box_x)?, pos.1.checked_sub(box_y)?);
        let drawn = self.hits.borrow();
        let (_, _, hits) = drawn.as_ref()?;
        hits.tabs.iter().position(|(_, r)| inside(*r, at))
    }

    /// Lights the tab `tab` (by its place in [`Hits::tabs`]) as under the mouse.
    fn light_tab(&mut self, tab: Option<usize>) {
        if self.hover_tab != tab {
            self.hover_tab = tab;
            self.changed = true;
        }
    }

    /// Updates hover selection only when the cursor actually moved (`!= last_cursor`).
    fn handle_hover(&mut self, cursor: Option<(u32, u32)>) {
        if self.binds.as_ref().is_some_and(|b| b.waiting.is_some()) {
            self.light_tab(None);
            return;
        }
        let Some(pos) = cursor else {
            self.last_cursor = None;
            self.light_tab(None);
            return;
        };
        let hit = self.hit_test(pos);
        let tab = if hit.is_some_and(|h| h.tab.is_some()) { self.tab_at(pos) } else { None };
        self.light_tab(tab);
        if self.last_cursor != Some(pos) {
            self.last_cursor = Some(pos);
            if let Some(hit) = hit {
                // The row is on screen already: picking it leaves the list where it is.
                if self.pick_row(hit.row) {
                    if [CONFIRM_PRELOAD, CONFIRM_CLEAR, CONFIRM_IMPORT].contains(&self.note.as_str()) {
                        self.note.clear();
                    }
                    self.changed = true;
                }
            }
        }
    }

    /// Runs Enter / Left-Click logic in `picking` mode for the selected `import_at`.
    fn activate_pick(&mut self, confirmed: bool) {
        if self.import_at >= self.imports.len() {
            self.picking = false;
            self.note.clear();
        } else if !confirmed {
            self.note = CONFIRM_IMPORT.to_owned();
        } else {
            self.import_save();
        }
    }

    /// Runs Enter / Left-Click logic for main-menu action index `action` (`0..ACTIONS.len()`).
    fn activate_action(&mut self, action: usize, confirmed: bool) {
        match action {
            SAVE_RESTART => {
                if self.save() {
                    self.restart(Then::Play);
                }
            }
            SAVE_NEXT => {
                self.save();
            }
            SAVE_QUIT => {
                if self.save() {
                    tracing::info!("settings menu: saved, closing the game");
                    // The pipelines made since the last save would go with the process.
                    crate::pipeline::save_library_now();
                    crate::bench::flush_frame_csv_on_exit();
                    // Ended at once, as a restart ends it (`restart_as` says why).
                    // SAFETY: this process, with nothing of its own left to save.
                    #[cfg(windows)]
                    unsafe {
                        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
                        TerminateProcess(GetCurrentProcess(), 0);
                    }
                    std::process::exit(0);
                }
            }
            PRELOAD if !confirmed => self.note = CONFIRM_PRELOAD.to_owned(),
            PRELOAD => {
                if self.save() {
                    self.restart(Then::Preload);
                }
            }
            CLEAR if !confirmed => self.note = CONFIRM_CLEAR.to_owned(),
            CLEAR => {
                if self.save() {
                    self.restart(Then::ClearShaders);
                }
            }
            RESET => self.reset(),
            AUTO => self.run_auto(),
            EXPORT => self.export_save(),
            LOGS => self.zip_logs(),
            IMPORT => {
                self.read_imports();
                self.import_at = 0;
                self.picking = true;
            }
            _ => self.close_menu(),
        }
    }

    /// Handles a Left-Click at optional box hit `hit`.
    fn handle_left_click(&mut self, hit: Option<BoxHit>) {
        if self.binds.as_ref().is_some_and(|b| b.waiting.is_some()) {
            return;
        }
        let confirmed = [CONFIRM_PRELOAD, CONFIRM_CLEAR, CONFIRM_IMPORT].contains(&self.note.as_str());
        if confirmed {
            self.note.clear();
        }
        let Some(hit) = hit else {
            if confirmed {
                self.changed = true;
            }
            return;
        };
        if let Some(tab) = hit.tab {
            self.show_page(tab);
            self.changed = true;
            return;
        }
        if self.picking {
            self.import_at = hit.row;
            self.activate_pick(confirmed);
        } else if let Some(done) = self.auto.done.as_mut() {
            done.at = hit.row;
            self.auto_enter();
        } else if let Some(b) = self.binds.as_mut() {
            b.at = hit.row;
            if hit.row == binds::ROWS.len() {
                self.binds = None;
                self.note.clear();
            } else if binds::ROWS.get(hit.row).is_some_and(|(name, _)| *name == binds::SENSITIVITY) {
                // The left arrow: down. Anywhere else on the row: up.
                self.note = match b.sensitivity(hit.step) {
                    Some(v) => darner_core::i18n::format("menu.bindings.sensitivity", &[&v]),
                    None => "menu.bindings.save_failed".to_owned(),
                };
            } else if let Some((_, label)) = binds::ROWS.get(hit.row) {
                b.listen();
                self.note = darner_core::i18n::format("menu.bindings.press_key", &[&tr(label)]);
            }
        } else if hit.row < ITEMS.len() {
            self.at = hit.row;
            if ITEMS[hit.row].var == BINDS {
                match binds::Binds::open() {
                    Some(b) => {
                        self.binds = Some(b);
                        self.note.clear();
                    }
                    None => BINDS_OFF.clone_into(&mut self.note),
                }
            } else {
                self.change_and_save(hit.row, hit.step);
            }
        } else {
            self.at = hit.row;
            self.activate_action(hit.row - ITEMS.len(), confirmed);
        }
        self.changed = true;
    }

    /// Handles a Right-Click while the menu is open (back from binds/picking, or close main menu).
    fn handle_right_click(&mut self) {
        if self.binds.as_ref().is_some_and(|b| b.waiting.is_some()) {
            return;
        }
        if self.binds.take().is_some() {
            self.note.clear();
            self.changed = true;
        } else if self.picking {
            self.picking = false;
            self.note.clear();
            self.changed = true;
        } else if self.auto.done.take().is_some() {
            self.note.clear();
            self.changed = true;
        } else {
            self.close_menu();
        }
    }

    /// Scrolls the open list by `notches` wheel clicks (positive = up, negative = down), as
    /// lists scroll on the desktop: the lines move by Windows' wheel setting
    /// ([`wheel_lines`]) and stop at the ends, without going round. The line picked is the
    /// one now under the mouse (`cursor`), else the one picked if it is still shown (the
    /// tabs and the buttons stay picked), else the nearest one shown. A list that fits in
    /// the box does not move.
    fn scroll(&mut self, notches: i32, cursor: Option<(u32, u32)>) {
        if notches == 0 || self.binds.as_ref().is_some_and(|b| b.waiting.is_some()) {
            return;
        }
        let _ = self.visible_layout();
        let (list, shown, total) = self.list();
        let top = self.tops.0[list as usize].get();
        let step = wheel_lines(shown).saturating_mul(notches.unsigned_abs() as usize);
        let last = total.saturating_sub(shown);
        let moved = if notches > 0 { top.saturating_sub(step) } else { top.saturating_add(step).min(last) };
        if moved == top {
            return;
        }
        self.tops.0[list as usize].set(moved);
        let mut changed = false;
        if let Some(at) = self.picked_line() {
            let kept = at.clamp(moved, (moved + shown).min(total).saturating_sub(1).max(moved));
            changed = kept != at;
            self.pick_line(kept);
        }
        if let Some(hit) = cursor.and_then(|pos| self.hit_test(pos)) {
            changed |= self.pick_row(hit.row);
        }
        if changed {
            if self.preset_pick.take().is_some() {
                self.note.clear();
            }
            if [CONFIRM_PRELOAD, CONFIRM_CLEAR, CONFIRM_IMPORT].contains(&self.note.as_str()) {
                self.note.clear();
            }
        }
        self.changed = true;
    }

    /// A frame was presented: the keys, mouse clicks, cursor hover, and wheel notches since the last one.
    pub(super) fn frame(&mut self) {
        self.warmup();
        if let Some(done) = ZIP_DONE.lock().unwrap_or_else(|e| e.into_inner()).take() {
            self.note = done;
            self.changed = true;
        }
        let (pressed, generation) = {
            let mut keys = MENU_KEYS.lock().unwrap_or_else(|e| e.into_inner());
            (std::mem::take(&mut *keys), PAD_GENERATION.load(Ordering::Relaxed))
        };
        let was_open = Self::open();
        if !was_open && pressed.is_empty() {
            return;
        }
        let toggles = pressed.iter().filter(|key| matches!(key, MenuKey::Pad(VK_F1))).count();
        if was_open {
            let cursor = self.cursor();
            self.handle_hover(cursor);
        }
        for event in pressed {
            let vk = match event {
                MenuKey::Mouse { vk, down, position } => {
                    let open = Self::open();

                    if vk == VK_LBUTTON {
                        if down {
                            // Remember the press target so releasing on a different target cancels.
                            let hit = if open {
                                self.mouse_target(position)
                            } else {
                                None
                            };
                            *MOUSE_LEFT_PRESS.lock().unwrap_or_else(|e| e.into_inner()) = hit;
                            if hit.is_some() {
                                self.changed = true;
                            }
                        } else {
                            let pressed_hit = MOUSE_LEFT_PRESS
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .take();

                            let released_hit = if open {
                                self.mouse_target(position)
                            } else {
                                None
                            };

                            if let Some(pressed) = pressed_hit {
                                self.changed = true;
                                if Some(pressed) == released_hit {
                                    self.handle_left_click(Some(pressed.hit));
                                }
                            }
                        }
                    } else if vk == VK_RBUTTON && !down && open && self.mouse_backbuffer_pos(position).is_some() {
                        self.handle_right_click();
                    }

                    continue;
                }
                MenuKey::Keyboard(vk) => vk,
                MenuKey::Pad(vk) if focused() && generation == PAD_GENERATION.load(Ordering::Acquire) => vk,
                MenuKey::Pad(_) => continue,
            };
            let open = Self::open();
            // Esc in the key bindings: a wait for a key ends, else back to the settings.
            if open && vk == VK_ESCAPE && let Some(b) = self.binds.as_mut() {
                if b.waiting.take().is_none() {
                    self.binds = None;
                }
                self.note.clear();
                self.changed = true;
                continue;
            }
            // Esc in AUTO-DETECT's list goes back to the settings (UNDO goes with it).
            if open && vk == VK_ESCAPE && self.auto.done.take().is_some() {
                self.note.clear();
                self.changed = true;
                continue;
            }
            // Esc in the list of saves goes back to the settings.
            if open && self.picking && vk == VK_ESCAPE {
                self.picking = false;
                self.note.clear();
                self.changed = true;
                continue;
            }
            if vk == VK_F1 || (open && vk == VK_ESCAPE) {
                if !open && vk == VK_F1 {
                    crate::SETTINGS_MENU_OPEN.store(true, Ordering::Relaxed);
                    crate::SETTINGS_MENU_WHEEL.store(0, Ordering::Relaxed);
                    self.note.clear();
                    self.picking = false;
                    self.binds = None;
                    self.auto.done = None;
                    if let Some(path) = settings_file() {
                        self.refresh_auto_status(&path);
                    }
                    self.read_imports();
                    if let Some(i) = ITEMS.iter().position(|item| item.var == "DARNER_VEHICLE_AUTO_CENTER") {
                        self.values[i] = if get(ITEMS[i].var) == "1" { "1" } else { "" }.to_owned();
                    }
                    self.last_cursor = self.cursor();
                    self.changed = true;
                } else {
                    self.close_menu();
                }
                continue;
            }
            if !open {
                continue;
            }

            // Only an Enter right after the first one starts a preload, a clearing or an import
            // (any other key clears the note, so the line picked is the one the note is about).
            let confirmed = [CONFIRM_PRELOAD, CONFIRM_CLEAR, CONFIRM_IMPORT].contains(&self.note.as_str());
            if confirmed {
                self.note.clear();
            }
            if self.picking {
                let n = self.imports.len() + 1;
                match vk {
                    VK_UP => self.import_at = (self.import_at + n - 1) % n,
                    VK_DOWN => self.import_at = (self.import_at + 1) % n,
                    VK_RETURN => self.activate_pick(confirmed),
                    _ => {}
                }
                self.changed = true;
                continue;
            }
            if let Some(done) = self.auto.done.as_mut() {
                match vk {
                    VK_UP => done.step(-1),
                    VK_DOWN => done.step(1),
                    VK_RETURN => self.auto_enter(),
                    _ => {}
                }
                self.changed = true;
                continue;
            }
            if let Some(b) = self.binds.as_mut() {
                let n = binds::ROWS.len() + 1;
                let sensitivity = binds::ROWS.get(b.at).is_some_and(|(name, _)| *name == binds::SENSITIVITY);
                if b.waiting.is_none() {
                    match vk {
                        VK_UP => b.at = (b.at + n - 1) % n,
                        VK_DOWN => b.at = (b.at + 1) % n,
                        VK_RETURN if b.at == binds::ROWS.len() => self.binds = None,
                        VK_LEFT | VK_RIGHT if sensitivity => {
                            self.note = match b.sensitivity(if vk == VK_LEFT { -1 } else { 1 }) {
                                Some(v) => darner_core::i18n::format("menu.bindings.sensitivity", &[&v]),
                                None => "menu.bindings.save_failed".to_owned(),
                            };
                        }
                        VK_RETURN if !sensitivity => {
                            let label = binds::ROWS[b.at].1;
                            b.listen();
                            self.note = darner_core::i18n::format("menu.bindings.press_key", &[&tr(label)]);
                        }
                        _ => {}
                    }
                }
                self.changed = true;
                continue;
            }
            match vk {
                VK_UP | VK_DOWN => {
                    // A preset picked and left without Enter is dropped.
                    if self.preset_pick.take().is_some() {
                        self.note.clear();
                    }
                    self.at = self.step(if vk == VK_UP { -1 } else { 1 });
                }
                VK_Q | VK_E => self.turn_page(if vk == VK_Q { -1 } else { 1 }),
                // The tabs: the page before or after (shown at once, never saved).
                VK_LEFT | VK_RIGHT if ITEMS.get(self.at).is_some_and(|i| i.var == PAGE) => self.turn_page(if vk == VK_LEFT { -1 } else { 1 }),
                VK_LEFT if self.at < ITEMS.len() => self.change_and_save(self.at, -1),
                VK_RIGHT if self.at < ITEMS.len() => self.change_and_save(self.at, 1),
                // The buttons lie side by side: left and right go from one to the next.
                VK_LEFT | VK_RIGHT => {
                    let step = if vk == VK_LEFT { -1 } else { 1 };
                    let next = self.step(step);
                    if next >= ITEMS.len() {
                        self.at = next;
                    }
                }
                VK_RETURN if ITEMS.get(self.at).is_some_and(|i| i.var == BINDS) => match binds::Binds::open() {
                    Some(b) => {
                        self.binds = Some(b);
                        self.note.clear();
                    }
                    None => BINDS_OFF.clone_into(&mut self.note),
                },
                VK_RETURN if ITEMS.get(self.at).is_some_and(|i| i.var == PRESET) => {
                    if self.apply_picked_preset() {
                        self.save();
                        if self.value(PRESET) != "custom" {
                            PRESET_DONE.clone_into(&mut self.note);
                        }
                    }
                }
                VK_RETURN if self.at < ITEMS.len() => self.change_and_save(self.at, 1),
                VK_RETURN => self.activate_action(self.at - ITEMS.len(), confirmed),
                _ => {}
            }
            self.changed = true;
        }
        if Self::open() {
            let notches = crate::take_settings_menu_wheel_notches();
            if notches != 0 {
                self.scroll(notches, self.cursor());
            }
        }
        if toggles != 0 {
            PAD_TOGGLES.fetch_sub(toggles, Ordering::Release);
        }
        self.hear_binding();
    }

    /// Records the copy of the box onto `back` (in the copy-destination state).
    pub(super) fn draw(&mut self, host: &Host, list: &HostList, back: &ID3D12Resource, (width, height): (u32, u32), format: DXGI_FORMAT) {
        let pct = ui_scale(height);
        // The mouse is mapped by the picture's size (`Menu::cursor`, `Menu::hit_test`).
        self.backbuffer = (width, height);
        // A failed making of the buffers gives up on this picture only: a
        // resize (or a format change) tries again, so one transient
        // failure does not take the menu and the frame-rate line away for
        // the run.
        if self.failed && self.failed_at == Some((format, pct)) {
            return;
        }
        // Closed: the frame-rate line in the corner, if it is wanted and there is a rate.
        let open = Self::open();
        let line = if open { None } else { fps_line() };
        if !open && line.is_none() {
            return;
        }
        // Our own copies are not part of a recorded frame (the recorder is in diagnostics builds and
        // in builds with the `record` feature).
        #[cfg(any(feature = "diagnostics", feature = "record"))]
        let _ours = crate::replay::record::unrecorded();
        let layout = Layout::new(pct);
        // See-through (`DARNER_PANEL_SEE`): blend the frame-rate pill through `super::overlay`.
        if let Some((tenths, per)) = line
            && let Some(solid) = super::overlay::solid().filter(|_| super::overlay::takes(format))
        {
            if self.pill.failed && self.pill.failed_at == Some((format, pct)) {
                return;
            }
            let mut repaint = self.pill.painted != line;
            if self.pill.buffers.as_ref().is_none_or(|b| (b.format, b.pct) != (format, pct)) {
                std::mem::forget(self.pill.buffers.take());
                self.pill.buffers = Buffers::new_pill_blend(host, format, pct);
                self.pill.failed = self.pill.buffers.is_none();
                self.pill.failed_at = self.pill.failed.then_some((format, pct));
                repaint = true;
            }
            let Some(buffers) = &mut self.pill.buffers else { return };
            if repaint {
                self.pill.painted = line;
                if let Some((canvas, drawn)) = render_pill(&format_fps_line(tenths, per), &layout) {
                    buffers.write(&canvas, drawn);
                }
            }
            let Some(drawn) = buffers.drawn else { return };
            let (w, h) = (drawn.0.min(width), drawn.1.min(height));
            let margin = layout.pill().2;
            let at = (hud_x(hud_right().load(Ordering::Relaxed), w, width, margin), hud_y(hud_bottom().load(Ordering::Relaxed), h, height, margin));
            // SAFETY: an open list and live buffers.
            unsafe {
                if std::mem::take(&mut buffers.fresh) {
                    if std::mem::replace(&mut buffers.used, true) {
                        crate::barstat::rb(&list.list, &[transition(&buffers.card, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_DEST)]);
                    }
                    list.list.CopyResource(&buffers.card, &buffers.uploads[buffers.turn].0);
                    crate::barstat::rb(&list.list, &[transition(&buffers.card, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE)]);
                }
            }
            if !super::overlay::draw(host, list, back, format, (width, height), &buffers.card, buffers.pitch, at, (w, h), solid) {
                // No pipeline: fall back to solid from the next frame on.
                // SAFETY: plain variable change, read by this thread.
                unsafe { std::env::remove_var("DARNER_PANEL_SEE") };
                self.changed = true;
            }
            return;
        }
        if self.buffers.as_ref().is_none_or(|b| (b.format, b.pct) != (format, pct)) {
            std::mem::forget(self.buffers.take());
            self.buffers = Buffers::new(host, format, pct);
            self.failed = self.buffers.is_none();
            self.failed_at = self.failed.then_some((format, pct));
            self.changed = true;
        }
        if self.painted != line {
            self.painted = line;
            self.changed = true;
        }
        // The whole box, or the frame-rate line's small one.
        let picture = if std::mem::take(&mut self.changed) {
            match line {
                Some((tenths, per)) => render_pill(&format_fps_line(tenths, per), &layout),
                None => {
                    let view = self.view();
                    render_hits(&view, &layout).map(|(mut canvas, hits)| {
                        if let Some([x0, y0, x1, y1]) = self.pressed_rect(&hits) {
                            // Tint the held control with the menu background while keeping its colour visible.
                            canvas.shade(
                                (x0 as f32, y0 as f32, x1 as f32, y1 as f32),
                                theme::BG,
                                theme::BG,
                                0.25,
                                0.25,
                            );
                        }
                        *self.hits.borrow_mut() = Some((layout.pct, view, hits));
                        (canvas, (layout.width, layout.height))
                    })
                }
            }
        } else {
            None
        };
        let Some(buffers) = &mut self.buffers else { return };
        if let Some((canvas, drawn)) = picture {
            buffers.write(&canvas, drawn);
        }
        // (Nothing to copy before the first picture is written.)
        let Some(drawn) = buffers.drawn else { return };
        // The whole box in the middle, or the frame-rate line's in the corner.
        let (x, y, w, h) = if line.is_some() {
            let (w, h) = (drawn.0.min(width), drawn.1.min(height));
            let margin = layout.pill().2;
            (hud_x(hud_right().load(Ordering::Relaxed), w, width, margin), hud_y(hud_bottom().load(Ordering::Relaxed), h, height, margin), w, h)
        } else {
            layout.placed((width, height))
        };
        let list = &list.list;
        // SAFETY: an open list and live resources; the box lies within both.
        unsafe {
            if std::mem::take(&mut buffers.fresh) {
                if std::mem::replace(&mut buffers.used, true) {
                    crate::barstat::rb(list, &[transition(&buffers.card, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST)]);
                }
                list.CopyResource(&buffers.card, &buffers.uploads[buffers.turn].0);
                crate::barstat::rb(list, &[transition(&buffers.card, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            }
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&buffers.card),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: format, Width: buffers.width, Height: buffers.height, Depth: 1, RowPitch: buffers.pitch },
                    },
                },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(back),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let part = D3D12_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
            crate::texcopy::region(crate::texcopy::Cause::Overlay, &to, &from, Some(&part));
            list.CopyTextureRegion(&to, x, y, 0, &from, Some(&part));
        }
    }
}

/// Whether a row is kept in the settings file: PAGE never is, and the two folder rows go to
/// `folders.txt` (`save_folders`).
fn saved_row(var: &str) -> bool {
    var != PAGE && var != HOME_ROW && var != CACHE_ROW
}

/// The settings file's text `previous` with the rows of `changed` put in, as the menu saves:
/// every other `DARNER_` line kept in its place, a changed row's old lines taken out and its new
/// one added at the end. A launcher writes with it too (`crate::settings::write`), so the two
/// cannot drift apart.
pub(crate) fn merged_settings(previous: &str, changed: &[(&str, &str)]) -> String {
    let mut kept: Vec<(String, String)> = previous
        .lines()
        .filter_map(|l| l.split_once('=').map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned())))
        // (A line still under a name from before a rename is kept under the new one:
        // saving dropped it, old tracker #75.)
        .map(|(k, v)| (darner_core::renamed::new_name(&k), v))
        .filter(|(k, _)| k.starts_with("DARNER_"))
        .collect();
    for &(var, value) in changed {
        kept.retain(|(k, _)| k != var);
        // A launcher's choice back to NOT SET: no line. An empty one would override the
        // launcher's own option (`DARNER_MENU_CONSOLE=` reads as Series X).
        if value.is_empty()
            && var.starts_with("DARNER_MENU_")
            && ITEMS.iter().find(|item| item.var == var).is_none_or(|item| index_of(item, value).is_none())
        {
            continue;
        }
        kept.push((var.to_owned(), value.to_owned()));
    }
    let mut text = String::from("# Saved by the F1 menu; applied over the play settings at every start (an empty value: unset).\r\n");
    for (k, v) in &kept {
        text.push_str(&format!("{k}={v}\r\n"));
    }
    text
}

/// A row as a launcher sees it (`crate::settings::Row`).
pub(crate) struct RowInfo {
    pub(crate) var: &'static str,
    pub(crate) label: &'static str,
    pub(crate) page: &'static str,
    pub(crate) values: &'static [(&'static str, &'static str)],
    pub(crate) live: bool,
    pub(crate) in_presets: bool,
    pub(crate) saved: bool,
}

/// Every row, in the menu's order (the GPU and folder rows' values found on the PC).
pub(crate) fn rows() -> Vec<RowInfo> {
    ITEMS
        .iter()
        .map(|item| RowInfo {
            var: item.var,
            label: item.label,
            page: page_of(item.var),
            values: item.values(),
            live: item.live,
            in_presets: PRESET_ROWS.contains(&item.var),
            saved: saved_row(item.var) && item.var != BINDS,
        })
        .collect()
}

/// The presets (name, the rows it sets), from the most frames to the best picture.
pub(crate) fn presets() -> &'static [(&'static str, &'static [(&'static str, &'static str)])] {
    PRESETS
}

/// The mouse and keyboard bindings (`bindings.ini`, F1's MOUSE AND KEYBOARD) as KEY BINDINGS
/// edits them: a line's keys replaced by the one pressed, written at once.
/// The file a symlink at `path` names, so that replacing it keeps the link; `path` itself
/// otherwise.
pub(crate) fn followed(path: &Path) -> io::Result<std::path::PathBuf> {
    if std::fs::symlink_metadata(path).is_ok_and(|entry| entry.is_symlink()) {
        std::fs::canonicalize(path)
    } else {
        Ok(path.to_owned())
    }
}

/// `bytes` as the whole of `path`: written and synced beside it, then put in its place, so the
/// file is the old one or the new one. (`std::fs::write` empties it first: a full disk left it
/// empty.)
pub(crate) fn write_whole(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut pending = tempfile::NamedTempFile::new_in(dir)?;
    pending.write_all(bytes)?;
    pending.as_file().sync_all()?;
    pending.persist(path).map(|_| ()).map_err(|error| error.error)
}

mod binds {
    use std::path::PathBuf;
    use std::sync::atomic::Ordering::Relaxed;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

    pub(super) const SENSITIVITY: &str = "Sensitivity";
    /// The name in the file, and on the line.
    pub(super) const ROWS: [(&str, &str); 25] = [
        ("MoveUp", "menu.binding.move_up"),
        ("MoveDown", "menu.binding.move_down"),
        ("MoveLeft", "menu.binding.move_left"),
        ("MoveRight", "menu.binding.move_right"),
        ("RT", "menu.binding.rt"),
        ("LT", "menu.binding.lt"),
        ("A", "menu.binding.a"),
        ("B", "menu.binding.b"),
        ("X", "menu.binding.x"),
        ("Y", "menu.binding.y"),
        ("LB", "menu.binding.lb"),
        ("RB", "menu.binding.rb"),
        ("LS", "menu.binding.ls"),
        ("RS", "menu.binding.rs"),
        ("Menu", "menu.binding.menu"),
        ("View", "menu.binding.view"),
        ("DpadUp", "menu.binding.dpad_up"),
        ("DpadDown", "menu.binding.dpad_down"),
        ("DpadLeft", "menu.binding.dpad_left"),
        ("DpadRight", "menu.binding.dpad_right"),
        ("LookUp", "menu.binding.look_up"),
        ("LookDown", "menu.binding.look_down"),
        ("LookLeft", "menu.binding.look_left"),
        ("LookRight", "menu.binding.look_right"),
        (SENSITIVITY, "menu.binding.sensitivity"),
    ];

    pub(super) struct Binds {
        file: PathBuf,
        text: String,
        pub(super) at: usize,
        /// Waiting for a key: what was held when the wait began (it must be let go first).
        pub(super) waiting: Option<[bool; 256]>,
    }

    impl Binds {
        /// The file the game was started with (DARNER_MNK_BINDINGS), if any.
        pub(super) fn open() -> Option<Binds> {
            Self::read(PathBuf::from(std::env::var_os("DARNER_MNK_BINDINGS")?))
        }

        /// The bindings in `file`, if it reads.
        pub(super) fn read(file: PathBuf) -> Option<Binds> {
            let text = std::fs::read_to_string(&file).ok()?;
            Some(Binds { file, text, at: 0, waiting: None })
        }

        #[cfg(test)]
        pub(super) fn of(text: &str) -> Binds {
            Binds { file: PathBuf::new(), text: text.to_owned(), at: 0, waiting: None }
        }

        /// What the file sets `name` to, upper case ("" if nothing).
        pub(super) fn value(&self, name: &str) -> String {
            self.text.lines().find_map(|l| setting(l, name)).map(|v| v.trim().to_ascii_uppercase()).unwrap_or_default()
        }

        /// `name` set to `value` (its first line replaced, others of it dropped), written.
        /// What the list shows changes only once the file took it: the text was changed first,
        /// so after a write that failed (a read-only file, a folder gone, a full disk) the list
        /// showed a key the game did not use, under COULD NOT SAVE, and the next line that did
        /// save wrote that key with it.
        pub(super) fn set(&mut self, name: &str, value: &str) -> bool {
            let text = with(&self.text, name, value);
            let written = super::followed(&self.file).and_then(|file| super::write_whole(&file, text.as_bytes())).is_ok();
            if written {
                self.text = text;
                crate::MNK_BINDINGS_CHANGED.fetch_add(1, Relaxed);
            }
            written
        }

        /// The sensitivity a step up or down (0.015 each), written; the new value.
        pub(super) fn sensitivity(&mut self, step: isize) -> Option<String> {
            let now = self.value(SENSITIVITY).parse::<f32>().ok().filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.135);
            let next = format!("{:.3}", (now + 0.015 * step as f32).clamp(0.015, 1.5));
            self.set(SENSITIVITY, &next).then_some(next)
        }

        pub(super) fn listen(&mut self) {
            self.waiting = Some(held());
        }

        /// While waiting: a key or mouse button pressed since (not Esc, which cancels, nor F1).
        pub(super) fn heard(&mut self) -> Heard {
            self.heard_from(super::focused(), held)
        }

        /// [`Binds::heard`]'s rule, with `ours` (a window of ours is in front) and the keys held
        /// now given. `GetAsyncKeyState` answers for the whole desktop, not for our window: the
        /// menu's own keys are only counted while we are in front (`watch_keys`), but a wait for
        /// a key went on after Alt+Tab or a click on another window, and the next key typed or
        /// button clicked there was written to `bindings.ini`. So a wait ends, with the line as
        /// it was, as soon as we are not in front, before any key is asked for.
        pub(super) fn heard_from(&mut self, ours: bool, held: impl FnOnce() -> [bool; 256]) -> Heard {
            let Some(was) = self.waiting.as_mut() else { return Heard::Nothing };
            if !ours {
                self.waiting = None;
                return Heard::Lost;
            }
            let now = held();
            let key = (1..255).find(|&vk| now[vk] && !was[vk] && !matches!(vk, 0x1B | 0x70)).map(|vk| vk as u8);
            *was = now;
            match key {
                Some(vk) => {
                    self.waiting = None;
                    Heard::Key(vk)
                }
                None => Heard::Nothing,
            }
        }
    }

    /// What a frame of [`Binds::heard`] came to.
    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum Heard {
        /// Not waiting, or nothing pressed yet.
        Nothing,
        /// This key or mouse button: the wait is over.
        Key(u8),
        /// Another program is in front: the wait is over and nothing is bound.
        Lost,
    }

    fn held() -> [bool; 256] {
        let mut down = [false; 256];
        for (vk, d) in down.iter_mut().enumerate().skip(1).take(254) {
            // SAFETY: a plain query.
            *d = unsafe { GetAsyncKeyState(vk as i32) } < 0;
        }
        down
    }

    /// The value of a `name = value` line (case aside), comments cut.
    fn setting<'a>(line: &'a str, name: &str) -> Option<&'a str> {
        let (k, v) = line.split('#').next()?.split_once('=')?;
        k.trim().eq_ignore_ascii_case(name).then_some(v)
    }

    fn with(text: &str, name: &str, value: &str) -> String {
        let end = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let mut out: Vec<String> = Vec::new();
        let mut done = false;
        for line in text.lines() {
            if setting(line, name).is_some() {
                if !done {
                    out.push(format!("{name} = {value}"));
                    done = true;
                }
                continue;
            }
            out.push(line.to_owned());
        }
        if !done {
            out.push(format!("{name} = {value}"));
        }
        out.join(end) + end
    }

    /// A key as the bindings file names it (what the input module reads).
    pub(super) fn name(vk: u8) -> String {
        match vk {
            b'A'..=b'Z' | b'0'..=b'9' => (vk as char).to_string(),
            1 => "Mouse1".into(),
            2 => "Mouse2".into(),
            4 => "Mouse3".into(),
            5 => "Mouse4".into(),
            6 => "Mouse5".into(),
            8 => "Backspace".into(),
            9 => "Tab".into(),
            13 => "Enter".into(),
            16 => "Shift".into(),
            17 => "Ctrl".into(),
            18 => "Alt".into(),
            32 => "Space".into(),
            37 => "Left".into(),
            38 => "Up".into(),
            39 => "Right".into(),
            40 => "Down".into(),
            _ => format!("0x{vk:02X}"),
        }
    }

    #[cfg(test)]
    pub(super) fn edited(text: &str, name: &str, value: &str) -> String {
        with(text, name, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_pick_records_the_cache_used_by_the_renderer() {
        const CHILD: &str = "DARNER_TEST_CACHE_FOLDER_PICK";
        if std::env::var_os(CHILD).is_some() {
            let picked = std::env::current_dir().unwrap().join("new-cache");
            crate::pipeline::use_pipeline_cache("configured-cache/pipelines".into());
            std::env::set_current_dir("game").unwrap();
            save_folders(&[(CACHE_ROW, picked.display().to_string())]).unwrap();
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let local = tmp.path().join("AppData");
        std::fs::create_dir(tmp.path().join("game")).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .current_dir(tmp.path())
            .env(CHILD, "1")
            .env("LOCALAPPDATA", &local)
            .env_remove("DARNER_HOME")
            .env_remove("DARNER_CACHE_DIR")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let record = std::fs::read_to_string(local.join("darner/folders.txt")).unwrap();
        let from = format!("MOVE_CACHE_FROM={}", tmp.path().join("configured-cache").display());
        assert!(record.lines().any(|line| line == from), "{record}");
    }

    /// Held by the tests that set where [`settings_file`] points: they run in one process.
    static SETTINGS_FILE_ENV: Mutex<()> = Mutex::new(());

    fn test_env_lock() -> std::sync::MutexGuard<'static, ()> {
        SETTINGS_FILE_ENV.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every setting says what it does under the list, in lines that fit the box and that
    /// can be drawn.
    #[test]
    fn every_line_says_what_it_does() {
        use super::{ABOUT_CLOSE, ABOUT_RESET, ABOUT_SAVE_NEXT, ABOUT_SAVE_RESTART, COLUMNS, ITEMS, about_item};
        // (A line of that many characters fits the box at every scale:
        // `a_line_of_the_most_columns_fits_the_box_at_every_scale`.)
        let fits = |line: &str| {
            assert!(line.chars().count() <= COLUMNS as usize, "too long: {line}");
            assert!(drawable(line), "{line}");
        };
        for item in ITEMS {
            let about = about_item(item.var);
            assert!(!about[0].is_empty(), "{} ({}) says nothing", item.label, item.var);
            about.map(tr).iter().for_each(|l| fits(l));
        }
        for about in [ABOUT_SAVE_RESTART, ABOUT_SAVE_NEXT, ABOUT_RESET, ABOUT_CLOSE, super::ABOUT_AUTO, super::ABOUT_AUTO_DONE, super::ABOUT_FRAMEGEN_RESTART, super::ABOUT_REFLEX_RESTART] {
            about.map(tr).iter().for_each(|l| fits(l));
        }
        for line in [super::AUTO_TITLE, super::AUTO_HELP, super::AUTO_HINT_PAD, super::AUTO_HELP_PAD, super::AUTO_UNDO, super::AUTO_SAME, "SAVED. SOME APPLY AFTER SAVE AND RESTART NOW", "YOU CHANGED 12 OF THE 12 AUTO-DETECT SETTINGS", "AUTO-DETECT HAS NOT SET THESE SETTINGS"] {
            fits(line);
        }
    }

    /// A made-up 8 GB RTX 20 PC's picks, without the rows that apply at once (a test must not
    /// change this process's environment).
    fn auto_picks() -> crate::rig::Recommendation {
        let hw = crate::rig::Hardware {
            gpu: Some(crate::rig::Gpu { name: "NVIDIA GeForce RTX 2070 SUPER".to_owned(), vendor_id: crate::rig::NVIDIA, device_id: 0x1E84, dedicated_mb: 8192, budget_mb: Some(7300) }),
            ram_mb: 32 * 1024,
            commit_limit_mb: 64 * 1024,
            commit_free_mb: 40 * 1024,
            hags: Some(true),
            ..Default::default()
        };
        let mut rec = crate::rig::recommend(&hw);
        rec.settings.retain(|(k, _)| ITEMS.iter().find(|i| i.var == *k).is_some_and(|i| !live(i)));
        assert!(rec.settings.iter().any(|(k, _)| *k == DLSS), "{:?}", rec.settings);
        rec
    }

    /// AUTO-DETECT's list: UNDO, one line a change (old -> new, whose the old value was), the
    /// one-line summary, BACK last and picked at first, every line fitting the box.
    #[test]
    fn auto_detect_lists_its_changes_with_undo() {
        use crate::rig::{AUTO_KEY, Change, Origin, Written};
        let rec = auto_picks();
        let written = Written {
            written: rec.settings.clone(),
            kept: Vec::new(),
            changes: vec![
                Change { key: DLSS, old: Some("quality".to_owned()), was: Origin::Player, new: "performance" },
                Change { key: PRESET, old: None, was: Origin::Unset, new: "low" },
            ],
            mark_before: Some("tier=2".to_owned()),
        };
        assert_eq!(written.undo(), vec![(DLSS, "quality".to_owned()), (PRESET, String::new()), (AUTO_KEY, "tier=2".to_owned())]);
        let mut done = AutoDone::new(&rec, &written, Vec::new(), Vec::new());
        assert_eq!(done.len(), 5);
        assert_eq!((done.at, done.enter()), (done.back(), AutoPick::Back));
        assert_eq!(done.line(done.back()).0, BINDS_BACK);
        done.step(1);
        assert_eq!((done.at, done.enter()), (AutoDone::UNDO, AutoPick::Undo));
        assert_eq!(done.line(AutoDone::UNDO), (AUTO_UNDO.to_owned(), theme::CYAN));
        done.step(1);
        assert_eq!(done.enter(), AutoPick::Nothing);
        let lines: Vec<(String, Rgb)> = (0..done.len()).map(|r| done.line(r)).collect();
        for (line, _) in &lines {
            assert!(line.chars().count() <= COLUMNS as usize && line.chars().all(|c| c == ' ' || c.is_ascii_graphic()), "{line}");
        }
        let (dlss, colour) = &lines[1];
        assert!(dlss.contains("(YOURS) -> "), "{dlss}");
        assert_eq!(*colour, theme::AMBER);
        assert!(lines[2].0.contains("NOT SET -> "), "{:?}", lines);
        assert_eq!(lines[3].0, "PRESET LOW FOR 7.1 GB VIDEO MEMORY, RTX 20 SERIES");
        assert_eq!(lines[4].0, BINDS_BACK);
        // None changed: one line says so, between UNDO and the summary.
        let none = Written { changes: Vec::new(), ..written };
        let done = AutoDone::new(&rec, &none, Vec::new(), Vec::new());
        assert_eq!(done.line(1).0, AUTO_SAME);
        assert_eq!(done.len(), 4);
    }

    /// A change line that is too long loses part of its label or old value, never the new
    /// value; the two resolution rows say which console's they are.
    #[test]
    fn change_lines_keep_the_new_value() {
        use crate::rig::{Change, Origin};
        let long = Change { key: X_RES, old: Some("1080to1440".to_owned()), was: Origin::Player, new: "4k" };
        let line = change_line(&long);
        assert!(line.starts_with("RESOLUTION (SERIES X): "), "{line}");
        assert!(line.ends_with(" -> 3840X2160"), "{line}");
        let s = change_line(&Change { key: S_RES, old: Some("626".to_owned()), was: Origin::Auto, new: "540" });
        assert_eq!(s, "RESOLUTION (SERIES S): 1113X626 (AUTO) -> 960X540");
        let cut = change_line(&Change { key: S_RES, old: Some("360".to_owned()), was: Origin::Player, new: "720" });
        assert!(cut.chars().count() <= COLUMNS as usize - 2 && cut.ends_with(" -> 1280X720 (THE GAME)"), "{cut}");
        assert!(cut.contains("(YOURS)"), "{cut}");
        // The old value's trailing parenthetical goes whole, nothing is cut inside a word.
        let s = change_line(&Change { key: S_RES, old: Some("720".to_owned()), was: Origin::Player, new: "540" });
        assert_eq!(s, "RESOLUTION (SERIES S): 1280X720 (YOURS) -> 960X540");
    }

    #[test]
    fn drawn_text_keeps_the_fonts_letters() {
        assert_eq!(drawn_text("a; b'c"), "A, B C");
    }

    /// `DARNER_PORT_CONSTANTS` unset is neither on nor off: the card side follows `port.rs` (on except
    /// on RTX 30 cards) while xmem does not arrange the heap. So the row shows it as AUTO, and OFF
    /// writes `0`, which both halves read as off.
    #[test]
    fn port_constants_row_shows_unset_as_auto_and_offers_off() {
        let item = ITEMS.iter().find(|i| i.var == "DARNER_PORT_CONSTANTS").expect("the row");
        assert_eq!(setting_value(item, "").0, "menu.value.auto");
        assert_eq!(setting_value(item, "0").0, "menu.value.off");
        assert_eq!(setting_value(item, "1").0, "menu.value.on");
    }

    /// The read-only line: never run, all still auto, or how many the player changed.
    #[test]
    fn auto_status_says_whose_the_settings_are() {
        let lines = |text: &str| crate::settings::parse(text);
        assert_eq!(auto_status(&lines("DARNER_MENU_DLSS=quality\r\n")), "AUTO-DETECT HAS NOT SET THESE SETTINGS");
        let auto = "DARNER_MENU_DLSS=performance\r\nDARNER_MENU_AUTO=tier=1;DARNER_MENU_DLSS=performance;DARNER_MENU_PRESET=low\r\nDARNER_MENU_PRESET=low\r\n";
        assert_eq!(auto_status(&lines(auto)), "ALL STILL AS AUTO-DETECT SET THEM");
        let changed = format!("{auto}DARNER_MENU_DLSS=quality\r\n");
        assert_eq!(auto_status(&lines(&changed)), "YOU CHANGED 1 OF THE 2 AUTO-DETECT SETTINGS");
    }

    /// Run again saves at once; UNDO puts back the file's values, its mark and the menu's; BACK
    /// leaves the file as saved.
    #[test]
    fn auto_detect_saves_at_once_and_undo_puts_it_all_back() {
        use crate::rig::AUTO_KEY;
        use crate::settings::{read, saved};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("darner-settings.txt");
        let before = "DARNER_MENU_DLSS=quality\r\nDARNER_MENU_AUTO=tier=3;DARNER_MENU_DLSS=quality\r\nDARNER_EXTRA_SWITCH=keep\r\n";
        std::fs::write(&file, before).unwrap();
        let old = read(&file).unwrap();
        let rec = auto_picks();
        let mut menu = settings_test_menu();
        let (values, started) = (menu.values.clone(), menu.started.clone());

        menu.run_auto_at(&file, &rec);
        let now = read(&file).unwrap();
        for (k, v) in &rec.settings {
            assert_eq!(saved(&now, k), Some(*v), "{k}");
            let i = ITEMS.iter().position(|i| i.var == *k).unwrap();
            assert_eq!((menu.values[i].as_str(), menu.started[i].as_str()), (*v, *v), "{k}");
        }
        assert!(saved(&now, AUTO_KEY).is_some_and(|m| m.starts_with("tier=1;")));
        assert_eq!(saved(&now, "DARNER_EXTRA_SWITCH"), Some("keep"));
        assert!(menu.auto.done.is_some());
        assert!(menu.note.starts_with("SAVED."), "{}", menu.note);
        assert_eq!(menu.auto.status, "ALL STILL AS AUTO-DETECT SET THEM");

        menu.auto.done.as_mut().unwrap().at = AutoDone::UNDO;
        menu.undo_auto_at(&file);
        let back = read(&file).unwrap();
        // (An empty value is NOT SET, as F1 saves it.)
        let set = |lines: &[(String, String)], k: &str| saved(lines, k).filter(|v| !v.is_empty()).map(str::to_owned);
        for (k, _) in &rec.settings {
            assert_eq!(set(&back, k), set(&old, k), "{k}");
        }
        assert_eq!(saved(&back, AUTO_KEY), saved(&old, AUTO_KEY));
        assert_eq!(saved(&back, "DARNER_EXTRA_SWITCH"), Some("keep"));
        assert_eq!((menu.values.clone(), menu.started.clone()), (values, started));
        assert!(menu.auto.done.is_none());

        // BACK: the list goes, the saved picks stay.
        menu.run_auto_at(&file, &rec);
        let saved_text = std::fs::read(&file).unwrap();
        menu.auto_enter();
        assert!(menu.auto.done.is_none());
        assert_eq!(std::fs::read(&file).unwrap(), saved_text);
    }

    #[test]
    fn the_hdr_row_says_what_the_display_can_do() {
        use super::super::hdr::DisplayHdr;
        use super::{COLUMNS, about_hdr};
        for display in [DisplayHdr::On(400), DisplayHdr::On(10000), DisplayHdr::Off, DisplayHdr::Unable] {
            let (lines, _) = about_hdr(display).expect("a line for a display Windows told about");
            for line in lines.map(menu_text) {
                assert!(line.chars().count() <= COLUMNS as usize && drawable(line), "{line}");
            }
        }
        assert_eq!(about_hdr(DisplayHdr::On(400)).unwrap().0[0], "THIS DISPLAY: HDR IS ON IN WINDOWS, PEAK 400 NITS.");
        assert!(about_hdr(DisplayHdr::Unknown).is_none());
    }

    fn settings_test_menu() -> Menu {
        let started = vec![String::new(); ITEMS.len()];
        let mut values = started.clone();
        values[0] = "1".to_owned();
        Menu {
            launched: started.clone(), started, values, at: 0, note: String::new(), changed: true, painted: None,
            buffers: None, failed: false, failed_at: None, imports: Vec::new(), import_at: 0, picking: false,
            binds: None, backbuffer: (0, 0), last_cursor: None, tops: Default::default(), hover_tab: None, preset_pick: None, pill: PillBlend::default(), auto: AutoRun::default(), hits: Default::default(),
        }
    }

    #[test]
    fn failed_settings_replace_keeps_the_previous_file() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("darner-settings.txt");
        let original = b"DARNER_EXTRA_SWITCH=keep\r\n";
        std::fs::write(&file, original).unwrap();
        // Allow ordinary writes. Deny deletion or replacement while this handle is open.
        let shared = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&file)
            .unwrap();

        let mut menu = settings_test_menu();
        assert!(!menu.save_to(&file));
        assert_eq!(menu_text(&menu.note), "COULD NOT SAVE THE SETTINGS FILE");
        assert_ne!(menu.started[0], menu.values[0]);
        assert_eq!(std::fs::read(&file).unwrap(), original);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        drop(shared);
        assert!(menu.save_to(&file));
        assert_eq!(menu.started, menu.values);
        let saved = std::fs::read_to_string(&file).unwrap();
        assert!(saved.contains("DARNER_EXTRA_SWITCH=keep\r\n"));
        assert!(saved.contains(&format!("{}=1\r\n", ITEMS[0].var)));
    }

    #[test]
    fn failed_settings_read_keeps_the_previous_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("darner-settings.txt");
        let original = [0xff];
        std::fs::write(&file, original).unwrap();

        let mut menu = settings_test_menu();
        assert!(!menu.save_to(&file));
        assert_eq!(std::fs::read(&file).unwrap(), original);
    }

    #[test]
    fn reset_settings_reports_errors_and_accepts_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("darner-settings.txt");
        let mut menu = settings_test_menu();
        let workers = ITEMS.iter().position(|item| item.var == PRELOAD_JOBS).unwrap();
        menu.values[workers] = "6".to_owned();
        menu.started[workers] = "6".to_owned();

        menu.reset_at(&file);
        assert_eq!(menu_text(&menu.note), "RESET. PLAY DEFAULTS AT THE NEXT START");
        assert!(menu.save_to(&file));
        assert!(std::fs::read_to_string(&file).unwrap().lines().any(|line| line == "DARNER_PRELOAD_JOBS=0"));

        std::fs::write(&file, b"DARNER_TEST=1\r\n").unwrap();
        menu.reset_at(&file);
        assert_eq!(menu_text(&menu.note), "RESET. PLAY DEFAULTS AT THE NEXT START");
        assert!(!file.exists());

        std::fs::create_dir(&file).unwrap();
        menu.reset_at(&file);
        assert_eq!(menu_text(&menu.note), "COULD NOT RESET THE SETTINGS FILE");
        assert!(file.is_dir());
    }

    #[test]
    fn gray_shadow_lift_is_live_and_saved_as_a_percentage() {
        struct Restore(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                for (key, value) in &self.0 {
                    // SAFETY: restore the two variables changed by this Windows-only test.
                    unsafe {
                        match value {
                            Some(value) => std::env::set_var(key, value),
                            None => std::env::remove_var(key),
                        }
                    }
                }
            }
        }
        // Declared before `_restore`: the variables are put back while it is still held.
        let _env = SETTINGS_FILE_ENV.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = Restore(["DARNER_MENU_FILE", "DARNER_SHADOW_LIFT"].map(|key| (key, std::env::var_os(key))).into());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("darner-settings.txt");
        // SAFETY: the focused test runs serially; Windows serializes environment access.
        unsafe {
            std::env::set_var("DARNER_MENU_FILE", &file);
            std::env::remove_var("DARNER_SHADOW_LIFT");
        }
        let row = ITEMS.iter().position(|i| i.var == "DARNER_SHADOW_LIFT").unwrap();
        let values: Vec<String> = ITEMS.iter().map(|i| get(i.var)).collect();
        let mut menu = Menu { started: values.clone(), launched: values.clone(), values, at: row, note: String::new(), changed: true, painted: None, buffers: None, failed: false, failed_at: None, imports: Vec::new(), import_at: 0, picking: false, binds: None, backbuffer: (0, 0), last_cursor: None, tops: Default::default(), hover_tab: None, preset_pick: None, pill: PillBlend::default(), auto: AutoRun::default(), hits: Default::default() };
        assert_eq!(setting_value(&ITEMS[row], "").1, "0% (OFF)");
        assert!(live(&ITEMS[row]));
        for percent in 1..=10 {
            menu.change_and_save(row, 1);
            // The same value reader feeds every newly recorded composition.
            assert!((crate::compose::shadow_lift() - percent as f32 * 0.03).abs() < 0.000001);
            assert_eq!(menu_text(&menu.note), "SAVED. ON NOW");
            let saved = std::fs::read_to_string(&file).unwrap();
            assert!(saved.lines().any(|line| line == format!("DARNER_SHADOW_LIFT={}", menu.values[row])));
        }
        turn_to(&mut menu, "lighting");
        assert!(menu.lines().iter().any(|line| line.contains("100% (MAX)") && line.contains("LIVE")));
        menu.change_and_save(row, 1);
        assert_eq!(crate::compose::shadow_lift(), 0.0);
        assert!(std::fs::read_to_string(&file).unwrap().contains("DARNER_SHADOW_LIFT=0\r\n"));
        menu.change_and_save(row, -1);
        assert_eq!(crate::compose::shadow_lift(), 0.3);
    }

    /// SHARPEN AMOUNT is on the PICTURE page and live: each value sets what the next DLSS
    /// upscaling reads (`crate::sharpen::strength`) and is saved at once; OFF is 0, and an
    /// unset value shows as OFF.
    #[test]
    fn sharpen_is_live_saved_and_off_by_default() {
        struct Restore(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                for (key, value) in &self.0 {
                    // SAFETY: restore the two variables changed by this Windows-only test.
                    unsafe {
                        match value {
                            Some(value) => std::env::set_var(key, value),
                            None => std::env::remove_var(key),
                        }
                    }
                }
                crate::sharpen::set("0");
            }
        }
        // Declared before `_restore`: the variables are put back while it is still held.
        let _env = test_env_lock();
        let _restore = Restore(["DARNER_MENU_FILE", SHARPEN].map(|key| (key, std::env::var_os(key))).into());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("darner-settings.txt");
        // SAFETY: the variables are changed under the settings-file lock; Windows serializes environment access.
        unsafe {
            std::env::set_var("DARNER_MENU_FILE", &file);
            std::env::remove_var(SHARPEN);
        }
        let row = ITEMS.iter().position(|i| i.var == SHARPEN).unwrap();
        assert_eq!(page_of(SHARPEN), "picture");
        assert_eq!(ITEMS[row].values()[0].0, "0", "the launcher starts with it off");
        assert_eq!(setting_value(&ITEMS[row], "").1, "OFF");
        assert!(live(&ITEMS[row]));
        let values: Vec<String> = ITEMS.iter().map(|i| get(i.var)).collect();
        let mut menu = Menu { started: values.clone(), launched: values.clone(), values, at: row, note: String::new(), changed: true, painted: None, buffers: None, failed: false, failed_at: None, imports: Vec::new(), import_at: 0, picking: false, binds: None, backbuffer: (0, 0), last_cursor: None, tops: Default::default(), hover_tab: None, preset_pick: None, pill: PillBlend::default(), auto: AutoRun::default(), hits: Default::default() };
        turn_to(&mut menu, "picture");
        assert!(menu.rows().contains(&row));
        for (value, expected) in [("0.05", 0.05), ("0.1", 0.1), ("0.15", 0.15), ("0.2", 0.2), ("0.25", 0.25), ("0.3", 0.3), ("0.35", 0.35), ("0.4", 0.4), ("0.45", 0.45), ("0.5", 0.5), ("0.55", 0.55), ("0.6", 0.6), ("0.65", 0.65), ("0.7", 0.7), ("0.75", 0.75), ("0.8", 0.8), ("0.85", 0.85), ("0.9", 0.9), ("0.95", 0.95), ("1", 1.0), ("1.1", 1.1), ("1.2", 1.2), ("1.3", 1.3), ("1.4", 1.4), ("1.5", 1.5), ("1.6", 1.6), ("1.7", 1.7), ("1.8", 1.8), ("1.9", 1.9), ("2", 2.0), ("0", 0.0)] {
            menu.change_and_save(row, 1);
            assert_eq!(menu.values[row], value);
            assert_eq!(crate::sharpen::strength(), expected);
            assert_eq!(std::env::var(SHARPEN).as_deref(), Ok(value));
            assert_eq!(menu_text(&menu.note), "SAVED. ON NOW");
            let saved = std::fs::read_to_string(&file).unwrap();
            assert!(saved.lines().any(|line| line == format!("{SHARPEN}={value}")), "{saved}");
        }
    }

    /// TEXTURE LOD BIAS is on the PICTURE page, live, and off (the title's own) by default; each
    /// of its values names a mode.
    #[test]
    fn texture_lod_bias_is_a_live_picture_row_that_starts_off() {
        let item = ITEMS.iter().find(|i| i.var == MIP_BIAS).unwrap();
        assert_eq!(page_of(MIP_BIAS), "picture");
        assert!(live(item));
        assert_eq!(item.label, "TEXTURE LOD BIAS");
        assert_eq!(item.values[0], ("", "OFF"));
        assert_eq!(shown_value(item, ""), "OFF");
        assert_eq!(item.values.len(), 3 + 17);
        assert_eq!(crate::mip_bias::parse(item.values[1].0), crate::mip_bias::Mode::Auto);
        assert_eq!(crate::mip_bias::parse(item.values[2].0), crate::mip_bias::Mode::AutoSoft);
        let offsets: Vec<f32> = item.values[3..]
            .iter()
            .map(|(v, _)| match crate::mip_bias::parse(v) {
                crate::mip_bias::Mode::Offset(o) => o,
                other => panic!("{v}: {other:?}"),
            })
            .collect();
        assert_eq!(offsets.first(), Some(&-3.0));
        assert_eq!(offsets.last(), Some(&1.0));
        assert!(offsets.windows(2).all(|w| w[1] - w[0] == 0.25));
        assert!(!about_item(MIP_BIAS).iter().all(|l| l.is_empty()));
    }

    /// A mark that lands ends the warm-up; one that cannot (here, beside a
    /// file of the same name) does not: the launcher arms a new warm-up
    /// whenever no mark exists, and a restart without one would come back
    /// here for ever.
    #[test]
    fn a_mark_that_cannot_be_written_does_not_end_the_warm_up() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("a file");
        std::fs::write(&blocked, b"not a folder").unwrap();
        assert!(mark_written(&dir.path().join("warmed").join("mark")));
        assert!(!mark_written(&blocked.join("mark")));
    }

    #[test]
    fn preload_restart_preserves_paths_and_working_directory() {
        // A successful menu restart exits its process. Only the child takes that path.
        const RESULT: &str = "DARNER_TEST_PRELOAD_RESTART_RESULT";
        if std::env::var_os(RESULT).is_some() {
            let mut menu = Menu::new();
            menu.restart(Then::Preload);
            panic!("restart returned: {}", menu.note);
        }
        // Wine's powershell.exe is a stub that runs no script, so the
        // restarted launcher never writes its result.
        if crate::resource::on_wine() {
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let original = tmp.path().join("Launcher 雪");
        let game_dir = tmp.path().join("Game directory");
        std::fs::create_dir(&original).unwrap();
        std::fs::create_dir(&game_dir).unwrap();
        let play = original.join("Player’s launcher.ps1");
        let title = game_dir.join("Player’s game.exe");
        let result = tmp.path().join("result.txt");
        std::fs::write(original.join("launcher.txt"), "").unwrap();
        std::fs::write(
            &play,
            r#"param([string]$Exe)
[IO.File]::WriteAllLines($env:DARNER_TEST_PRELOAD_RESTART_RESULT, [string[]]@(
    $Exe, $env:DARNER_PRELOAD, (Test-Path -LiteralPath '.\launcher.txt')
))
"#,
        )
        .unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(std::thread::current().name().unwrap())
            .current_dir(game_dir)
            .env(RESULT, &result)
            .env("DARNER_MENU_PLAY", play)
            .env("DARNER_MENU_EXE", &title)
            .env("DARNER_MENU_ARGS", "-Exe $env:DARNER_MENU_EXE")
            .env("DARNER_MENU_CWD", original)
            .env_remove("DARNER_PRELOAD")
            .status()
            .unwrap();
        assert!(status.success(), "menu process exited with {status}");
        let began = std::time::Instant::now();
        loop {
            if let Ok(text) = std::fs::read_to_string(&result)
                && text.ends_with('\n')
            {
                assert_eq!(
                    text.lines().collect::<Vec<_>>(),
                    [title.to_str().unwrap(), "1", "True"]
                );
                break;
            }
            assert!(
                began.elapsed() < std::time::Duration::from_secs(30),
                "the restarted launcher did not report"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }


    #[test]
    fn a_change_is_saved_at_once_however_the_game_was_started() {
        let _guard = test_env_lock();
        let home = std::env::temp_dir().join(format!("darner-menu-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        // SAFETY: the other tests that set these take the same lock (`test_env_lock`).
        unsafe {
            std::env::remove_var("DARNER_MENU_FILE");
            std::env::set_var("DARNER_HOME", &home);
        }
        let mut menu = Menu { values: ITEMS.iter().map(|_| String::new()).collect(), started: Vec::new(), launched: Vec::new(), at: 0, note: String::new(), changed: false, painted: None, buffers: None, failed: false, failed_at: None, imports: Vec::new(), import_at: 0, picking: false, binds: None, backbuffer: (0, 0), last_cursor: None, tops: Default::default(), hover_tab: None, preset_pick: None, pill: PillBlend::default(), auto: AutoRun::default(), hits: Default::default() };
        menu.started = menu.values.clone();
        let dlss = ITEMS.iter().position(|i| i.var == "DARNER_MENU_DLSS").expect("in the menu");
        menu.change_and_save(dlss, 1);
        let text = std::fs::read_to_string(home.join("darner-settings.txt")).expect("saved without a save line");
        assert!(text.contains("DARNER_MENU_DLSS=quality"), "{text}");
        assert_eq!(menu_text(&menu.note), "SAVED. APPLIES WHEN DARNER.EXE STARTS THE GAME");
        // A later start may have no NVIDIA files. An unrelated F1 edit must merge with
        // the settings on disk, even if that launcher showed DLSS as off.
        menu.values[dlss] = "off".to_owned();
        let fps = ITEMS.iter().position(|i| i.var == "DARNER_MENU_FPS").expect("in the menu");
        menu.values[fps] = "120".to_owned();
        menu.started = menu.values.clone();
        menu.change_and_save(fps, 1);
        let text = std::fs::read_to_string(home.join("darner-settings.txt")).unwrap();
        assert!(text.lines().any(|line| line == "DARNER_MENU_DLSS=quality"));
        assert!(text.lines().any(|line| line == "DARNER_MENU_FPS=60"));

        // A value set by hand, picked again after a save, is written again as it was.
        let ambient = ITEMS.iter().position(|i| i.var == "DARNER_AMBIENT").expect("in the menu");
        menu.values[ambient] = "constant:0.25".to_owned();
        menu.launched = menu.values.clone();
        menu.started = menu.values.clone();
        menu.change_and_save(ambient, 1);
        menu.change_and_save(ambient, -1);
        let text = std::fs::read_to_string(home.join("darner-settings.txt")).unwrap();
        assert!(text.lines().any(|line| line == "DARNER_AMBIENT=constant:0.25"), "{text}");
        // A launcher's choice back to NOT SET leaves no line of its own.
        let console = ITEMS.iter().position(|i| i.var == CONSOLE).expect("in the menu");
        menu.values[console].clear();
        menu.launched = menu.values.clone();
        menu.started = menu.values.clone();
        menu.change_and_save(console, 1);
        menu.change_and_save(console, -1);
        let text = std::fs::read_to_string(home.join("darner-settings.txt")).unwrap();
        assert!(!text.contains(CONSOLE), "{text}");

        // Every note fits the box and can be drawn.
        for note in [menu_text(&menu.note), "SAVED. ON NOW", "SAVED. APPLIES AT THE NEXT START", "NO FOLDER FOR THE SETTINGS FILE"] {
            assert!(note.len() <= COLUMNS as usize, "{note}");
            assert!(drawable(note), "{note}");
        }
        let _ = std::fs::remove_dir_all(&home);
    }


    #[test]
    fn the_link_is_always_right_under_the_note() {
        let mut menu = Menu { values: ITEMS.iter().map(|_| String::new()).collect(), started: Vec::new(), launched: Vec::new(), at: 0, note: String::new(), changed: false, painted: None, buffers: None, failed: false, failed_at: None, imports: Vec::new(), import_at: 0, picking: false, binds: None, backbuffer: (0, 0), last_cursor: None, tops: Default::default(), hover_tab: None, preset_pick: None, pill: PillBlend::default(), auto: AutoRun::default(), hits: Default::default() };
        menu.started = menu.values.clone();
        for note in ["", "SAVED"] {
            menu.note = note.to_owned();
            for at in 0..ITEMS.len() + ACTIONS.len() {
                menu.at = at;
                let lines = menu.lines();
                assert!(lines.len() >= LINES as usize);
                let n = lines.len();
                assert!(lines[n - 2].starts_with("* = CHANGED") || lines[n - 2] == note, "{}", lines[n - 2]);
                assert_eq!(lines[n - 1], REPO);
                // What a preload costs, and what MFG Unlocker is, is said while it is picked, and only then.
                let about = &lines[n - 5..n - 2];
                if at == ITEMS.len() + PRELOAD {
                    assert_eq!(about, ABOUT_PRELOAD.map(tr));
                } else if at == ITEMS.len() + CLEAR {
                    assert_eq!(about, ABOUT_CLEAR.map(tr));
                } else if at == ITEMS.len() + EXPORT {
                    assert_eq!(about, ABOUT_EXPORT.map(tr));
                } else if at == ITEMS.len() + IMPORT {
                    assert_eq!(about, ABOUT_IMPORT.map(tr));
                } else if at == ITEMS.len() + LOGS {
                    assert_eq!(about, ABOUT_LOGS.map(tr));
                } else if at < ITEMS.len() && ITEMS[at].var == MFG {
                    assert_eq!(about, ABOUT_MFG.map(tr));
                } else if at < ITEMS.len() && ITEMS[at].var == S_RES {
                    assert_eq!(about, ABOUT_S_RES.map(tr));
                } else if at < ITEMS.len() && ITEMS[at].var == FORCE_MFG {
                    assert_eq!(about, ABOUT_FORCE_MFG.map(tr));
                } else if at < ITEMS.len() && ITEMS[at].var == "DARNER_SHADOW_LIFT" {
                    assert_eq!(about, ABOUT_SHADOW_LIFT.map(tr));
                } else if at < ITEMS.len() {
                    // DLSS and FRAME GENERATION may show their own notes instead, HDR
                    // what this PC's display can do.
                    if !matches!(ITEMS[at].var, DLSS | FRAMEGEN | "DARNER_HDR") {
                        assert_eq!(about, about_item(ITEMS[at].var).map(tr));
                    }
                } else if at == ITEMS.len() + SAVE_RESTART {
                    assert_eq!(about, ABOUT_SAVE_RESTART.map(tr));
                } else if at == ITEMS.len() + SAVE_NEXT {
                    assert_eq!(about, ABOUT_SAVE_NEXT.map(tr));
                } else if at == ITEMS.len() + SAVE_QUIT {
                    assert_eq!(about, ABOUT_SAVE_QUIT.map(tr));
                } else if at == ITEMS.len() + RESET {
                    assert_eq!(about, ABOUT_RESET.map(tr));
                } else if at == ITEMS.len() + AUTO {
                    assert_eq!(about, ABOUT_AUTO.map(tr));
                } else {
                    assert_eq!(about, ABOUT_CLOSE.map(tr));
                }
            }
        }
        assert_eq!(tr(ACTIONS[PRELOAD]), "PRELOAD SHADERS (RESTARTS THE GAME)");
        assert!(tr(CONFIRM_PRELOAD).len() <= COLUMNS as usize);
        assert_eq!(tr(ACTIONS[CLEAR]), "CLEAR SHADER CACHE (RESTARTS THE GAME)");
        assert_eq!(tr(ACTIONS[RESET]), "RESET ALL TO PLAY DEFAULTS");
        assert_eq!(tr(ACTIONS[EXPORT]), "EXPORT SAVE (TO SAVES IN THE GAME FOLDER)");
        assert_eq!(tr(ACTIONS[IMPORT]), "IMPORT SAVE (PICK FROM SAVES)");
        assert_eq!(tr(ACTIONS[LOGS]), "ZIP LOGS FOR A BUG REPORT");
        let pick = [PICK_TITLE, PICK_HINT, PICK_HELP, PICK_NONE, PICK_BACK, CONFIRM_IMPORT, "IMPORT FAILED: THAT ZIP IS DAMAGED OR NOT A SAVE"];
        for line in ABOUT_EXPORT.iter().chain(&ABOUT_IMPORT).chain(&ABOUT_PICK).chain(&ABOUT_CLEAR).chain(&ABOUT_LOGS).chain(&pick).chain(&[CONFIRM_CLEAR, ZIPPING_LOGS, ZIPPED_LOGS, NO_LOGS_FOUND, "ZIP FAILED: A LOG OR FOLDER IS GONE"]).map(|line| menu_text(line)) {
            assert!(line.len() <= COLUMNS as usize, "{line}");
            assert!(drawable(line), "{line}");
        }
        assert!(ABOUT_MFG.map(tr).iter().all(|l| l.len() <= COLUMNS as usize));
        assert!(ABOUT_FORCE_MFG.map(tr).iter().all(|l| l.len() <= COLUMNS as usize && drawable(l)));
        for line in ABOUT_NO_DLSS.map(tr) {
            assert!(line.len() <= COLUMNS as usize && drawable(line), "{line}");
        }
        // DLSS download instructions must not depend on the test process environment.
        let dlss = ITEMS.iter().position(|i| i.var == DLSS).expect("in the menu");
        menu.at = dlss;
        menu.values[dlss] = "quality".to_owned();

        let lines = menu.lines_with_streamline(false);
        assert_eq!(&lines[lines.len() - 5..lines.len() - 2], ABOUT_NO_DLSS.map(tr));

        // With the files there, or with DLSS off: what DLSS is.
        let lines = menu.lines_with_streamline(true);
        assert_eq!(&lines[lines.len() - 5..lines.len() - 2], about_item(DLSS).map(tr));

        menu.values[dlss] = "off".to_owned();
        for configured in [false, true] {
            let lines = menu.lines_with_streamline(configured);
            assert_eq!(&lines[lines.len() - 5..lines.len() - 2], about_item(DLSS).map(tr));
        }
        assert_eq!(ITEMS.iter().filter(|i| i.var == MFG).count(), 1);
        // Frame generation turned on in a run started without it (no Streamline in tests): a
        // restart is required, and the menu says so; OFF needs no word.
        for line in ABOUT_FRAMEGEN_RESTART.map(tr) {
            assert!(line.len() <= COLUMNS as usize && drawable(line), "{line}");
        }
        let fg = ITEMS.iter().position(|i| i.var == FRAMEGEN).expect("in the menu");
        menu.at = fg;
        menu.values[fg] = "0".to_owned();
        menu.change(fg, 1);
        assert_eq!(menu.values[fg], "2");
        assert_eq!(menu_text(&menu.note), "RESTART REQUIRED TO ENABLE FRAME GENERATION");
        let lines = menu.lines();
        assert_eq!(&lines[lines.len() - 5..lines.len() - 2], ABOUT_FRAMEGEN_RESTART.map(tr));
        menu.change(fg, -1);
        assert!(menu.note.is_empty());
        let lines = menu.lines();
        assert_eq!(&lines[lines.len() - 5..lines.len() - 2], about_item(FRAMEGEN).map(tr));
    }

    #[test]
    fn the_picture_line_is_the_consoles() {
        let mut menu = Menu { values: ITEMS.iter().map(|_| String::new()).collect(), started: Vec::new(), launched: Vec::new(), at: 0, note: String::new(), changed: false, painted: None, buffers: None, failed: false, failed_at: None, imports: Vec::new(), import_at: 0, picking: false, binds: None, backbuffer: (0, 0), last_cursor: None, tops: Default::default(), hover_tab: None, preset_pick: None, pill: PillBlend::default(), auto: AutoRun::default(), hits: Default::default() };
        menu.started = menu.values.clone();
        let at = |var: &str| ITEMS.iter().position(|i| i.var == var).expect("in the menu");
        let (console, x, s, dlss) = (at(CONSOLE), at(X_RES), at(S_RES), at(DLSS));
        "series-x".clone_into(&mut menu.values[console]);
        // (from the console's row: the list scrolls)
        menu.at = console;
        assert!(menu.rows().contains(&x) && !menu.rows().contains(&s));
        // up from the console: the Series X line, never the hidden one
        assert_eq!(menu.step(-1), x);
        assert!(!menu.rows().contains(&s));
        "series-s".clone_into(&mut menu.values[console]);
        assert!(menu.rows().contains(&s) && !menu.rows().contains(&x));
        // PICTURE SIZE: Series S only, shown and hidden as the console changes
        let out = at(S_OUT);
        assert!(menu.rows().contains(&out));
        "1440".clone_into(&mut menu.values[out]);
        menu.change(out, 1);
        assert_eq!((menu.values[out].as_str(), menu.note.as_str()), ("4k", S_OUT_4K_NOTE));
        menu.change(out, 1);
        assert!(menu.note.is_empty());
        "series-x".clone_into(&mut menu.values[console]);
        assert!(!menu.rows().contains(&out));
        "series-s".clone_into(&mut menu.values[console]);
        assert_eq!(menu.step(-1), s);
        let shown = menu.rows();
        assert_eq!(menu.step(1), shown[shown.iter().position(|&r| r == console).unwrap() + 1]);
        // the size and DLSS's mode follow each other on Series S
        "quality".clone_into(&mut menu.values[dlss]);
        "720".clone_into(&mut menu.values[s]);
        menu.change(s, 1);
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("626", "balanced"));
        menu.change(s, 1);
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("540", "performance"));
        menu.change(dlss, -2);
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("720", "quality"));
        // DLSS off is 720, and 720 leaves it off; another size turns DLSS on at its mode
        menu.change(dlss, -1);
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("720", "off"));
        menu.change(s, -1);
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("360", "ultraperformance"));
        // no DLAA on Series S: no 1080, and the DLSS line goes past DLAA both ways
        assert!(ITEMS[s].values.iter().all(|(v, _)| *v != "1080"));
        menu.change(dlss, 1);
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("720", "off"));
        menu.change(dlss, -1);
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("360", "ultraperformance"));
        // Series X keeps DLAA; picked there, it is 720 at quality once the console is Series S
        "series-x".clone_into(&mut menu.values[console]);
        menu.change(dlss, 1);
        assert_eq!(menu.values[dlss], "dlaa");
        menu.change(console, 1);
        assert_eq!(menu.values[console], "series-s");
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("720", "quality"));
        "off".clone_into(&mut menu.values[dlss]);
        "626".clone_into(&mut menu.values[s]);
        menu.change(s, -1);
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("720", "off"));
        menu.change(s, 2);
        assert_eq!((menu.values[s].as_str(), menu.values[dlss].as_str()), ("540", "performance"));
        menu.at = s;
        assert_eq!(&menu.lines()[menu.lines().len() - 5..menu.lines().len() - 2], ABOUT_S_RES.map(tr));
        for line in ABOUT_S_RES.map(tr) {
            assert!(line.len() <= COLUMNS as usize && drawable(line), "{line}");
        }
    }

    #[test]
    fn series_s_resolution_row_follows_the_selected_output() {
        let mut menu = settings_test_menu();
        let at = |var| ITEMS.iter().position(|item| item.var == var).unwrap();
        let row = at(S_RES);
        menu.at = row;
        menu.values[at(CONSOLE)] = "series-s".into();
        for (picture, size, mode, provider, sdk, expected) in [
            ("", "540", "performance", "auto", true, "960X540"),
            ("1440", "720", "quality", "auto", true, "PERFORMANCE (1280X720)"),
            ("1440", "626", "balanced", "auto", true, "PERFORMANCE (1280X720)"),
            ("1440", "540", "performance", "auto", true, "PERFORMANCE (1280X720)"),
            ("1440", "360", "ultraperformance", "auto", true, "ULTRA PERFORMANCE (853X480)"),
            ("4k", "360", "ultraperformance", "auto", true, "ULTRA PERFORMANCE (1280X720)"),
            ("4k", "720", "quality", "auto", true, "ULTRA PERFORMANCE (1280X720)"),
            ("4k", "626", "balanced", "auto", true, "ULTRA PERFORMANCE (1280X720)"),
            ("4k", "540", "performance", "auto", true, "ULTRA PERFORMANCE (1280X720)"),
            ("4k", "720", "off", "auto", true, "1280X720 (THE GAME)"),
            ("4k", "360", "ultraperformance", "auto", false, "ULTRA PERFORMANCE"),
            ("4k", "540", "performance", "fsr4", true, "PERFORMANCE"),
            ("4k", "720", "off", "fsr4", false, "QUALITY"),
            ("4k", "custom", "quality", "auto", true, "CUSTOM"),
        ] {
            for (var, value) in [(S_OUT, picture), (S_RES, size), (DLSS, mode), ("DARNER_MENU_FG_TYPE", provider)] {
                menu.values[at(var)] = value.into();
            }
            let view = menu.view_with(sdk, || crate::hwrt::Mode::Off);
            let Some(Row::Setting { var: S_RES, value, detail, .. }) = view.picked.and_then(|i| view.rows.get(i)) else {
                panic!("the selected row must be the Series S resolution");
            };
            assert_eq!(value, expected, "{picture} / {size} / {provider} / {sdk}");
            if !matches!(picture, "1440" | "4k") || !sdk || provider == "fsr4" || mode == "off" || size == "custom" {
                assert_eq!(detail, &None);
            }
            assert_eq!(menu.value(DLSS), mode);
            assert_eq!(menu.value(S_RES), size);
        }
    }

    #[test]
    fn changing_series_s_resolution_can_keep_the_same_dlss_target() {
        let mut menu = settings_test_menu();
        let at = |var| ITEMS.iter().position(|item| item.var == var).unwrap();
        let resolution = at(S_RES);
        let dlss = at(DLSS);
        for (var, value) in [(CONSOLE, "series-s"), (S_OUT, "4k"), (S_RES, "720"), (DLSS, "quality")] {
            menu.values[at(var)] = value.into();
        }
        for (saved, detail) in [
            ("quality", "SELECTED DLSS MODE: QUALITY"),
            ("balanced", "SELECTED DLSS MODE: BALANCED"),
            ("performance", "SELECTED DLSS MODE: PERFORMANCE"),
            ("ultraperformance", "SELECTED DLSS MODE: ULTRA PERFORMANCE"),
        ] {
            menu.at = resolution;
            let view = menu.view_with(true, || crate::hwrt::Mode::Off);
            assert!(matches!(view.picked.and_then(|i| view.rows.get(i)),
                Some(Row::Setting { var: S_RES, value, detail: Some(picked), .. })
                    if value == "ULTRA PERFORMANCE (1280X720)" && picked == detail));
            menu.at = dlss;
            let view = menu.view_with(true, || crate::hwrt::Mode::Off);
            assert!(matches!(view.picked.and_then(|i| view.rows.get(i)),
                Some(Row::Setting { var: DLSS, value, detail: None, .. })
                    if value == &shown_value(&ITEMS[dlss], saved)));
            assert!(view.rows.iter().any(|row| matches!(row,
                Row::Setting { var: S_RES, value, .. } if value == "ULTRA PERFORMANCE (1280X720)")));
            menu.change(resolution, 1);
        }
    }

    #[test]
    fn key_bindings_are_shown_and_written() {
        let text = "# keys\r\nSensitivity = 0.135\r\nRT = Mouse1\r\nY = F # car\r\nY = G\r\n";
        let edited = binds::edited(text, "Y", "E");
        assert_eq!(edited, "# keys\r\nSensitivity = 0.135\r\nRT = Mouse1\r\nY = E\r\n");
        assert!(binds::edited("A = Shift\n", "LB", "Tab").ends_with("LB = Tab\n"));
        let b = binds::Binds::of(&edited);
        assert_eq!((b.value("rt").as_str(), b.value("Y").as_str(), b.value("LB").as_str()), ("MOUSE1", "E", ""));
        assert_eq!((binds::name(b'W'), binds::name(1), binds::name(0xA2)), ("W".to_owned(), "Mouse1".to_owned(), "0xA2".to_owned()));
        let mut menu = Menu { values: ITEMS.iter().map(|_| String::new()).collect(), started: Vec::new(), launched: Vec::new(), at: 0, note: String::new(), changed: false, painted: None, buffers: None, failed: false, failed_at: None, imports: Vec::new(), import_at: 0, picking: false, binds: Some(b), backbuffer: (0, 0), last_cursor: None, tops: Default::default(), hover_tab: None, preset_pick: None, pill: PillBlend::default(), auto: AutoRun::default(), hits: Default::default() };
        menu.started = menu.values.clone();
        let mut fixed = [BINDS_TITLE, BINDS_HINT, BINDS_HELP, BINDS_BACK, BINDS_OFF, BINDS_LOST, "COULD NOT SAVE BINDINGS.INI", "MOUSE SENSITIVITY: 0.150"].map(|line| menu_text(line).to_owned()).to_vec();
        fixed.extend(binds::ROWS.iter().map(|(_, l)| format!("PRESS A KEY OR MOUSE BUTTON: {}", tr(l))));
        let mut measure = Measure::new();
        for at in 0..=binds::ROWS.len() {
            menu.binds.as_mut().expect("shown").at = at;
            let lines = menu.lines();
            assert_eq!(lines.len(), 3 + ROWS + 1 + 3 + 2);
            assert_eq!(&lines[lines.len() - 5..lines.len() - 2], ABOUT_BINDS.map(tr));
            assert!(lines.iter().any(|l| l.starts_with('>')));
            fixed.extend(lines);
            // The list fits its box at every scale, whichever line is picked.
            let view = menu.view();
            assert_eq!(view.picked.map(|i| menu.visible_layout().1[i]), Some(at));
            for pct in SCALES {
                assert_fits(&view, &Layout::new(pct), &mut measure);
            }
        }
        for line in fixed.iter().map(String::as_str).chain(ABOUT_BINDS.map(tr)) {
            assert!(line.len() <= COLUMNS as usize, "{line}");
            assert!(drawable(line), "{line}");
        }
    }

    /// A wait for a key ends when another program comes in front, before any key is asked
    /// for: what is typed there is not bound, and the wait does not go on once we are back.
    #[test]
    fn a_wait_for_a_key_ends_when_the_window_is_not_in_front() {
        let pressed = |vk: usize| {
            let mut down = [false; 256];
            down[vk] = true;
            down
        };
        let mut b = binds::Binds::of("Y = F\n");
        // not waiting: nothing, in front or not, and no key is asked for
        assert_eq!(b.heard_from(false, || panic!("keys asked for with no wait")), binds::Heard::Nothing);
        // waiting and in front: Esc and F1 are not bound, the first other key is
        b.waiting = Some([false; 256]);
        assert_eq!(b.heard_from(true, || [false; 256]), binds::Heard::Nothing);
        assert_eq!(b.heard_from(true, || pressed(0x1B)), binds::Heard::Nothing);
        assert!(b.waiting.is_some());
        assert_eq!(b.heard_from(true, || pressed(usize::from(b'E'))), binds::Heard::Key(b'E'));
        assert!(b.waiting.is_none());
        // waiting, and another program in front: over, with no key asked for
        b.waiting = Some([false; 256]);
        assert_eq!(b.heard_from(false, || panic!("keys asked for while not in front")), binds::Heard::Lost);
        assert!(b.waiting.is_none(), "the wait went on");
        // back in front: a key pressed now is not bound
        assert_eq!(b.heard_from(true, || panic!("keys asked for after the wait ended")), binds::Heard::Nothing);
        assert_eq!(b.value("Y"), "F");
    }

    #[test]
    fn a_preset_sets_its_rows_and_a_row_changed_after_makes_it_custom() {
        let mut menu = blank_menu();
        let at = |var: &str| ITEMS.iter().position(|i| i.var == var).expect("in the menu");
        let (preset, console, x, s, dlss, rt) = (at(PRESET), at(CONSOLE), at(X_RES), at(S_RES), at(DLSS), at(RT));
        // At the very top, then the resolution, then the console.
        assert_eq!((preset, x, s, console), (0, 2, 3, 4));
        "custom".clone_into(&mut menu.values[preset]);
        // Left and right only pick: nothing is set until Enter.
        let before = menu.values.clone();
        menu.change(preset, 1);
        assert_eq!((menu.preset_pick.as_deref(), menu.note.as_str()), (Some("ultra"), PRESET_ASK));
        assert_eq!(menu.values, before);
        assert!(menu.apply_picked_preset() && !menu.apply_picked_preset());
        assert_eq!(menu.values[preset], "ultra");
        assert_eq!((menu.values[console].as_str(), menu.values[s].as_str(), menu.values[dlss].as_str(), menu.values[rt].as_str()), ("series-s", "540", "performance", "off"));
        // PRESETS stops at its ends: left from CUSTOM is not MAX (it was, and one stray
        // press set 4K with hardware ray tracing).
        menu.change(preset, -2);
        assert_eq!(menu.preset_pick, None);
        menu.change(preset, -1);
        assert_eq!(menu.preset_pick.as_deref(), Some("custom"));
        menu.change(preset, -1);
        assert_eq!(menu.preset_pick.as_deref(), Some("custom"));
        // back on the applied one: nothing left to apply
        menu.change(preset, 1);
        assert_eq!((menu.preset_pick.as_deref(), menu.values[preset].as_str()), (None, "ultra"));
        menu.change(preset, 5);
        assert_eq!(menu.preset_pick.as_deref(), Some("max"));
        menu.change(preset, 1);
        assert_eq!((menu.preset_pick.as_deref(), menu.values[x].as_str() == "4k"), (Some("max"), false));
        assert!(menu.apply_picked_preset());
        assert_eq!(menu.values[preset], "max");
        assert_eq!((menu.values[console].as_str(), menu.values[x].as_str(), menu.values[dlss].as_str(), menu.values[rt].as_str()), ("series-x", "4k", "dlaa", "hardware"));
        // every preset names only rows of the menu, and each of its values is listed there
        for (name, rows) in PRESETS {
            assert!(ITEMS[preset].values.iter().any(|(v, _)| v == name), "{name}");
            for (var, value) in *rows {
                assert!(PRESET_ROWS.contains(var), "{name} {var}");
                assert!(ITEMS[at(var)].values.iter().any(|(v, _)| v == value), "{name} {var}={value}");
            }
        }
        menu.change(rt, -1);
        assert_eq!((menu.values[rt].as_str(), menu.values[preset].as_str()), ("software", "custom"));
    }

    /// `DARNER_MENU_SHOT=<folder>`: the menu's picture, page by page, as PPM files there, at
    /// the scale of a picture `DARNER_MENU_SHOT_HEIGHT` lines high (1080 without it); also
    /// the key bindings, the list of saves and the frame-rate line.
    #[test]
    #[ignore = "writes pictures; run with DARNER_MENU_SHOT"]
    fn menu_pictures() {
        let Some(dir) = std::env::var_os("DARNER_MENU_SHOT") else { return };
        // In the language `DARNER_MENU_LANGUAGE` names (the system's without it).
        darner_core::i18n::initialize(None);
        let dir = std::path::Path::new(&dir);
        let height = std::env::var("DARNER_MENU_SHOT_HEIGHT").ok().and_then(|v| v.parse().ok()).unwrap_or(1080);
        let layout = Layout::new(ui_scale(height));
        let shot = |name: &str, canvas: &Canvas, (w, h): (u32, u32)| {
            let pitch = canvas.width as usize * 4;
            let picture = canvas.pack(DXGI_FORMAT_R8G8B8A8_UNORM, pitch).expect("packed");
            let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
            for y in 0..h as usize {
                for x in 0..w as usize {
                    ppm.extend_from_slice(&picture[y * pitch + x * 4..y * pitch + x * 4 + 3]);
                }
            }
            std::fs::write(dir.join(format!("{name}.ppm")), ppm).unwrap();
        };
        let mut menu = blank_menu();
        let page = ITEMS.iter().position(|i| i.var == PAGE).unwrap();
        for (n, (value, _)) in ITEMS[page].values.iter().enumerate() {
            (*value).clone_into(&mut menu.values[page]);
            menu.at = if n == 0 { 0 } else { page };
            shot(&format!("menu-{n}-{value}"), &render(&menu.view(), &layout).expect("a picture"), (layout.width, layout.height));
        }
        // A changed row and a live one, then the two lists.
        turn_to(&mut menu, "lighting");
        menu.at = ITEMS.iter().position(|i| i.var == "DARNER_SHADOW_LIFT").unwrap();
        "0.3".clone_into(&mut menu.values[menu.at]);
        menu.note = "SAVED. ON NOW".to_owned();
        shot("menu-changed", &render(&menu.view(), &layout).expect("a picture"), (layout.width, layout.height));
        menu.note.clear();
        menu.binds = Some(binds::Binds::of("MoveUp = W\nRT = Mouse1\nSensitivity = 0.135\n"));
        shot("menu-bindings", &render(&menu.view(), &layout).expect("a picture"), (layout.width, layout.height));
        menu.binds = None;
        menu.picking = true;
        shot("menu-saves-none", &render(&menu.view(), &layout).expect("a picture"), (layout.width, layout.height));
        menu.imports = vec!["save 2026-11-27 23-45-10.zip".to_owned(), "my save.zip".to_owned()];
        shot("menu-saves", &render(&menu.view(), &layout).expect("a picture"), (layout.width, layout.height));
        let (pill, size) = render_pill("FPS: 27.5  FG: 55.0", &layout).expect("a picture");
        shot("fps-line", &pill, size);
    }

    /// `DARNER_MENU_SHOT=<folder>`: the TOOLS page with AUTO-DETECT: RUN AGAIN picked, then the
    /// list of changes after running it over a settings file of the player's own picks (the
    /// rows that apply at once are left out of the picks, as in `auto_picks`).
    #[test]
    #[ignore = "writes pictures; run with DARNER_MENU_SHOT"]
    fn auto_detect_pictures() {
        let Some(dir) = std::env::var_os("DARNER_MENU_SHOT") else { return };
        // In the language `DARNER_MENU_LANGUAGE` names (the system's without it).
        darner_core::i18n::initialize(None);
        let dir = std::path::Path::new(&dir);
        let height = std::env::var("DARNER_MENU_SHOT_HEIGHT").ok().and_then(|v| v.parse().ok()).unwrap_or(1080);
        let layout = Layout::new(ui_scale(height));
        let shot = |name: &str, menu: &Menu| {
            let canvas = render(&menu.view(), &layout).expect("a picture");
            let (w, h) = (layout.width, layout.height);
            let pitch = canvas.width as usize * 4;
            let picture = canvas.pack(DXGI_FORMAT_R8G8B8A8_UNORM, pitch).expect("packed");
            let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
            for y in 0..h as usize {
                for x in 0..w as usize {
                    ppm.extend_from_slice(&picture[y * pitch + x * 4..y * pitch + x * 4 + 3]);
                }
            }
            std::fs::write(dir.join(format!("{name}.ppm")), ppm).unwrap();
        };
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("darner-settings.txt");
        let text = format!("{DLSS}=quality\r\n{RT}=software\r\n{S_RES}=720\r\n");
        std::fs::write(&file, text).unwrap();
        let mut menu = blank_menu();
        for (var, value) in [(DLSS, "quality"), (RT, "software"), (S_RES, "720")] {
            let i = ITEMS.iter().position(|i| i.var == var).unwrap();
            value.clone_into(&mut menu.values[i]);
            value.clone_into(&mut menu.started[i]);
        }
        turn_to(&mut menu, "tools");
        menu.at = ITEMS.len() + AUTO;
        shot("auto-0-tools", &menu);
        menu.run_auto_at(&file, &auto_picks());
        shot("auto-1-changes", &menu);
        let done = menu.auto.done.as_ref().expect("the list");
        for row in 0..done.len() {
            eprintln!("{}", done.line(row).0);
        }
    }

    /// A pick that shows the same value as the row has now (unset and the empty pick both read
    /// OFF) is not a change: not listed, counted or undone.
    #[test]
    fn a_pick_that_shows_the_same_is_not_a_change() {
        use crate::rig::{Change, Origin, Written};
        assert!(crate::rig::changes(&[], &[("DARNER_PAINTED_EVERY", "")]).is_empty());
        let painted = Change { key: "DARNER_PAINTED_EVERY", old: None, was: Origin::Unset, new: "" };
        let dlss = Change { key: DLSS, old: Some("quality".to_owned()), was: Origin::Player, new: "performance" };
        let written = Written { written: Vec::new(), kept: Vec::new(), changes: vec![painted, dlss.clone()], mark_before: None };
        let done = AutoDone::new(&auto_picks(), &written, Vec::new(), Vec::new());
        assert_eq!(done.changes, vec![dlss]);
        assert_eq!(done.undo.file, vec![(DLSS, "quality".to_owned()), (crate::rig::AUTO_KEY, String::new())]);
        assert_eq!(done.len(), 4);
    }

    #[test]
    fn values_cycle_both_ways() {
        let mut menu = Menu { values: ITEMS.iter().map(|i| i.values[0].0.to_owned()).collect(), started: Vec::new(), launched: Vec::new(), at: 0, note: String::new(), changed: false, painted: None, buffers: None, failed: false, failed_at: None, imports: Vec::new(), import_at: 0, picking: false, binds: None, backbuffer: (0, 0), last_cursor: None, tops: Default::default(), hover_tab: None, preset_pick: None, pill: PillBlend::default(), auto: AutoRun::default(), hits: Default::default() };
        menu.started = menu.values.clone();
        // (Not PRESETS, the row at 0: that one stops at its ends.)
        let row = ITEMS.iter().position(|i| i.var == "DARNER_PANEL_SEE").expect("in the menu");
        let n = ITEMS[row].values.len();
        for _ in 0..n {
            menu.change(row, 1);
        }
        assert_eq!(menu.values[row], ITEMS[row].values[0].0);
        menu.change(row, -1);
        assert_eq!(menu.values[row], ITEMS[row].values[n - 1].0);
    }

    #[test]
    fn a_value_set_by_hand_stays_in_the_cycle_both_ways() {
        let mut menu = Menu { values: ITEMS.iter().map(|_| String::new()).collect(), started: Vec::new(), launched: Vec::new(), at: 0, note: String::new(), changed: false, painted: None, buffers: None, failed: false, failed_at: None, imports: Vec::new(), import_at: 0, picking: false, binds: None, backbuffer: (0, 0), last_cursor: None, tops: Default::default(), hover_tab: None, preset_pick: None, pill: PillBlend::default(), auto: AutoRun::default(), hits: Default::default() };
        let ambient = ITEMS.iter().position(|i| i.var == "DARNER_AMBIENT").expect("in the menu");
        let listed = ITEMS[ambient].values;
        for own in ["1.5", "constant:0.25"] {
            own.clone_into(&mut menu.values[ambient]);
            menu.launched = menu.values.clone();
            for step in [1, -1] {
                let mut seen = Vec::new();
                for _ in 0..=listed.len() {
                    menu.change(ambient, step);
                    seen.push(menu.values[ambient].clone());
                }
                let mut round: Vec<&str> = listed.iter().map(|(v, _)| *v).collect();
                if step < 0 {
                    round.reverse();
                }
                round.push(own);
                assert_eq!(seen, round, "step {step}");
            }
        }
    }

    #[test]
    fn vehicle_auto_center_zero_is_normalized_to_off() {
        let item = ITEMS.iter().find(|i| i.var == "DARNER_VEHICLE_AUTO_CENTER").expect("in the menu");
        assert_eq!(setting_value(item, "").1, "OFF");
        assert_eq!(setting_value(item, "1").1, "ON");
        // SAFETY: isolated env var check inside menu unit tests.
        let prev = std::env::var_os("DARNER_VEHICLE_AUTO_CENTER");
        unsafe { std::env::set_var("DARNER_VEHICLE_AUTO_CENTER", "0") };
        let menu = Menu::new();
        let idx = ITEMS.iter().position(|i| i.var == "DARNER_VEHICLE_AUTO_CENTER").unwrap();
        assert_eq!(menu.values[idx], "");
        assert_eq!(menu.started[idx], "");
        assert_eq!(setting_value(item, &menu.values[idx]).1, "OFF");
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARNER_VEHICLE_AUTO_CENTER", v),
                None => std::env::remove_var("DARNER_VEHICLE_AUTO_CENTER"),
            }
        }
    }

    #[test]
    fn a_shared_save_name_is_shown_in_letters_the_menu_has() {
        let names = vec!["save 2026-11-27 23-45-10.zip".to_owned(), "my save ~ 100% [\u{e9}] and a very long name that goes on and on.zip".to_owned()];
        let mut menu = Menu { values: ITEMS.iter().map(|_| String::new()).collect(), started: Vec::new(), launched: Vec::new(), at: ITEMS.len() + IMPORT, note: String::new(), changed: false, painted: None, buffers: None, failed: false, failed_at: None, imports: names, import_at: 0, picking: true, binds: None, backbuffer: (0, 0), last_cursor: None, tops: Default::default(), hover_tab: None, preset_pick: None, pill: PillBlend::default(), auto: AutoRun::default(), hits: Default::default() };
        menu.started = menu.values.clone();
        let check = |menu: &Menu| {
            let lines = menu.lines();
            assert_eq!(lines.len(), LINES as usize);
            assert_eq!(lines[lines.len() - 1], REPO);
            assert_eq!(&lines[lines.len() - 5..lines.len() - 2], ABOUT_PICK.map(tr));
            for line in &lines {
                assert!(line.len() <= COLUMNS as usize, "{line}");
                assert!(drawable(line), "{line}");
            }
            // The list fits its box at every scale, the longest name too.
            let mut measure = Measure::new();
            let view = menu.view();
            assert_eq!(view.first_slot() + view.rows.len(), (menu.imports.len() + 1 + view.first_slot()).min(ROWS));
            for pct in SCALES {
                assert_fits(&view, &Layout::new(pct), &mut measure);
            }
            lines
        };
        let lines = check(&menu);
        assert!(lines.iter().any(|l| l == "> SAVE 2026-11-27 23-45-10.ZIP"), "{lines:?}");
        assert!(lines.iter().any(|l| l == &format!("  {}", tr(PICK_BACK))), "{lines:?}");
        menu.import_at = 1;
        check(&menu);
        menu.import_at = 2;
        assert!(check(&menu).iter().any(|l| l == &format!("> {}", tr(PICK_BACK))));
        // Many saves: the list scrolls and the box keeps its size.
        menu.imports = (0..50).map(|i| format!("save {i}.zip")).collect();
        for at in [0, 25, 49, 50] {
            menu.import_at = at;
            let lines = check(&menu);
            let picked = if at == 50 { format!("> {}", tr(PICK_BACK)) } else { format!("> SAVE {at}.ZIP") };
            assert!(lines.contains(&picked), "{at}: {lines:?}");
        }
        menu.imports.clear();
        menu.import_at = 0;
        let lines = check(&menu);
        assert!(lines.iter().any(|l| l == &format!("  {}", tr(PICK_NONE))));
        assert!(lines.iter().any(|l| l == &format!("> {}", tr(PICK_BACK))));
    }

    #[test]
    fn a_restart_asks_its_start_for_what_it_was_picked_for() {
        assert_eq!(Then::Play.switch(), "");
        assert_eq!(Then::Preload.switch(), "$env:DARNER_PRELOAD='1'; ");
        assert_eq!(Then::ClearShaders.switch(), "$env:DARNER_CLEAR_SHADERS='1'; ");
    }

    fn blank_menu() -> Menu {
        let values: Vec<String> = ITEMS.iter().map(|i| i.values[0].0.to_owned()).collect();
        Menu {
            started: values.clone(),
            launched: values.clone(),
            values,
            at: 0,
            note: String::new(),
            changed: false,
            painted: None,
            buffers: None,
            failed: false,
            failed_at: None,
            imports: Vec::new(),
            import_at: 0,
            picking: false,
            binds: None,
            backbuffer: (1920, 1080),
            last_cursor: None, tops: Default::default(), hover_tab: None, preset_pick: None, pill: PillBlend::default(), auto: AutoRun::default(), hits: Default::default(),
        }
    }

    #[test]
    fn ray_tracing_row_shows_the_running_mode_alongside_the_saved_or_pending_choice() {
        use crate::hwrt::Mode;

        let mut menu = blank_menu();
        let row = ITEMS.iter().position(|item| item.var == RT).unwrap();
        menu.at = row;
        "software".clone_into(&mut menu.started[row]);
        "software".clone_into(&mut menu.launched[row]);
        let mut measure = Measure::new();
        for (choice, running, expected, mark) in [
            ("software", Mode::Hardware, "SOFTWARE (SLOW) (NOW: HARDWARE)", ""),
            ("software", Mode::Software, "SOFTWARE (SLOW)", ""),
            ("off", Mode::Hardware, "OFF (NOW: HARDWARE)", "*"),
            ("hardware", Mode::Off, "HARDWARE (NOW: OFF)", "*"),
            ("hardware", Mode::Software, "HARDWARE (NOW: SOFTWARE)", "*"),
        ] {
            choice.clone_into(&mut menu.values[row]);
            let view = menu.view_with(false, || running);
            assert!(matches!(
                &view.rows[view.picked.unwrap()],
                Row::Setting { label: "menu.setting.ray_tracing", value, mark: shown_mark, .. }
                    if value == expected && *shown_mark == mark
            ));
            assert_eq!(menu.value(RT), choice);
            for scale in SCALES {
                assert_fits(&view, &Layout::new(scale), &mut measure);
            }
        }
    }

    /// The middle of `row` as the menu's picture draws it in a 1920x1080 picture, in the
    /// picture's pixels; with `back`, on its left arrow (a setting stepped back).
    fn point_of(menu: &Menu, row: usize, back: bool) -> (u32, u32) {
        let (w, h) = (1920, 1080);
        let layout = Layout::new(ui_scale(h));
        let (_, hits) = render_hits(&menu.view(), &layout).expect("a picture");
        let (_, visible) = menu.visible_layout();
        let at = visible.iter().position(|&r| r == row).expect("shown");
        let (_, r, arrow) = hits.rows.iter().find(|(i, ..)| *i == at).expect("drawn");
        let (box_x, box_y, ..) = layout.placed((w, h));
        let x = match (back, arrow) {
            (true, Some((left, right))) => (left + right) / 2,
            _ => (r[0] + r[2]) / 2,
        };
        (box_x + x, box_y + (r[1] + r[3]) / 2)
    }

    /// The hit a click on `row` makes, stepping it `step`.
    fn hit(row: usize, step: isize) -> Option<BoxHit> {
        Some(BoxHit { row, step, tab: None, tab_hit: None })
    }

    fn with_temp_settings_file<F: FnOnce(&std::path::Path)>(f: F) {
        let _guard = test_env_lock();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("darner-settings.txt");
        let prev_file = std::env::var_os("DARNER_MENU_FILE");
        let prev_home = std::env::var_os("DARNER_HOME");
        // SAFETY: serialized via `test_env_lock()`.
        unsafe {
            std::env::set_var("DARNER_MENU_FILE", &file);
            std::env::remove_var("DARNER_HOME");
        }
        f(&file);
        // SAFETY: serialized via `test_env_lock()`.
        unsafe {
            match prev_file {
                Some(v) => std::env::set_var("DARNER_MENU_FILE", v),
                None => std::env::remove_var("DARNER_MENU_FILE"),
            }
            match prev_home {
                Some(v) => std::env::set_var("DARNER_HOME", v),
                None => std::env::remove_var("DARNER_HOME"),
            }
        }
    }

    #[test]
    fn client_to_backbuffer_maps_and_rejects_out_of_bounds() {
        assert_eq!(client_to_backbuffer(0, 0, 1280, 720, 1920, 1080), Some((0, 0)));
        assert_eq!(client_to_backbuffer(640, 360, 1280, 720, 1920, 1080), Some((960, 540)));
        assert_eq!(client_to_backbuffer(1279, 719, 1280, 720, 1920, 1080), Some((1918, 1078)));
        assert_eq!(client_to_backbuffer(-1, 10, 1280, 720, 1920, 1080), None);
        assert_eq!(client_to_backbuffer(1280, 10, 1280, 720, 1920, 1080), None);
        assert_eq!(client_to_backbuffer(10, 720, 1280, 720, 1920, 1080), None);
        assert_eq!(client_to_backbuffer(0, 0, 0, 720, 1920, 1080), None);
        assert_eq!(client_to_backbuffer(0, 0, 1280, 720, 0, 1080), None);
    }

    #[test]
    fn hit_test_finds_rows_tabs_and_buttons_where_they_are_drawn() {
        let mut menu = blank_menu();
        let (w, h) = (1920, 1080);
        // Outside the box, and on its title: nothing.
        let layout = menu.layout();
        let (box_x, box_y, box_w, box_h) = layout.placed((w, h));
        assert_eq!((box_w, box_h), (layout.width, layout.height));
        assert_eq!(menu.hit_test((box_x - 1, box_y + 10)), None);
        assert_eq!(menu.hit_test((box_x + 2, box_y + 2)), None);
        assert_eq!(menu.hit_test((box_x + box_w / 2, box_y + (44.0 * layout.k()) as u32)), None);

        // The Series X picture row is shown and the Series S one left out, and the other way
        // round; a click on a value's left arrow steps it back, anywhere else on its row on.
        let console_idx = ITEMS.iter().position(|i| i.var == CONSOLE).unwrap();
        let x_idx = ITEMS.iter().position(|i| i.var == X_RES).unwrap();
        let s_idx = ITEMS.iter().position(|i| i.var == S_RES).unwrap();
        "series-x".clone_into(&mut menu.values[console_idx]);
        menu.at = x_idx;
        assert!(!menu.visible_layout().1.contains(&s_idx));
        assert_eq!(menu.hit_test(point_of(&menu, x_idx, true)), hit(x_idx, -1));
        assert_eq!(menu.hit_test(point_of(&menu, x_idx, false)), hit(x_idx, 1));
        "series-s".clone_into(&mut menu.values[console_idx]);
        menu.at = s_idx;
        assert!(!menu.visible_layout().1.contains(&x_idx));
        assert_eq!(menu.hit_test(point_of(&menu, s_idx, true)), hit(s_idx, -1));

        // Each tab turns to its page; Q and E to the page before and after.
        let page = ITEMS.iter().position(|i| i.var == PAGE).unwrap();
        let (_, hits) = render_hits(&menu.view(), &layout).unwrap();
        assert_eq!(hits.tabs.len(), TABS.len() + 2);
        let tabs: Vec<usize> = hits.tabs.iter().map(|(t, _)| *t).collect();
        assert_eq!(&tabs[..2], &[TABS.len() - 1, 1]);
        for (tab_hit, (tab, r)) in hits.tabs.iter().enumerate() {
            let at = (box_x + (r[0] + r[2]) / 2, box_y + (r[1] + r[3]) / 2);
            assert_eq!(
                menu.hit_test(at),
                Some(BoxHit {
                    row: page,
                    step: 0,
                    tab: Some(*tab),
                    tab_hit: Some(tab_hit),
                })
            );
        }

        // On a page longer than the list, a button picked (as the mouse over it picks it)
        // leaves the list where it was: at its top on a page just turned to.
        for (value, _) in ITEMS[page].values {
            turn_to(&mut menu, value);
            menu.at = ITEMS.len() + CLOSE;
            let (list, first, visible) = menu.main_window();
            if list.len() > ROWS {
                assert_eq!(first, 0, "{value}");
                assert_eq!(menu.hit_test(point_of(&menu, visible[1], false)).map(|h| h.row), Some(visible[1]));
            }
        }
    }

    /// Turns `menu` to page `name` (the PAGE row's value).
    fn turn_to(menu: &mut Menu, name: &str) {
        let page = ITEMS.iter().position(|i| i.var == PAGE).unwrap();
        name.clone_into(&mut menu.values[page]);
    }

    #[test]
    fn hover_updates_selection_only_when_cursor_moves() {
        let mut menu = blank_menu();
        let shown = menu.main_visible_rows();
        let target = shown[3];
        let pos = point_of(&menu, target, false);
        // First movement onto the row picks it.
        menu.handle_hover(Some(pos));
        assert_eq!(menu.at, target);
        assert!(menu.changed);

        // Stationary cursor must NOT override keyboard Up/Down.
        menu.changed = false;
        menu.at = menu.step(1);
        let next = menu.at;
        assert_ne!(next, target);
        menu.handle_hover(Some(pos));
        assert_eq!(menu.at, next);
        assert!(!menu.changed);

        // Moving within the same button preserves CONFIRM_PRELOAD; moving to another clears it.
        turn_to(&mut menu, "tools");
        menu.at = ITEMS.len() + PRELOAD;
        let pos_a = point_of(&menu, ITEMS.len() + PRELOAD, false);
        let pos_b = (pos_a.0 + 5, pos_a.1);
        menu.last_cursor = Some(pos_a);
        menu.note = CONFIRM_PRELOAD.to_owned();
        menu.handle_hover(Some(pos_b));
        assert_eq!(menu.at, ITEMS.len() + PRELOAD);
        assert_eq!(menu.note, CONFIRM_PRELOAD);

        let other_pos = point_of(&menu, ITEMS.len() + CLEAR, false);
        menu.handle_hover(Some(other_pos));
        assert_eq!(menu.at, ITEMS.len() + CLEAR);
        assert!(menu.note.is_empty());
    }

    #[test]
    fn left_click_cycles_setting_left_and_right_around_arrows() {
        with_temp_settings_file(|file| {
            let mut menu = blank_menu();
            // `DLSS` begins at "quality" and ends at "off".
            let dlss_idx = ITEMS.iter().position(|i| i.var == DLSS).unwrap();
            menu.handle_left_click(menu.hit_test(point_of(&menu, dlss_idx, true)));
            assert_eq!(menu.at, dlss_idx);
            assert_eq!(menu.values[dlss_idx], "off");
            menu.handle_left_click(menu.hit_test(point_of(&menu, dlss_idx, false)));
            assert_eq!(menu.values[dlss_idx], "quality");

            // An on/off setting is a switch: a click turns it over.
            let async_idx = ITEMS.iter().position(|i| i.var == "DARNER_ASYNC_SUBMIT").unwrap();
            turn_to(&mut menu, "advanced");
            menu.at = async_idx;
            assert!(matches!(menu.view().rows.iter().find(|r| matches!(r, Row::Setting { var: "DARNER_ASYNC_SUBMIT", .. })), Some(Row::Setting { toggle: Some(false), .. })));
            menu.handle_left_click(menu.hit_test(point_of(&menu, async_idx, false)));
            assert_eq!(menu.values[async_idx], "1");
            menu.handle_left_click(menu.hit_test(point_of(&menu, async_idx, false)));
            assert_eq!(menu.values[async_idx], "");
            assert!(file.exists());
        });
    }

    #[test]
    fn a_click_on_a_tab_or_q_and_e_turns_the_page() {
        let mut menu = blank_menu();
        let page = ITEMS.iter().position(|i| i.var == PAGE).unwrap();
        menu.handle_left_click(Some(BoxHit { row: page, step: 0, tab: Some(7), tab_hit: None }));
        assert_eq!((menu.values[page].as_str(), menu.at), ("controls", page));
        menu.turn_page(1);
        assert_eq!(menu.values[page], "tools");
        menu.turn_page(-1);
        menu.turn_page(-1);
        assert_eq!(menu.values[page], "stats");
        assert_eq!(menu.tab(), 6);
        assert_eq!(menu.view().tabs, Some((6, true)));
        // A full turn comes back.
        for _ in 0..TABS.len() {
            menu.turn_page(1);
        }
        assert_eq!(menu.values[page], "stats");
        // The tabs are the PAGE row's pages, in its order.
        assert_eq!(ITEMS[page].values.len(), TABS.len());
    }

    #[test]
    fn left_click_executes_actions_and_two_click_confirmation() {
        with_temp_settings_file(|file| {
            let mut menu = blank_menu();
            let dlss_idx = ITEMS.iter().position(|i| i.var == DLSS).unwrap();
            menu.values[dlss_idx] = "off".to_owned();
            turn_to(&mut menu, "tools");
            menu.at = ITEMS.len() + SAVE_NEXT;
            menu.handle_left_click(menu.hit_test(point_of(&menu, ITEMS.len() + SAVE_NEXT, false)));
            let saved = std::fs::read_to_string(file).unwrap();
            assert!(saved.contains("DARNER_MENU_DLSS=off"), "{saved}");

            // RESET removes the settings file.
            menu.handle_left_click(menu.hit_test(point_of(&menu, ITEMS.len() + RESET, false)));
            assert!(!file.exists());
            assert_eq!(menu_text(&menu.note), "RESET. PLAY DEFAULTS AT THE NEXT START");

            // EXPORT runs export_save.
            menu.handle_left_click(menu.hit_test(point_of(&menu, ITEMS.len() + EXPORT, false)));
            assert_eq!(menu_text(&menu.note), "SAVE FOLDERS NOT KNOWN IN THIS START");

            // PRELOAD requires two clicks without leaving the button.
            let preload_hit = menu.hit_test(point_of(&menu, ITEMS.len() + PRELOAD, false));
            menu.handle_left_click(preload_hit);
            assert_eq!(menu.note, CONFIRM_PRELOAD);
            assert!(!file.exists());
            // Second click confirms and saves (DARNER_MENU_PLAY is unset in test).
            menu.handle_left_click(preload_hit);
            assert_eq!(menu_text(&menu.note), "SAVED. START THE LAUNCHER AGAIN YOURSELF");

            // IMPORT enters picking mode.
            menu.handle_left_click(menu.hit_test(point_of(&menu, ITEMS.len() + IMPORT, false)));
            assert!(menu.picking);

            // CLOSE sets SETTINGS_MENU_OPEN to false.
            menu.picking = false;
            crate::SETTINGS_MENU_OPEN.store(true, Ordering::Relaxed);
            menu.handle_left_click(menu.hit_test(point_of(&menu, ITEMS.len() + CLOSE, false)));
            assert!(!Menu::open());
        });
    }

    #[test]
    fn mouse_release_cannot_match_a_row_in_another_list() {
        fn row_target(menu: &Menu, row: usize) -> MouseTarget {
            let (x, y) = point_of(menu, row, false);
            menu.mouse_target(Some((x as i32, y as i32, 1920, 1080))).unwrap()
        }

        let mut menu = blank_menu();
        menu.picking = true;
        let press = row_target(&menu, 0);
        assert_eq!(press, row_target(&menu, 0));

        // Escape leaves the empty import list, where row zero was Back.
        menu.picking = false;
        let release = row_target(&menu, 0);
        assert_eq!(release.hit, press.hit);
        assert_ne!(release, press);
    }

    #[test]
    fn picking_mode_click_confirm_back_and_empty_layout() {
        let mut menu = blank_menu();
        menu.picking = true;
        menu.imports = vec!["save-a.zip".to_owned(), "save-b.zip".to_owned()];

        // First click on save-b sets CONFIRM_IMPORT.
        let hit_b = menu.hit_test(point_of(&menu, 1, false));
        assert_eq!(hit_b, hit(1, 1));
        menu.handle_left_click(hit_b);
        assert_eq!(menu.import_at, 1);
        assert_eq!(menu.note, CONFIRM_IMPORT);

        // Second click on save-b executes import_save().
        menu.handle_left_click(hit_b);
        assert_ne!(menu.note, CONFIRM_IMPORT);

        // Click on BACK TO THE SETTINGS exits picking mode.
        let hit_back = menu.hit_test(point_of(&menu, 2, false));
        assert_eq!(hit_back, hit(2, 1));
        menu.handle_left_click(hit_back);
        assert!(!menu.picking);
        assert!(menu.note.is_empty());

        // An empty list says so in the first row's place, and the way back is under it.
        menu.picking = true;
        menu.imports.clear();
        menu.import_at = 0;
        let l = menu.layout();
        let (box_x, box_y, ..) = l.placed((1920, 1080));
        let lead = (box_x + (100.0 * l.k()) as u32, box_y + ((LIST_TOP + ROW_H / 2.0) * l.k()) as u32);
        assert_eq!(menu.hit_test(lead), None);
        let back = point_of(&menu, 0, false);
        assert!(back.1 > lead.1);
        let hit_empty_back = menu.hit_test(back);
        assert_eq!(hit_empty_back, hit(0, 1));
        menu.handle_left_click(hit_empty_back);
        assert!(!menu.picking);
    }

    #[test]
    fn right_click_exits_picking_or_closes_menu() {
        let _guard = test_env_lock();
        let mut menu = blank_menu();
        crate::SETTINGS_MENU_OPEN.store(true, Ordering::Relaxed);
        menu.picking = true;
        menu.note = CONFIRM_IMPORT.to_owned();
        menu.changed = false;

        menu.handle_right_click();
        assert!(!menu.picking);
        assert!(menu.note.is_empty());
        assert!(menu.changed);
        assert!(Menu::open());

        menu.note = "SAVED".to_owned();
        menu.changed = false;
        menu.handle_right_click();
        assert!(!Menu::open());
        assert!(menu.note.is_empty());
        assert!(menu.changed);
    }

    #[test]
    fn wheel_scroll_steps_selection_and_drains_notches() {
        let _guard = test_env_lock();
        crate::SETTINGS_MENU_WHEEL.store(0, Ordering::Relaxed);
        crate::SETTINGS_MENU_OPEN.store(false, Ordering::Relaxed);
        crate::push_settings_menu_wheel(120);
        assert_eq!(crate::take_settings_menu_wheel_notches(), 0);

        crate::SETTINGS_MENU_OPEN.store(true, Ordering::Relaxed);
        crate::push_settings_menu_wheel(60);
        assert_eq!(crate::take_settings_menu_wheel_notches(), 0);
        crate::push_settings_menu_wheel(120);
        assert_eq!(crate::take_settings_menu_wheel_notches(), 1);
        crate::push_settings_menu_wheel(60);
        assert_eq!(crate::take_settings_menu_wheel_notches(), 1);
        crate::push_settings_menu_wheel(-240);
        assert_eq!(crate::take_settings_menu_wheel_notches(), -2);
        crate::SETTINGS_MENU_OPEN.store(false, Ordering::Relaxed);

        // A list that fits in the box does not move, and the wheel does not go round its ends.
        let mut menu = blank_menu();
        menu.picking = true;
        menu.imports = vec!["a.zip".to_owned(), "b.zip".to_owned()];
        menu.import_at = 0;
        menu.changed = false;
        menu.scroll(1, None);
        menu.scroll(-1, None);
        assert_eq!(menu.import_at, 0);
        assert!(!menu.changed);

        // A long one scrolls by Windows' wheel lines; the line picked stays shown.
        let lines = wheel_lines(ROWS);
        menu.imports = (0..30).map(|i| format!("save-{i}.zip")).collect();
        let total = menu.imports.len() + 1;
        menu.note = CONFIRM_IMPORT.to_owned();
        menu.scroll(-1, None);
        let top = lines.min(total - ROWS);
        assert_eq!(menu.visible_layout().1[0], top);
        assert_eq!(menu.import_at, top);
        assert!(menu.note.is_empty());
        assert!(menu.changed);
        menu.scroll(-64, None);
        assert_eq!(menu.visible_layout().1[0], total - ROWS);
        assert_eq!(*menu.visible_layout().1.last().unwrap(), total - 1);
        menu.scroll(64, None);
        assert_eq!(menu.visible_layout().1[0], 0);
        assert_eq!(menu.import_at, ROWS - 1);

        // With the mouse over the list, the line picked is the one now under it.
        let pos = point_of(&menu, 2, false);
        menu.scroll(-1, Some(pos));
        let shown = menu.visible_layout().1;
        assert_eq!(shown[0], top);
        assert_eq!(menu.import_at, shown[2]);
    }

    /// A tab under the mouse is lit (as is the Q or E box), and goes dark when the mouse leaves it.
    #[test]
    fn a_tab_under_the_mouse_is_lit() {
        let mut menu = blank_menu();
        let layout = Layout::new(ui_scale(1080));
        let (box_x, box_y, ..) = layout.placed((1920, 1080));
        let (_, hits) = render_hits(&menu.view(), &layout).unwrap();
        let centre = |r: [u32; 4]| (box_x + (r[0] + r[2]) / 2, box_y + (r[1] + r[3]) / 2);
        let shown = menu.tab();
        let other = (0..TABS.len()).find(|&t| t != shown).unwrap();
        menu.changed = false;
        menu.handle_hover(Some(centre(hits.tabs[2 + other].1)));
        assert_eq!(menu.hover_tab, Some(2 + other));
        assert_eq!(menu.view().hover_tab, Some(2 + other));
        assert!(menu.changed);
        assert_eq!(menu.tab(), shown, "hovering does not turn the page");
        menu.handle_hover(Some(centre(hits.tabs[0].1)));
        assert_eq!(menu.hover_tab, Some(0));
        menu.handle_hover(Some(point_of(&menu, menu.main_visible_rows()[1], false)));
        assert_eq!(menu.hover_tab, None);
        menu.handle_hover(Some(centre(hits.tabs[2].1)));
        menu.handle_hover(None);
        assert_eq!(menu.hover_tab, None);
    }

    /// The list stays put under the mouse: hovering a row, the tabs or a button picks it
    /// without scrolling, and the arrow keys scroll only past the edge, one line at a time.
    #[test]
    fn a_list_scrolls_only_past_its_edge_never_under_the_mouse() {
        assert_eq!(first_shown(0, 5, 31, 9), 0);
        assert_eq!(first_shown(0, 9, 31, 9), 1);
        assert_eq!(first_shown(4, 4, 31, 9), 4);
        assert_eq!(first_shown(4, 3, 31, 9), 3);
        assert_eq!(first_shown(11, 0, 31, 9), 0);
        assert_eq!(first_shown(0, 30, 31, 9), 22);
        assert_eq!(first_shown(9, 2, 3, 9), 0);

        let mut menu = blank_menu();
        menu.picking = true;
        menu.imports = (0..30).map(|i| format!("save-{i}.zip")).collect();
        menu.import_at = 0;
        assert_eq!(menu.visible_layout().1[0], 0);
        // The bottom row under the mouse is picked, and the list does not move.
        menu.handle_hover(Some(point_of(&menu, ROWS - 1, false)));
        assert_eq!(menu.import_at, ROWS - 1);
        assert_eq!(menu.visible_layout().1[0], 0);
        menu.handle_hover(Some(point_of(&menu, ROWS - 2, false)));
        assert_eq!(menu.import_at, ROWS - 2);
        assert_eq!(menu.visible_layout().1[0], 0);
        // A step past the bottom edge moves it one line, and back up within it does not.
        menu.import_at = ROWS;
        assert_eq!(menu.visible_layout().1[0], 1);
        menu.import_at = ROWS - 1;
        assert_eq!(menu.visible_layout().1[0], 1);
        menu.import_at = 1;
        assert_eq!(menu.visible_layout().1[0], 1);
        menu.import_at = 0;
        assert_eq!(menu.visible_layout().1[0], 0);

        // The settings: picking the tabs or a button leaves a scrolled page where it is,
        // and another page starts at its top.
        let mut menu = blank_menu();
        let page = ITEMS.iter().position(|i| i.var == PAGE).unwrap();
        let long = ITEMS[page].values.iter().map(|(v, _)| *v).find(|v| {
            turn_to(&mut menu, v);
            menu.main_window().0.len() > ROWS
        });
        let Some(long) = long else { return };
        turn_to(&mut menu, long);
        let (list, ..) = menu.main_window();
        menu.at = *list.last().unwrap();
        let (_, first, _) = menu.main_window();
        assert_eq!(first, list.len() - ROWS);
        menu.at = page;
        assert_eq!(menu.main_window().1, first);
        menu.at = ITEMS.len() + CLOSE;
        assert_eq!(menu.main_window().1, first);
        let other = ITEMS[page].values.iter().map(|(v, _)| *v).find(|v| *v != long).unwrap();
        turn_to(&mut menu, other);
        assert_eq!(menu.main_window().1, 0);
    }

    /// A key that could not be written to `bindings.ini` is not shown as the line's key, and
    /// is not written later with another line's; one that was written is shown.
    #[test]
    fn a_binding_is_shown_only_once_its_file_took_it() {
        use std::sync::atomic::Ordering::Relaxed;
        let dir = std::env::temp_dir().join(format!("darner-menu-binds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("bindings.ini");
        std::fs::write(&file, "Y = F\nSensitivity = 0.135\n").unwrap();
        let mut b = binds::Binds::read(file.clone()).expect("reads");
        let count = crate::MNK_BINDINGS_CHANGED.load(Relaxed);
        // the folder is gone: nothing can be written
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!b.set("Y", "E"));
        assert_eq!(b.value("Y"), "F", "a key that was not saved is shown");
        assert_eq!(b.sensitivity(1), None);
        assert_eq!(b.value(binds::SENSITIVITY), "0.135");
        assert_eq!(crate::MNK_BINDINGS_CHANGED.load(Relaxed), count, "the game was told to read the file again");
        // the folder is back: this line is written, without the ones that failed
        std::fs::create_dir_all(&dir).unwrap();
        assert!(b.set("LB", "Tab"));
        assert_eq!((b.value("LB").as_str(), b.value("Y").as_str()), ("TAB", "F"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "Y = F\nSensitivity = 0.135\nLB = Tab\n");
        assert_eq!(crate::MNK_BINDINGS_CHANGED.load(Relaxed), count + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_zip_note_says_how_it_went() {
        use std::io::{Error, ErrorKind};
        let ok = Ok((PathBuf::from("a.zip"), vec!["x.log".to_owned()]));
        assert_eq!(zip_note(&ok), (ZIPPED_LOGS.to_owned(), true));
        let empty = Ok((PathBuf::from("a.zip"), Vec::new()));
        assert_eq!(zip_note(&empty), (NO_LOGS_FOUND.to_owned(), false));
        assert_eq!(zip_note(&Err(Error::new(ErrorKind::NotFound, "no logs found"))), (NO_LOGS_FOUND.to_owned(), false));
        for (kind, text) in [(ErrorKind::PermissionDenied, "ZIP FAILED: ACCESS DENIED"), (ErrorKind::NotFound, "ZIP FAILED: A LOG OR FOLDER IS GONE"), (ErrorKind::Other, "ZIP FAILED: SEE THE LOG FILE")] {
            let (note, show) = zip_note(&Err(Error::new(kind, "x")));
            assert_eq!((note.as_str(), show), (text, false));
            assert!(note.len() <= COLUMNS as usize && drawable(&note));
        }
    }

    /// The scales the box is checked at: the override's least, where the box stops getting
    /// smaller, the limits, 100%, and pictures of 1080 and 1440 lines.
    const SCALES: [u32; 7] = [50, 73, 95, 100, 117, 156, 275];

    /// Whether Windows' text drawing has every character of `line` in the menu's faces.
    fn drawable(line: &str) -> bool {
        line.chars().all(|c| c == ' ' || c.is_ascii_graphic())
    }

    /// Text widths, each measured once.
    struct Measure {
        canvas: Canvas,
        known: std::collections::HashMap<(String, Face), i32>,
    }

    impl Measure {
        fn new() -> Measure {
            Measure { canvas: Canvas::new(8, 8).expect("a canvas"), known: std::collections::HashMap::new() }
        }

        fn width(&mut self, text: &str, face: Face) -> i32 {
            if let Some(&known) = self.known.get(&(text.to_owned(), face)) {
                return known;
            }
            let wide = self.canvas.text_width(text, face);
            self.known.insert((text.to_owned(), face), wide);
            wide
        }
    }

    /// `view` fits the box `layout` lays out without cutting anything: each row's name (in
    /// the bold of a picked row, with the changed mark) before its value, switch or count and
    /// arrows; a value in its room; the buttons in two lines under the list.
    fn assert_fits(view: &View, layout: &Layout, m: &mut Measure) {
        let (k, pct) = (layout.k(), layout.pct);
        let px = |v: f32| (v * k).round() as i32;
        let font = |size: f32, bold: bool| Face::ui(((size * k).round() as u32).max(8), bold);
        let (row, small, button) = (font(19.0, true), font(13.0, false), font(15.0, true));
        let room = px(LIST_RIGHT - LIST_LEFT - 32.0);
        assert!(view.first_slot() + view.rows.iter().filter(|r| !matches!(r, Row::Setting { var: PAGE, .. } | Row::Line { action: true, .. })).count() <= ROWS);
        let mut buttons = Vec::new();
        for shown in &view.rows {
            match shown {
                Row::Setting { var: PAGE, .. } => {}
                Row::Setting { label, value, toggle, place, .. } => {
                    let name = m.width(&format!("{} *", nice(label)), row);
                    let value_w = m.width(&nice(value), row);
                    let right = match toggle {
                        Some(_) => value_w + px(48.0 + 14.0),
                        None => {
                            assert!(value_w <= px(330.0), "{label}: {value} at {pct}%");
                            value_w + px(48.0) + place.map_or(0, |(a, o)| m.width(&format!("{a}/{o}"), small) + px(12.0))
                        }
                    };
                    assert!(name + px(16.0) + right <= room, "{label}: {value} at {pct}%");
                }
                Row::Bind { label, value } => {
                    assert!(m.width(&nice(label), row) + px(16.0) + m.width(value, row) <= room, "{label}: {value} at {pct}%");
                }
                Row::Line { text, action: true, .. } => buttons.push(m.width(&nice(button_name(text)), button) as f32 / k + 32.0),
                Row::Line { text, .. } => assert!(m.width(text, row) <= room, "{text} at {pct}%"),
            }
        }
        // The buttons as `render_hits` lays them out: two lines at most.
        let (mut x, mut lines) = (LIST_LEFT + 8.0, usize::from(!buttons.is_empty()));
        for bw in buttons {
            if x + bw > BOX_W - LIST_LEFT && x > LIST_LEFT + 8.0 {
                (x, lines) = (LIST_LEFT + 8.0, lines + 1);
            }
            assert!(x + bw <= BOX_W - LIST_LEFT + 0.5, "a button wider than the box at {pct}%");
            x += bw + 10.0;
        }
        assert!(BUTTONS_TOP + lines as f32 * (BUTTON_H + 10.0) <= 652.0, "{lines} lines of buttons at {pct}%");
        for line in view.about.iter().copied().chain([view.note.as_str(), REPO]).map(menu_text) {
            assert!(drawable(line), "{line}");
        }
    }

    /// The box's size: 1180x700 at 1080 lines, as big at the least scale as where it stops
    /// getting smaller, and inside the picture it is made for.
    #[test]
    fn the_box_has_its_size_at_every_scale() {
        assert_eq!((Layout::new(117).width, Layout::new(117).height), (1180, 700));
        assert_eq!(Layout::new(50), Layout { pct: 50, ..Layout::new(73) });
        for (width, height) in [(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160)] {
            let l = Layout::new(ui_scale(height));
            assert!(l.width <= width && l.height <= height, "{width}x{height}");
        }
    }

    /// Every listed value of every setting fits its row, with its name, at every scale.
    #[test]
    fn every_name_and_value_fits_its_row_at_every_scale() {
        let mut m = Measure::new();
        for pct in SCALES {
            let l = Layout::new(pct);
            for item in ITEMS {
                let of = item.values.len();
                let on_off = of == 2 && item.values.iter().all(|(_, s)| matches!(*s, "ON" | "OFF" | "SHOWN" | "HIDDEN"));
                let rows: Vec<Row> = item
                    .values
                    .iter()
                    .enumerate()
                    .map(|(at, (_, shown))| Row::Setting {
                        label: item.label,
                        value: menu_text(shown).to_owned(),
                        detail: None,
                        colour: theme::TEXT,
                        mark: if item.var == PAGE { "" } else { "menu.mark.changed_live" },
                        var: item.var,
                        toggle: on_off.then_some(matches!(*shown, "menu.value.on" | "menu.value.shown")),
                        place: (of > 1).then_some((at + 1, of)),
                    })
                    .collect();
                for rows in rows.chunks(ROWS) {
                    let view = View { title: TITLE, hint: "", help: "", lead: None, rows: rows.to_vec(), picked: None, about: [""; 3], about_colour: theme::CYAN, note: String::new(), tabs: Some((0, false)), hover_tab: None, scroll: (0, 0) };
                    assert_fits(&view, &l, &mut m);
                }
            }
            let actions: Vec<Row> = ACTIONS.iter().map(|a| Row::Line { text: menu_text(a).to_owned(), colour: theme::TEXT, strong: true, action: true }).collect();
            let view = View { title: TITLE, hint: "", help: "", lead: None, rows: actions, picked: None, about: [""; 3], about_colour: theme::CYAN, note: String::new(), tabs: Some((0, false)), hover_tab: None, scroll: (0, 0) };
            assert_fits(&view, &l, &mut m);
        }
    }

    /// The row picked lies on the accents' gradient with a pink mark at its left; the others
    /// do not. The gradient runs along the top, pink to cyan.
    #[test]
    fn the_row_picked_has_a_bar_and_the_gradient_runs_along_the_top() {
        let mut menu = blank_menu();
        for pct in SCALES {
            let l = Layout::new(pct);
            let k = l.k();
            menu.at = menu.main_visible_rows()[1];
            let (picked, hits) = render_hits(&menu.view(), &l).expect("a picture");
            assert_eq!((picked.width, picked.height), (l.width, l.height));
            let (_, r, _) = hits.rows[0];
            let mid = (r[1] + r[3]) / 2;
            assert_eq!(picked.pixel(r[0] + 1, mid), theme::PINK, "{pct}%");
            menu.at = menu.main_visible_rows()[2];
            let other = render(&menu.view(), &l).expect("a picture");
            assert_ne!(other.pixel(r[0] + 1, mid), theme::PINK, "{pct}%");
            assert_eq!(picked.pixel(0, 0), theme::PINK);
            assert_eq!(picked.pixel(l.width - 2, 1), theme::CYAN, "{pct}%");
            assert_eq!(picked.pixel(0, l.height - 1), theme::BORDER);
            // The tab shown is drawn on the gradient too.
            let page = hits.tabs.iter().find(|(t, _)| *t == 0).map(|(_, r)| *r).expect("the first tab");
            assert_ne!(picked.pixel(page[0] + (6.0 * k) as u32, (page[1] + page[3]) / 2), other.pixel(l.width / 2, l.height - (20.0 * k) as u32), "{pct}%");
        }
    }

    /// Every view of every page fits its box at every scale, whichever row is picked, and
    /// each of its lines is drawable.
    #[test]
    fn every_view_fits_its_box_at_every_scale() {
        let mut menu = blank_menu();
        let mut m = Measure::new();
        let page = ITEMS.iter().position(|i| i.var == PAGE).unwrap();
        let console = ITEMS.iter().position(|i| i.var == CONSOLE).unwrap();
        for series in ["series-x", "series-s"] {
            series.clone_into(&mut menu.values[console]);
            for (value, _) in ITEMS[page].values {
                turn_to(&mut menu, value);
                for at in menu.rows() {
                    menu.at = at;
                    let view = menu.view();
                    for pct in SCALES {
                        assert_fits(&view, &Layout::new(pct), &mut m);
                    }
                    for line in &view.lines()[1..] {
                        assert!(line.chars().count() <= COLUMNS as usize, "{line}");
                        assert!(drawable(line), "{line}");
                    }
                }
            }
        }
        // A changed and live row carries the widest mark.
        let lift = ITEMS.iter().position(|i| i.var == "DARNER_SHADOW_LIFT").unwrap();
        turn_to(&mut menu, "lighting");
        "0.3".clone_into(&mut menu.values[lift]);
        menu.at = lift;
        let view = menu.view();
        assert!(view.rows.iter().any(|r| matches!(r, Row::Setting { mark: "menu.mark.changed_live", .. })));
        for pct in SCALES {
            assert_fits(&view, &Layout::new(pct), &mut m);
        }
    }

    /// A cut text ends with "…" and fits its room; one that fits is left as it is; the mark
    /// is drawn by the menu's face.
    #[test]
    fn a_cut_text_ends_with_an_ellipsis_and_fits() {
        let mut c = Canvas::new(64, 40).expect("a canvas");
        let face = Face::ui(19, false);
        let long = r"C:\Users\someone\Documents\a folder with a very long name\saves";
        let whole = c.text_width(long, face);
        assert_eq!(cut(&mut c, long, face, whole), long);
        assert_eq!(cut(&mut c, "", face, 0), "");
        for room in [whole - 1, whole / 2, c.text_width("abc\u{2026}", face), c.text_width("\u{2026}", face)] {
            let shown = cut(&mut c, long, face, room);
            assert!(shown.ends_with('\u{2026}') && c.text_width(&shown, face) <= room, "{shown} in {room}");
        }
        // Not even the mark fits: nothing.
        assert_eq!(cut(&mut c, long, face, 0), "");
        let mark = c.text_width("\u{2026}", face);
        assert_eq!(cut(&mut c, long, face, mark - 1), "");
        // Trailing spaces go before the mark; Chinese is cut between characters.
        let room = c.text_width("ab\u{2026}", face);
        assert_eq!(cut(&mut c, "ab cd", face, room), "ab\u{2026}");
        let chinese = "预编译着色器缓存目录预编译着色器缓存目录";
        let room = c.text_width(chinese, face) / 2;
        let shown = cut(&mut c, chinese, face, room);
        assert!(shown.ends_with('\u{2026}') && chinese.starts_with(shown.trim_end_matches('\u{2026}')) && c.text_width(&shown, face) <= room, "{shown}");
        // The mark leaves ink on the ground.
        c.clear(theme::BG);
        c.text_mid(4, 20, "\u{2026}", face, theme::TEXT, false);
        assert!((0..64).any(|x| (0..40).any(|y| c.pixel(x, y) != theme::BG)));
    }

    /// Every tab's name, in each language, is narrower than its tab at every scale: the names
    /// are centred and never cut.
    #[test]
    fn every_tab_name_fits_its_tab_at_every_scale() {
        let mut m = Measure::new();
        let each = (BOX_W - 140.0) / TABS.len() as f32;
        let mut names = 0;
        for locale in [include_str!("../../../../locales/en.json"), include_str!("../../../../locales/zh-CN.json")] {
            for key in TABS {
                let line = locale.lines().find(|l| l.trim_start().starts_with(&format!("\"{key}\":"))).expect("the tab is named");
                let name = line.split_once(':').and_then(|(_, v)| v.trim().trim_end_matches(',').strip_prefix('"')?.strip_suffix('"')).expect("a name");
                for pct in SCALES {
                    let k = Layout::new(pct).k();
                    let face = Face::ui(((15.0 * k).round() as u32).max(8), true);
                    let room = ((each - 16.0) * k).round() as i32;
                    assert!(m.width(name, face) <= room, "{name} at {pct}%");
                }
                names += 1;
            }
        }
        assert_eq!(names, 2 * TABS.len());
    }

    /// The description beside the list ends above the buttons, whichever row of whichever page
    /// is picked, at every scale.
    #[test]
    fn the_description_ends_above_the_buttons_at_every_scale() {
        let mut menu = blank_menu();
        let page = ITEMS.iter().position(|i| i.var == PAGE).unwrap();
        let console = ITEMS.iter().position(|i| i.var == CONSOLE).unwrap();
        let mut lowest = std::collections::HashMap::new();
        // The description depends on the row picked and its text only: each is drawn once.
        let mut seen = std::collections::HashSet::new();
        for series in ["series-x", "series-s"] {
            series.clone_into(&mut menu.values[console]);
            for (value, _) in ITEMS[page].values {
                turn_to(&mut menu, value);
                for at in menu.rows() {
                    menu.at = at;
                    let view = menu.view();
                    if !seen.insert(format!("{:?} {:?}", view.picked.and_then(|i| view.rows.get(i)), view.about)) {
                        continue;
                    }
                    for pct in SCALES {
                        let layout = Layout::new(pct);
                        let (_, hits) = render_hits(&view, &layout).expect("a picture");
                        let floor = (((BUTTONS_TOP - 8.0) * layout.k()).round()) as u32;
                        let worst = lowest.entry(pct).or_insert(0);
                        *worst = (*worst).max(hits.about_bottom);
                        assert!(hits.about_bottom <= floor, "{value} row {at} at {pct}%: ends at {} of {floor}", hits.about_bottom);
                    }
                }
            }
        }
        assert!(lowest.values().all(|&bottom| bottom > 0));
    }

    /// The description lists a setting's values in their order, the current one marked.
    #[test]
    fn about_values_marks_the_current_one() {
        let item = ITEMS.iter().find(|i| i.var == "DARNER_SHADOW_LIFT").expect("in the menu");
        let listed = item.values();
        assert!(listed.len() >= 3);
        for at in 1..=listed.len() {
            let values = about_values(item, at);
            assert_eq!(values.len(), listed.len());
            assert_eq!(values.iter().filter(|(_, current)| *current).count(), 1);
            assert!(values[at - 1].1);
            assert!(values.iter().zip(listed).all(|((shown, _), (value, _))| *shown == nice(&shown_value(item, value))));
        }
        // A value the item does not list marks none.
        assert!(about_values(item, 0).iter().all(|(_, current)| !current));
    }

    /// Turning the page shows that page's rows and no others: PRESETS and PAGE on top of
    /// each, a setting on its one page, the tools on theirs, and close and the saves under all.
    #[test]
    fn turning_the_page_shows_that_pages_rows() {
        let mut menu = blank_menu();
        let at = |var: &str| ITEMS.iter().position(|i| i.var == var).expect("in the menu");
        let (preset, page) = (at(PRESET), at(PAGE));
        let mut on_a_page = vec![0u32; ITEMS.len() + ACTIONS.len()];
        for (name, shown) in ITEMS[page].values {
            assert_eq!(menu.values[page], *name);
            menu.at = page;
            let rows = menu.rows();
            assert_eq!(&rows[..2], &[preset, page]);
            let settings = (0..ITEMS.len()).filter(|&i| i == preset || i == page || (page_of(ITEMS[i].var) == *name && ITEMS[i].var != S_RES && ITEMS[i].var != S_OUT && !HW_RT_ROWS.contains(&ITEMS[i].var)));
            let actions = (0..ACTIONS.len()).filter(|&a| *name == "tools" || a >= CLOSE).map(|a| ITEMS.len() + a);
            assert_eq!(rows, settings.chain(actions).collect::<Vec<_>>(), "{name}");
            rows.iter().for_each(|&r| on_a_page[r] += 1);
            // The view: the PAGE row (the tabs) first, picked, then the list's window, then the buttons.
            let view = menu.view();
            let (list, _, visible) = menu.main_window();
            let buttons = rows.iter().filter(|&&r| r >= ITEMS.len()).count();
            assert_eq!(view.rows.len(), 1 + list.len().min(ROWS) + buttons);
            assert_eq!(view.picked, Some(0));
            assert!(matches!(&view.rows[0], Row::Setting { label: "menu.setting.page", value, mark: "", .. } if value == tr(shown)), "{:?}", view.rows[0]);
            for (drawn, &row) in view.rows.iter().zip(&visible) {
                match (drawn, ITEMS.get(row)) {
                    (Row::Setting { label, .. }, Some(item)) => assert_eq!(*label, item.label),
                    (Row::Line { text, action: true, .. }, None) => assert_eq!(text, menu_text(ACTIONS[row - ITEMS.len()])),
                    (drawn, _) => panic!("row {row} is drawn as {drawn:?}"),
                }
            }
            // Up and down stay on the page, round its ends.
            for step in [1, -1] {
                for _ in 0..rows.len() {
                    menu.at = menu.step(step);
                    assert!(rows.contains(&menu.at));
                }
                assert_eq!(menu.at, page);
            }
            // Down from the tabs is PRESETS, the list's first row; up from it the tabs.
            assert_eq!(menu.step(1), preset, "{name}");
            menu.at = preset;
            assert_eq!(menu.step(-1), page, "{name}");
            assert_ne!(menu.step(1), page, "{name}");
            menu.at = page;
            // Right on the PAGE row turns to the next page.
            menu.change(page, 1);
        }
        assert_eq!(menu.values[page], ITEMS[page].values[0].0, "a full turn comes back to the first page");
        let pages = ITEMS[page].values.len() as u32;
        for (row, &count) in on_a_page.iter().enumerate() {
            let everywhere = row == preset || row == page || row >= ITEMS.len() + CLOSE;
            // (Blank, the console is Series X: the Series S sizes are left out; so are the
            // hardware ray tracing rows, shown only with RAY TRACING at hardware.)
            let want = if ITEMS.get(row).is_some_and(|i| i.var == S_RES || i.var == S_OUT || HW_RT_ROWS.contains(&i.var)) { 0 } else if everywhere { pages } else { 1 };
            assert_eq!(count, want, "row {row}");
        }
        // The page turned to is not saved: every start opens on the first.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("darner-settings.txt");
        turn_to(&mut menu, "tools");
        menu.write_settings(&file).unwrap();
        assert!(!std::fs::read_to_string(&file).unwrap().contains(PAGE));
    }

    /// A click lands on the part drawn under it at every scale, on every page, also where
    /// the picture is too small for the whole box; between the parts it lands on nothing.
    #[test]
    fn a_click_lands_on_the_row_drawn_there_at_every_scale() {
        let mut menu = blank_menu();
        let page = ITEMS.iter().position(|i| i.var == PAGE).unwrap();
        for pct in SCALES {
            let l = Layout::new(pct);
            let sizes = [(l.width + 300, l.height + 200), (l.width, l.height), (l.width - l.width / 4, l.height - l.height / 4)];
            for (value, _) in ITEMS[page].values {
                turn_to(&mut menu, value);
                menu.at = *menu.rows().last().unwrap();
                let (_, visible) = menu.visible_layout();
                let view = menu.view();
                assert_eq!(view.rows.len(), visible.len());
                let (canvas, hits) = render_hits(&view, &l).expect("a picture");
                // Every row but the PAGE row (the tabs) is drawn once, inside the box.
                assert_eq!(hits.rows.len(), visible.len() - 1, "{value} at {pct}%");
                for (i, r, _) in &hits.rows {
                    let row = visible[*i];
                    assert!(r[2] <= l.width && r[3] <= l.height, "row {row} at {pct}%");
                    assert!((r[0]..r[2]).any(|x| (r[1]..r[3]).any(|y| canvas.pixel(x, y) != canvas.pixel(r[0], r[1]))), "row {row} is not drawn at {pct}%");
                    for size in sizes {
                        let (box_x, box_y, w, h) = l.placed(size);
                        for (x, y) in [(r[0], r[1]), (r[2] - 1, r[3] - 1), ((r[0] + r[2]) / 2, (r[1] + r[3]) / 2)] {
                            let want = (x < w && y < h).then_some(row);
                            assert_eq!(hit_test_menu_box((box_x + x, box_y + y), size, &l, &hits, &visible).map(|h| h.row), want, "row {row} at {pct}% in {size:?}");
                        }
                    }
                }
                // Between the title and the tabs, and under the buttons: nothing.
                let (box_x, box_y, ..) = l.placed(sizes[0]);
                for y in [2, (60.0 * l.k()) as u32, l.height - 2] {
                    assert_eq!(hit_test_menu_box((box_x + l.width / 3, box_y + y), sizes[0], &l, &hits, &visible), None, "y {y} at {pct}%");
                }
            }
        }
        // The menu's own mapping uses the layout of the picture the last draw had.
        for (width, height) in [(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160), (7680, 4320)] {
            menu.backbuffer = (width, height);
            turn_to(&mut menu, "picture");
            menu.at = 0;
            let l = menu.layout();
            assert_eq!(l, Layout::new(ui_scale(height)));
            let (box_x, box_y, w, h) = l.placed((width, height));
            assert_eq!((w, h), (l.width, l.height), "the box fits a picture of {width}x{height}");
            let (_, visible) = menu.visible_layout();
            let (_, hits) = render_hits(&menu.view(), &l).expect("a picture");
            for (i, r, _) in &hits.rows {
                assert_eq!(menu.hit_test((box_x + (r[0] + r[2]) / 2, box_y + (r[1] + r[3]) / 2)).map(|hit| hit.row), Some(visible[*i]));
            }
        }
    }

    /// Texts in capitals are shown in ordinary letters, names and sizes kept as they are written.
    #[test]
    fn texts_are_shown_in_ordinary_letters() {
        assert_eq!(nice("FRAME RATE CAP"), "Frame Rate Cap");
        assert_eq!(nice("1920X1080 TO 2560X1440"), "1920x1080 To 2560x1440");
        assert_eq!(nice("DLSS MODEL"), "DLSS Model");
        assert_eq!(nice("SERIES X"), "Series X");
        assert_eq!(nice("WHAT LIMITS FPS (F2)"), "What Limits FPS (F2)");
        assert_eq!(nice("6X (MOST)"), "6x (Most)");
        assert_eq!(nice("3840X2160"), "3840x2160");
        assert_eq!(nice("4 GB"), "4 GB");
        assert_eq!(sentence("SAVED. ON NOW"), "Saved. On now");
        assert_eq!(sentence("NEEDS DLSS ON. 4K IS SLOW"), "Needs DLSS on. 4K is slow");
        assert_eq!(sentence("PAGES: Q AND E, THEN A KEY"), "Pages: Q and E, then a key");
        assert_eq!(sentence("SAVED TO BINDINGS.INI AND USED"), "Saved to bindings.ini and used");
        assert_eq!(nice("RT (SHOOT, ACCELERATE)"), "RT (Shoot, Accelerate)");
        assert_eq!(sentence("INTERFACE. 0% IS OFF"), "Interface. 0% is off");
    }

    /// A key held down makes one press as it goes down; an arrow held makes another after
    /// 300 ms and one more every 60 ms from then on.
    #[test]
    fn a_held_arrow_repeats_after_a_delay() {
        let ms = Duration::from_millis;
        assert_eq!((REPEAT_DELAY, REPEAT_EVERY), (ms(300), ms(60)));
        for (held, due) in [(0, 1), (10, 1), (299, 1), (300, 2), (359, 2), (360, 3), (419, 3), (420, 4), (900, 12)] {
            assert_eq!(presses_due(ms(held), true), due, "{held} ms");
        }
        // Enter, Esc, F1 and the mouse buttons do not repeat.
        assert_eq!(presses_due(ms(5000), false), 1);

        // The watcher's looks, 10 ms apart: a press at once, then at 300 ms and every 60 ms.
        let start = std::time::Instant::now();
        let mut held = None;
        let presses: Vec<u64> = (0..=50).map(|i| i * 10).filter(|&t| key_press(&mut held, true, start + ms(t), true)).collect();
        assert_eq!(presses, [0, 300, 360, 420, 480]);
        // Let go and pressed again: at once again.
        assert!(!key_press(&mut held, false, start + ms(510), true));
        assert!(held.is_none());
        assert!(key_press(&mut held, true, start + ms(520), true));
        // A look that came late makes one press, not all it missed.
        assert!(key_press(&mut held, true, start + ms(520 + 2000), true));
        assert!(!key_press(&mut held, true, start + ms(520 + 2010), true));
        assert!(key_press(&mut held, true, start + ms(520 + 2060), true));
        // A key that does not repeat makes its one press however long it is held; so does
        // an arrow that went down while the menu was closed, even once the menu is open.
        let mut held = None;
        let presses = (0..=200).filter(|&i| key_press(&mut held, true, start + ms(i * 10), i >= 100)).count();
        assert_eq!(presses, 1);
        // An arrow held when the menu closes stops repeating for good.
        let mut held = None;
        let presses = (0..=200).filter(|&i| key_press(&mut held, true, start + ms(i * 10), !(40..60).contains(&i))).count();
        assert_eq!(presses, 3);
    }

    /// The frame-rate line's box is as wide as its text, and no wider than its room.
    #[test]
    fn the_frame_rate_line_has_a_box_of_its_own_width() {
        let short_line = format_fps_line(275, 1);
        let long_line = format_fps_line(1275, 6);
        assert_eq!(short_line, "FPS: 27.5");
        assert_eq!(long_line, "FPS: 127.5  FG: 765.0");
        for pct in SCALES {
            let l = Layout::new(pct);
            let (room, height, margin) = l.pill();
            let (short, small) = render_pill(&short_line, &l).expect("a picture");
            let (long, wide) = render_pill(&long_line, &l).expect("a picture");
            assert_eq!((short.width, short.height), (l.width, height));
            assert!(small.0 < wide.0 && wide.0 < room && small.1 == height && margin > 0, "{pct}%");
            // Its border is its own, and its text lies inside it.
            assert_eq!(long.pixel(0, height - 1), theme::BORDER);
            assert_eq!(long.pixel(wide.0 - 1, height / 2), theme::BORDER);
            assert_eq!(long.pixel(wide.0, height / 2), theme::BG);
            assert!((0..wide.0).any(|x| (0..height).any(|y| long.pixel(x, y) == theme::CYAN)), "no text at {pct}%");
            let (_, cut) = render_pill(&"W".repeat(200), &l).expect("a picture");
            assert_eq!(cut.0, room);
            // See-through packing marks background pixels transparent (alpha 0) and text/border solid (alpha 255).
            let pitch = (l.width * 4).next_multiple_of(256) as usize;
            let packed = long.pack_see(pitch, theme::BG).expect("packed see-through");
            assert_eq!(packed.len(), pitch * height as usize);
            // Outside the pill box: background -> alpha 0.
            let bg_off = (height as usize / 2) * pitch + (wide.0 as usize) * 4;
            assert_eq!(packed[bg_off + 3], 0, "background outside pill should have alpha 0 at {pct}%");
            // Top border pixel: accent bar -> alpha 255.
            assert_eq!(packed[3], 255, "pill top bar should have alpha 255 at {pct}%");
        }
    }

    #[test]
    fn chinese_breaks_between_characters_but_not_before_punctuation() {
        assert_eq!(words_of("TWO WORDS"), [("TWO", true), ("WORDS", true)]);
        assert_eq!(words_of("即时保存并生效。 0% 为关闭"), [
            ("即", true), ("时", false), ("保", false), ("存", false), ("并", false), ("生", false), ("效。", false),
            ("0%", true), ("为", true), ("关", false), ("闭", false),
        ]);
        assert_eq!(words_of("HDR（先在"), [("HDR", true), ("（", false), ("先", false), ("在", false)]);
        assert_eq!(button_name("预编译着色器（重启游戏）"), "预编译着色器");
        assert_eq!(button_name("PRELOAD SHADERS (RESTARTS)"), "PRELOAD SHADERS");
    }
}
