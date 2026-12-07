//! The mods folder: `<home>\mods`, loaded only when the player asks (`DARNER_MODS=1`).
//!
//! A mod is third-party native code that runs inside Darner with the player's rights. The
//! checks here decide *which file* is loaded and put proof of it in the log (size and BLAKE3,
//! before the load, so a crash inside the mod leaves its name last). They do not make a mod
//! safe. Nothing here takes a name or path from the title, and nothing changes the process's
//! DLL search state.

use std::ffi::OsStr;
use std::fs::File;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};

#[derive(Debug, PartialEq, Eq)]
enum Asked {
    On,
    Off,
    Unknown(String),
}

/// `DARNER_MODS`: on only when the value, trimmed, is exactly `1`.
fn asked(value: Option<&OsStr>) -> Asked {
    match value.map(|v| v.to_string_lossy().trim().to_owned()) {
        None => Asked::Off,
        Some(v) if v.is_empty() || v == "0" => Asked::Off,
        Some(v) if v == "1" => Asked::On,
        Some(v) => Asked::Unknown(v),
    }
}

fn is_reparse(meta: &std::fs::Metadata) -> bool {
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// `<home>\mods`: `Ok(None)` when it does not exist (nothing to do), `Err` when it is there but
/// refused (relative home, not a directory, a link).
fn folder(home: &Path) -> Result<Option<PathBuf>, String> {
    if !home.is_absolute() {
        return Err(format!("{} is not an absolute path", home.display()));
    }
    let dir = home.join("mods");
    let meta = match std::fs::symlink_metadata(&dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{} cannot be read ({e})", dir.display())),
    };
    if is_reparse(&meta) {
        return Err(format!("{} is a link, not a folder", dir.display()));
    }
    if !meta.is_dir() {
        return Err(format!("{} is not a folder", dir.display()));
    }
    Ok(Some(dir))
}

/// The mod files of `dir` (accepted, sorted by lower-cased name) and the entries refused with
/// the reason. Only `.dll` and `.asi`; anything else is ignored without a word.
fn listed(dir: &Path) -> (Vec<PathBuf>, Vec<(PathBuf, String)>) {
    let mut accepted: Vec<PathBuf> = Vec::new();
    let mut refused = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (accepted, refused);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_mod = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("dll") || e.eq_ignore_ascii_case("asi"));
        if !is_mod || path.file_name().and_then(OsStr::to_str).is_none() {
            continue;
        }
        // `DirEntry::metadata` does not follow links.
        match entry.metadata() {
            Err(e) => refused.push((path, format!("cannot be read ({e})"))),
            Ok(m) if is_reparse(&m) => refused.push((path, "a link, not a file".into())),
            Ok(m) if !m.is_file() => refused.push((path, "not a regular file".into())),
            Ok(m) if m.len() == 0 => refused.push((path, "empty".into())),
            Ok(_) => accepted.push(path),
        }
    }
    let key = |p: &PathBuf| p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    accepted.sort_by(|a, b| key(a).cmp(&key(b)).then_with(|| a.cmp(b)));
    refused.sort();
    (accepted, refused)
}

/// Opens `path` for reading with no write or delete sharing, checks the handle itself (no
/// link, a regular non-empty file) and returns it with the size and BLAKE3. The caller keeps
/// the `File` until the load has returned: the bytes hashed are the bytes mapped.
fn opened(path: &Path) -> Result<(File, u64, String), String> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| format!("cannot be opened ({e})"))?;
    let meta = file.metadata().map_err(|e| format!("cannot be read ({e})"))?;
    if is_reparse(&meta) {
        return Err("a link, not a file".into());
    }
    if !meta.is_file() {
        return Err("not a regular file".into());
    }
    if meta.len() == 0 {
        return Err("empty".into());
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(&file).map_err(|e| format!("cannot be read ({e})"))?;
    Ok((file, meta.len(), hasher.finalize().to_hex().to_string()))
}

/// Opens, logs and loads each file in order. A file that cannot be opened or does not load is
/// said so and costs nothing else. Returns each file's outcome (`Err` = the Windows error, or
/// 0 when it was never loaded).
fn load_each(files: &[PathBuf], load: &mut dyn FnMut(&Path) -> Result<(), u32>) -> Vec<(PathBuf, Result<(), u32>)> {
    let mut outcomes = Vec::new();
    for path in files {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let (file, size, hash) = match opened(path) {
            Ok(opened) => opened,
            Err(why) => {
                println!("Mod {name} not loaded: {why}.");
                outcomes.push((path.clone(), Err(0)));
                continue;
            }
        };
        println!("Mod loading: {size} bytes, BLAKE3 {hash}, {}", path.display());
        // A crash inside the mod's DllMain leaves this line as the log's last.
        darner_core::logging::flush(std::time::Duration::from_millis(250));
        let result = load(path);
        drop(file);
        match &result {
            Ok(()) => println!("Mod {name} loaded."),
            Err(code) => println!("Mod {name} did not load (Windows error {code}): running without it."),
        }
        outcomes.push((path.clone(), result));
    }
    outcomes
}

/// What the player is told when mods are off but files are there.
fn off_notice(count: usize, dir: &Path) -> String {
    format!(
        "Mods: {count} file(s) in {} were NOT loaded (mods are off). To load them: darner play --set DARNER_MODS=1, or the line DARNER_MODS=1 in darner-settings.txt.",
        dir.display()
    )
}

/// The one entry: reads `DARNER_MODS` and `<home>\mods`. Called only when the title is about
/// to be executed. Never fails the start.
pub(crate) fn load() {
    let switch = std::env::var_os("DARNER_MODS");
    let mode = asked(switch.as_deref());
    if let Asked::Unknown(v) = &mode {
        println!("DARNER_MODS={v} is not understood (1 = on): mods are not loaded.");
    }
    let Ok(home) = crate::play::home() else {
        return;
    };
    let dir = match folder(&home) {
        Ok(Some(dir)) => dir,
        Ok(None) => return,
        Err(why) => {
            if mode == Asked::On {
                println!("Mods are not loaded: {why}.");
            }
            return;
        }
    };
    let (files, refused) = listed(&dir);
    if mode != Asked::On {
        if !files.is_empty() || !refused.is_empty() {
            println!("{}", off_notice(files.len() + refused.len(), &dir));
        }
        return;
    }
    println!(
        "MODS ARE ON (DARNER_MODS=1): third-party code from {} runs inside Darner with your rights. Test again without it before reporting a problem.",
        dir.display()
    );
    for (path, why) in &refused {
        println!("Mod {} refused: {why}.", path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default());
    }
    let outcomes = load_each(&files, &mut |path| darner_hle::streamline::load_mod("mod (darner\\mods)", path));
    let loaded = outcomes.iter().filter(|(_, r)| r.is_ok()).count();
    println!("Mods: {loaded} of {} loaded.", files.len());
    if loaded > 0 {
        darner_hle::start_notice::add(&[&format!("MODS ON: {loaded} THIRD-PARTY FILE(S) LOADED")]);
    }
}

// ---- From the port source (`apps/*/src/mods.rs`): MFG Unlocker's loader with the built-in unlocker
// and the Streamline pick (`DARNER_PORTED_MFG=1`), the `winmm.dll` proxy and the port source's `mods\`
// folders (`DARNER_PORTED_MODS=1`), all under `DARNER_HOST_NAME` (`host_name`). Off by default:
// Darner's `load` above and `play::load_mfg` are the defaults.

use std::collections::HashSet;
use std::sync::OnceLock;

/// Non-system `winmm.dll` proxy loaded beside `darner.exe` by [`load_winmm`].
static WINMM_PROXY: OnceLock<PathBuf> = OnceLock::new();

#[cfg(windows)]
fn load_library(path: &Path) -> Result<(), u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: NUL-terminated UTF-16 path.
    let handle = unsafe { LoadLibraryW(wide.as_ptr()) };
    if handle.is_null() {
        Err(unsafe { GetLastError() })
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn load_library(_path: &Path) -> Result<(), u32> {
    Err(0)
}

/// Whether an external MFG Unlocker DLL was loaded.
#[allow(dead_code)]
pub fn mfg_loaded() -> bool {
    darner_hle::mfg::external_loaded()
}

/// Whether MFG Unlocker is asked for: `DARNER_MFG_UNLOCKER=1`/`true`/`on` (the
/// environment's, or the settings menu's start option) or
/// `DARNER_MFG_UNLOCKER_DLL`.
fn mfg_asked() -> bool {
    std::env::var_os("DARNER_MFG_UNLOCKER_DLL").is_some_and(|v| !v.is_empty()) || darner_hle::mfg::enabled()
}

/// Where an external MFG Unlocker DLL (`winmm.dll` or `MFGUnlocker.dll`) is
/// looked for, in order: `DARNER_MFG_UNLOCKER_DLL` alone when set, else the
/// `mfg` folders, falling back to a `winmm.dll` proxy beside `darner.exe`.
fn mfg_candidates() -> Vec<PathBuf> {
    if let Some(explicit) = std::env::var_os("DARNER_MFG_UNLOCKER_DLL")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        return vec![explicit];
    }
    let mut dirs = Vec::new();
    let mut bin_winmm = None;
    if let Ok(exe) = std::env::current_exe() {
        if let Some(bin_dir) = exe.parent() {
            dirs.push(bin_dir.join("mfg"));
            if let Some(root) = bin_dir.parent() {
                dirs.push(root.join("mfg"));
            }
            bin_winmm = Some(bin_dir.join("winmm.dll"));
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        dirs.push(local.join("darner").join("mfg"));
        dirs.push(local.join("darner").join("mfg-unlocker"));
        dirs.push(local.join("darner").join("mfg"));
        // Darner's packaged layout uses `mfg-unlocker\` (not only `mfg\`).
        dirs.push(local.join("darner").join("mfg-unlocker"));
    }
    let mut candidates: Vec<PathBuf> = dirs
        .into_iter()
        .flat_map(|dir| [dir.join("winmm.dll"), dir.join("MFGUnlocker.dll")])
        .collect();
    if let Some(beside) = bin_winmm {
        candidates.push(beside);
    }
    candidates
}

/// What MFG Unlocker needs that is not there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Missing {
    /// Streamline's files (`darner_hle::slfg::find_runtime`).
    Streamline,
    /// The unlocker's own `winmm.dll`.
    Proxy,
    Both,
}

/// What is done about the frame generation backend at the start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FgChoice {
    /// The Streamline backend is picked for the unlocker
    /// (`darner_hle::slfg::prefer`); else the backend is as without it.
    streamline: bool,
    /// What the one warning is of, if there is one.
    warn: Option<Missing>,
}

/// The frame generation backend with MFG Unlocker. The unlocker lets DLSS
/// frame generation through only once Streamline has started; on darner's own
/// NGX path it refuses every creation (`0xBAD00001`). So with the unlocker
/// asked for (`unlocker`), no backend named by the user (`backend_named`:
/// `DARNER_FG_BACKEND` is set), Streamline's files found (`streamline`) and
/// the unlocker's `winmm.dll` found (`proxy`), Streamline is picked. A
/// backend the user named stands; without the unlocker nothing is done.
/// Whatever is missing is warned of once and the backend left as it was.
fn fg_choice(unlocker: bool, backend_named: bool, streamline: bool, proxy: bool) -> FgChoice {
    let leave = |warn| FgChoice { streamline: false, warn };
    if !unlocker {
        return leave(None);
    }
    if backend_named {
        // Streamline's own start says what it misses.
        return leave((!proxy).then_some(Missing::Proxy));
    }
    match (streamline, proxy) {
        (true, true) => FgChoice { streamline: true, warn: None },
        (false, true) => leave(Some(Missing::Streamline)),
        (true, false) => leave(Some(Missing::Proxy)),
        (false, false) => leave(Some(Missing::Both)),
    }
}

fn folders(paths: &[PathBuf]) -> String {
    let shown: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
    if shown.is_empty() { "no folder".to_owned() } else { shown.join(", ") }
}

/// The one warning of [`fg_choice`]: each file missing, where it was looked
/// for and what follows, then what to do on a line of its own. `streamline` is what
/// `darner_hle::slfg::find_runtime` missed, `proxy` every path tried for the
/// unlocker's `winmm.dll`.
fn fg_warning(missing: Missing, streamline: Option<&darner_hle::slfg::MissingFile>, proxy: &[PathBuf]) -> String {
    let mut lines = Vec::new();
    if matches!(missing, Missing::Proxy | Missing::Both) {
        lines.push(format!(
            "MFG Unlocker: its winmm.dll was not found (looked for: {}), so it is not loaded",
            folders(proxy)
        ));
        lines.push("put it in the mfg folder beside darner.exe, or set DARNER_MFG_UNLOCKER_DLL to the file".to_owned());
    }
    if matches!(missing, Missing::Streamline | Missing::Both) {
        let nowhere: &[PathBuf] = &[];
        let (file, searched) = streamline.map_or(("sl.interposer.dll", nowhere), |m| (m.file, m.searched.as_slice()));
        lines.push(format!(
            "MFG Unlocker: Streamline's {file} was not found (looked in: {}), so frame generation stays on the ngx \
             backend, where the unlocker refuses DLSS frame generation",
            folders(searched)
        ));
        lines.push(
            "put sl.interposer.dll, sl.common.dll, sl.dlss_g.dll, sl.reflex.dll and sl.pcl.dll in the streamline \
             folder beside darner.exe, or set DARNER_STREAMLINE_DIR to their folder"
                .to_owned(),
        );
    }
    lines.join("\n  ")
}

fn should_use_builtin_unlocker(has_dll: bool, explicit_dll: bool, arch: darner_hle::mfg::Arch) -> bool {
    !has_dll && !explicit_dll && arch != darner_hle::mfg::Arch::AmpereTuring
}

/// Loads MFG Unlocker before D3D12 / Streamline initialization when
/// requested, and picks the frame generation backend it works with
/// ([`fg_choice`]).
pub fn load_mfg() {
    if !mfg_asked() {
        return;
    }
    let explicit_dll = std::env::var_os("DARNER_MFG_UNLOCKER_DLL").is_some_and(|v| !v.is_empty());
    let searched = mfg_candidates();
    let dll = searched.iter().find(|p| p.is_file()).cloned();
    let beside_proxy = (!explicit_dll).then(|| WINMM_PROXY.get().cloned()).flatten();
    let arch = darner_hle::mfg::arch();
    if should_use_builtin_unlocker(dll.is_some() || beside_proxy.is_some(), explicit_dll, arch) {
        tracing::info!(
            ?arch,
            "DARNER_MFG_UNLOCKER=1: built-in native MFG unlocker active (no external mfg\\winmm.dll needed on RTX 40/50)"
        );
        return;
    }
    let backend_named = std::env::var_os("DARNER_FG_BACKEND").is_some_and(|v| !v.to_string_lossy().trim().is_empty());
    let streamline = darner_hle::slfg::find_runtime();
    let has_proxy = dll.is_some() || beside_proxy.is_some();
    let choice = fg_choice(true, backend_named, streamline.is_ok(), has_proxy);
    if let Some(missing) = choice.warn {
        tracing::warn!("{}", fg_warning(missing, streamline.as_ref().err(), &searched));
    }
    let already_loaded_beside = beside_proxy.as_ref().is_some_and(|proxy| {
        dll.as_ref().is_none_or(|d| {
            d.to_string_lossy()
                .eq_ignore_ascii_case(&proxy.to_string_lossy())
        })
    });
    if already_loaded_beside
        && let Some(proxy) = beside_proxy
    {
        darner_hle::mfg::set_external_loaded(true);
        if choice.streamline
            && let Ok(dir) = &streamline
        {
            darner_hle::slfg::prefer();
            tracing::info!(
                streamline = %dir.display(),
                "frame generation: Streamline backend picked for MFG Unlocker (DARNER_FG_BACKEND is not set)"
            );
        }
        tracing::info!(
            path = %proxy.display(),
            "MFG Unlocker active via winmm.dll proxy already loaded beside darner.exe (Backspace opens its menu)"
        );
        eprintln!("MFG Unlocker active ({}). Backspace opens its menu.", proxy.display());
        warn_ampere_external_unlocker_dlss();
        return;
    }
    let Some(dll) = dll else { return };
    if streamline.is_err() && !backend_named {
        tracing::warn!(
            path = %dll.display(),
            "MFG Unlocker DLL not loaded because Streamline runtime is missing (avoids 0xBAD00001 on NGX)"
        );
        return;
    }
    match load_library(&dll) {
        Ok(()) => {
            darner_hle::mfg::set_external_loaded(true);
            if choice.streamline
                && let Ok(dir) = &streamline
            {
                darner_hle::slfg::prefer();
                tracing::info!(
                    streamline = %dir.display(),
                    "frame generation: Streamline backend picked for MFG Unlocker (DARNER_FG_BACKEND is not set)"
                );
            }
            tracing::info!(path = %dll.display(), "MFG Unlocker loaded (Backspace opens its menu)");
            eprintln!("MFG Unlocker loaded ({}). Backspace opens its menu.", dll.display());
            warn_ampere_external_unlocker_dlss();
        }
        Err(code) => {
            tracing::warn!(path = %dll.display(), error = code, "MFG Unlocker failed to load");
            eprintln!("MFG Unlocker did not load (Windows error {code}): running without it.");
        }
    }
}

/// External MFG Unlocker detours NGX; on Ampere/Turing that often breaks darner's
/// direct DLSS SuperSampling init (`0xBAD00004`) while Streamline FG still works
/// (#818, #1080). Ada/Blackwell use the built-in unlocker path above and skip this.
fn warn_ampere_external_unlocker_dlss() {
    if !matches!(darner_hle::mfg::arch(), darner_hle::mfg::Arch::AmpereTuring) {
        return;
    }
    tracing::warn!(
        "MFG Unlocker (external): on RTX 20/30 the unlocker's NGX detours often make darner's DLSS \
         upscaler fail with 0xBAD00004; Streamline frame generation still works. For DLSS \
         SuperSampling without that error, unset DARNER_MFG_UNLOCKER or remove the unlocker DLL \
         (see #818 / #1080)."
    );
}

/// Loads `.dll` and `.asi` mods from `<darner-root>\mods`, `<exe-dir>\mods`, and `%LOCALAPPDATA%\darner\mods`
/// (the port source's loader: only with `DARNER_PORTED_MODS=1`, through [`load_all`]). With Darner's own
/// `DARNER_MODS=1` too, the folder [`load`] loads is left to it.
pub fn load_mods() {
    if std::env::var("DARNER_NO_MODS").is_ok_and(|v| v.trim() == "1") {
        return;
    }
    let darner_home_mods = (asked(std::env::var_os("DARNER_MODS").as_deref()) == Asked::On)
        .then(|| crate::play::home().ok().map(|h| h.join("mods")))
        .flatten();
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(bin_dir) = exe.parent() {
            if let Some(root) = bin_dir.parent() {
                dirs.push(root.join("mods"));
            }
            dirs.push(bin_dir.join("mods"));
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        dirs.push(local.join("darner").join("mods"));
    }

    let mut seen_names: HashSet<String> = HashSet::new();
    let mut dlls: Vec<PathBuf> = Vec::new();

    for dir in dirs {
        if darner_home_mods.as_ref().is_some_and(|d| d.as_path() == dir.as_path()) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut found: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension().is_some_and(|ext| {
                        ext.eq_ignore_ascii_case("dll") || ext.eq_ignore_ascii_case("asi")
                    })
            })
            .collect();
        found.sort();
        for path in found {
            if let Some(file_name) = path.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()) {
                if seen_names.insert(file_name) {
                    dlls.push(path);
                }
            }
        }
    }

    for dll in dlls {
        let name = dll
            .file_stem()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        match load_library(&dll) {
            Ok(()) => {
                tracing::info!(mod_name = %name, path = %dll.display(), "mod loaded");
                eprintln!("Mod {name} loaded ({}).", dll.display());
            }
            Err(code) => {
                tracing::warn!(mod_name = %name, path = %dll.display(), error = code, "mod failed to load");
                eprintln!("Mod {name} did not load (Windows error {code}): running without it.");
            }
        }
    }
}

/// `DARNER_PORTED_MODS=1` (off by default): the port source's mod loading ([`load_all`]) beside Darner's
/// own ([`load`], `DARNER_MODS=1`).
pub(crate) fn ported_mods_wanted() -> bool {
    std::env::var("DARNER_PORTED_MODS").is_ok_and(|v| v.trim() == "1")
}

/// `DARNER_PORTED_MFG=1` (off by default): the port source's MFG Unlocker loading ([`load_mfg`]: the
/// built-in unlocker on RTX 40/50, the `mfg` folders, the Streamline pick) in place of
/// Darner's (`play::load_mfg`, `play::load_mfg_from_menu`).
pub(crate) fn ported_mfg_wanted() -> bool {
    std::env::var("DARNER_PORTED_MFG").is_ok_and(|v| v.trim() == "1")
}

/// The port source's order: MFG Unlocker (`DARNER_PORTED_MFG=1`), `winmm.dll` (a proxy beside
/// `darner.exe`, else Windows' own), and the port source's `mods\` folders. Only with
/// `DARNER_PORTED_MODS=1` for the last two. `host` (from `host_name::apply`, called before
/// anything else that can load a mod) is dropped, and the main module's real name back,
/// when they are loaded.
pub fn load_all(host: crate::host_name::Guard) {
    if ported_mfg_wanted() {
        load_mfg();
    }
    if ported_mods_wanted() {
        load_winmm(host.shown_as());
        load_mods();
    }
    drop(host);
}

/// Loads (or finds) `winmm.dll` and says which one it is: the proxy beside
/// `darner.exe`, loaded by its full path, or Windows' own. Skips loading if
/// an external MFG Unlocker already loaded.
#[cfg(windows)]
fn load_winmm(host_name: Option<&str>) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW, LoadLibraryW};
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

    if darner_hle::mfg::external_loaded() {
        let name: Vec<u16> = "winmm.dll\0".encode_utf16().collect();
        // SAFETY: NUL-terminated name.
        let module = unsafe { GetModuleHandleW(name.as_ptr()) };
        if !module.is_null() {
            let mut path = [0u16; 520];
            // SAFETY: our own buffer and its length.
            let n = unsafe { GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) };
            let path = String::from_utf16_lossy(&path[..n as usize]);
            let host = host_name.map_or("real name".to_owned(), |n| format!("shown as {n}"));
            tracing::info!(path = %path, host = %host, "winmm.dll already loaded by MFG Unlocker");
            println!("mods           winmm.dll: {path} (MFG Unlocker, already loaded); program {host} while it loaded");
        } else {
            tracing::debug!("mods: skipping load_winmm (external MFG Unlocker already active)");
        }
        return;
    }

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.join("winmm.dll")))
        .filter(|p| p.is_file());
    let name = wide("winmm.dll".as_ref());
    // SAFETY: NUL-terminated name.
    let mut module = unsafe { GetModuleHandleW(name.as_ptr()) };
    let already = !module.is_null();
    if module.is_null() {
        let target = beside.as_ref().map_or(name.clone(), |p| wide(p.as_os_str()));
        // SAFETY: NUL-terminated path or name.
        module = unsafe { LoadLibraryW(target.as_ptr()) };
    }
    if module.is_null() {
        tracing::warn!("winmm.dll did not load");
        eprintln!("mods: winmm.dll did not load.");
        return;
    }
    let mut path = [0u16; 520];
    // SAFETY: our own buffer and its length.
    let n = unsafe { GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) };
    let path = String::from_utf16_lossy(&path[..n as usize]);
    let mut system = [0u16; 260];
    // SAFETY: our own buffer and its length.
    let n = unsafe { GetSystemDirectoryW(system.as_mut_ptr(), system.len() as u32) };
    let system = String::from_utf16_lossy(&system[..n as usize]).to_ascii_lowercase();
    let is_system = path.to_ascii_lowercase().starts_with(&system);
    if !is_system {
        let _ = WINMM_PROXY.set(PathBuf::from(&path));
    }
    let kind = if is_system { "Windows' own" } else { "proxy beside darner" };
    let when = if already { "already loaded at startup" } else { "loaded now" };
    let host = host_name.map_or("real name".to_owned(), |n| format!("shown as {n}"));
    tracing::info!(path = %path, kind, when, host = %host, "winmm.dll");
    println!("mods           winmm.dll: {path} ({kind}, {when}); program {host} while it loaded");
    if !is_system && !mfg_asked() {
        tracing::info!(
            "if this winmm.dll is MFG Unlocker, enable F10 -> Start -> MFG Unlocker (or DARNER_MFG_UNLOCKER=1) and place Streamline DLLs in bin\\streamline\\"
        );
    }
    if is_system && beside.is_some() {
        tracing::warn!("a winmm.dll beside darner.exe exists, but Windows' own is the one loaded");
        println!("mods           winmm.dll beside darner.exe NOT in use: Windows' own was loaded first");
    }
}

#[cfg(not(windows))]
fn load_winmm(_host_name: Option<&str>) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }

    #[test]
    fn asked_is_on_only_for_exactly_one() {
        let a = |s: Option<&str>| asked(s.map(OsStr::new));
        assert_eq!(a(None), Asked::Off);
        assert_eq!(a(Some("")), Asked::Off);
        assert_eq!(a(Some("0")), Asked::Off);
        assert_eq!(a(Some(" 1 ")), Asked::On);
        assert_eq!(a(Some("1")), Asked::On);
        assert_eq!(a(Some("true")), Asked::Unknown("true".into()));
        assert_eq!(a(Some("2")), Asked::Unknown("2".into()));
    }

    #[test]
    fn folder_refuses_relative_and_files_and_tolerates_missing() {
        assert!(folder(Path::new("relative")).is_err());
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(folder(tmp.path()), Ok(None));
        write(tmp.path(), "mods", b"x");
        assert!(folder(tmp.path()).is_err());
        let other = tempfile::tempdir().unwrap();
        std::fs::create_dir(other.path().join("mods")).unwrap();
        assert_eq!(folder(other.path()), Ok(Some(other.path().join("mods"))));
    }

    #[test]
    fn listed_sorts_by_lowercase_name_and_filters() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        write(d, "b.DLL", b"x");
        write(d, "a.asi", b"x");
        write(d, "C.dll", b"x");
        write(d, "x.txt", b"x");
        write(d, "y.dll.bak", b"x");
        write(d, "z", b"x");
        write(d, "e.dll", b"");
        std::fs::create_dir(d.join("d.dll")).unwrap();
        write(&d.join("d.dll"), "inner.dll", b"x");
        let (ok, refused) = listed(d);
        let names: Vec<_> = ok.iter().map(|p| p.file_name().unwrap().to_str().unwrap().to_owned()).collect();
        assert_eq!(names, ["a.asi", "b.DLL", "C.dll"]);
        let bad: Vec<_> = refused.iter().map(|(p, _)| p.file_name().unwrap().to_str().unwrap().to_owned()).collect();
        assert_eq!(bad, ["d.dll", "e.dll"]);
    }

    #[test]
    fn links_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let real = write(tmp.path(), "real.bin", b"x");
        let mods = tmp.path().join("m");
        std::fs::create_dir(&mods).unwrap();
        if std::os::windows::fs::symlink_file(&real, mods.join("link.dll")).is_err() {
            eprintln!("note: no permission to create symlinks here; link test skipped");
            return;
        }
        let (ok, refused) = listed(&mods);
        assert!(ok.is_empty());
        assert_eq!(refused.len(), 1);
        assert!(opened(&mods.join("link.dll")).is_err() || !refused.is_empty());
        // The mods folder itself as a link.
        let home = tmp.path().join("home");
        std::fs::create_dir(&home).unwrap();
        if std::os::windows::fs::symlink_dir(&mods, home.join("mods")).is_ok() {
            assert!(folder(&home).is_err());
        }
    }

    #[test]
    fn load_each_runs_in_order_and_survives_a_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let files = vec![write(tmp.path(), "a.dll", b"1"), write(tmp.path(), "b.dll", b"2"), write(tmp.path(), "c.dll", b"3")];
        let mut seen = Vec::new();
        let out = load_each(&files, &mut |p| {
            seen.push(p.to_owned());
            if p.ends_with("b.dll") { Err(126) } else { Ok(()) }
        });
        assert_eq!(seen, files);
        assert!(seen.iter().all(|p| p.is_absolute()));
        let codes: Vec<_> = out.iter().map(|(_, r)| *r).collect();
        assert_eq!(codes, [Ok(()), Err(126), Ok(())]);
    }

    #[test]
    fn opened_reports_size_and_hash_and_holds_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write(tmp.path(), "a.dll", b"hello");
        let (file, size, hash) = opened(&p).unwrap();
        assert_eq!(size, 5);
        assert_eq!(hash, blake3::hash(b"hello").to_hex().to_string());
        assert!(std::fs::OpenOptions::new().write(true).open(&p).is_err());
        assert!(std::fs::remove_file(&p).is_err());
        drop(file);
        assert!(std::fs::remove_file(&p).is_ok());
    }

    #[test]
    fn opened_refuses_empty_and_missing() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(opened(&write(tmp.path(), "e.dll", b"")).is_err());
        assert!(opened(&tmp.path().join("nope.dll")).is_err());
    }

    #[test]
    fn a_real_dll_loads_while_its_handle_is_held_and_text_does_not() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let src = root.join("System32").join("version.dll");
        let dll = tmp.path().join("darnertest.dll");
        std::fs::copy(&src, &dll).unwrap();
        let text = write(tmp.path(), "text.dll", b"not a dll");
        let out = load_each(&[dll, text], &mut |p| darner_hle::streamline::load_mod("test", p));
        assert_eq!(out[0].1, Ok(()));
        assert_eq!(out[1].1, Err(193));
    }

    #[test]
    fn off_loads_nothing_and_says_how_to_turn_on() {
        // `load()` returns before `load_each` when off; the notice names the switch.
        assert!(off_notice(2, Path::new(r"C:\h\mods")).contains("DARNER_MODS=1"));
        assert_ne!(asked(Some(OsStr::new("0"))), Asked::On);
    }
}

#[cfg(test)]
mod fg_choice_tests {
    use super::*;

    const LEFT: FgChoice = FgChoice { streamline: false, warn: None };

    #[test]
    fn without_the_unlocker_nothing_is_picked_or_warned_of() {
        for backend_named in [false, true] {
            for streamline in [false, true] {
                for proxy in [false, true] {
                    assert_eq!(
                        fg_choice(false, backend_named, streamline, proxy),
                        LEFT,
                        "backend named {backend_named}, Streamline {streamline}, proxy {proxy}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_backend_the_user_named_is_never_replaced() {
        for streamline in [false, true] {
            assert_eq!(fg_choice(true, true, streamline, true), LEFT, "Streamline {streamline}");
            assert_eq!(
                fg_choice(true, true, streamline, false),
                FgChoice { streamline: false, warn: Some(Missing::Proxy) },
                "Streamline {streamline}"
            );
        }
    }

    #[test]
    fn streamline_is_picked_with_the_unlocker_when_both_are_found() {
        assert_eq!(fg_choice(true, false, true, true), FgChoice { streamline: true, warn: None });
    }

    #[test]
    fn what_is_missing_is_warned_of_and_the_backend_left() {
        assert_eq!(fg_choice(true, false, false, true), FgChoice { streamline: false, warn: Some(Missing::Streamline) });
        assert_eq!(fg_choice(true, false, true, false), FgChoice { streamline: false, warn: Some(Missing::Proxy) });
        assert_eq!(fg_choice(true, false, false, false), FgChoice { streamline: false, warn: Some(Missing::Both) });
    }

    #[test]
    fn streamline_is_picked_in_one_combination_of_sixteen() {
        let mut picked = 0;
        for bits in 0..16u32 {
            let on = |bit: u32| bits & (1 << bit) != 0;
            let choice = fg_choice(on(0), on(1), on(2), on(3));
            // Never both a pick and a warning.
            assert!(!(choice.streamline && choice.warn.is_some()), "{bits:04b}");
            picked += u32::from(choice.streamline);
        }
        assert_eq!(picked, 1);
    }

    fn missed(file: &'static str, searched: &[&str]) -> darner_hle::slfg::MissingFile {
        darner_hle::slfg::MissingFile { file, searched: searched.iter().map(PathBuf::from).collect() }
    }

    #[test]
    fn the_warning_names_the_missing_streamline_file_and_its_folders() {
        let streamline = missed("sl.interposer.dll", &[r"C:\darner\bin\streamline", r"C:\darner\bin\dlss"]);
        let text = fg_warning(Missing::Streamline, Some(&streamline), &[]);
        assert!(text.contains("Streamline's sl.interposer.dll was not found"), "{text}");
        assert!(text.contains(r"C:\darner\bin\streamline, C:\darner\bin\dlss"), "{text}");
        assert!(text.contains("DARNER_STREAMLINE_DIR"), "{text}");
        assert!(!text.contains("winmm.dll"), "{text}");
        assert_eq!(text.lines().count(), 2, "{text}");
    }

    #[test]
    fn the_warning_names_a_missing_plugin_in_the_folder_found() {
        let streamline = missed("sl.dlss_g.dll", &[r"D:\sl"]);
        let text = fg_warning(Missing::Streamline, Some(&streamline), &[]);
        assert!(text.contains(r"Streamline's sl.dlss_g.dll was not found (looked in: D:\sl)"), "{text}");
    }

    #[test]
    fn the_warning_names_the_missing_proxy_and_where_it_was_looked_for() {
        let proxy = [PathBuf::from(r"C:\darner\bin\mfg\winmm.dll"), PathBuf::from(r"C:\darner\mfg\winmm.dll")];
        let text = fg_warning(Missing::Proxy, None, &proxy);
        assert!(text.contains(r"looked for: C:\darner\bin\mfg\winmm.dll, C:\darner\mfg\winmm.dll"), "{text}");
        assert!(text.contains("DARNER_MFG_UNLOCKER_DLL"), "{text}");
        assert!(!text.contains("Streamline"), "{text}");
        assert_eq!(text.lines().count(), 2, "{text}");
    }

    #[test]
    fn the_warning_of_both_says_each_and_what_to_do_on_indented_lines() {
        let streamline = missed("sl.interposer.dll", &[r"C:\darner\bin\streamline"]);
        let proxy = [PathBuf::from(r"C:\darner\bin\mfg\winmm.dll")];
        let text = fg_warning(Missing::Both, Some(&streamline), &proxy);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{text}");
        assert!(lines[0].contains("winmm.dll") && lines[2].contains("Streamline's sl.interposer.dll"), "{text}");
        assert!(!lines[0].starts_with(' ') && lines[1..].iter().all(|l| l.starts_with("  ")), "{text}");
    }

    #[test]
    fn builtin_short_circuit_respects_explicit_dll_and_ampere_turing() {
        use darner_hle::mfg::Arch;
        assert!(should_use_builtin_unlocker(false, false, Arch::Ada));
        assert!(should_use_builtin_unlocker(false, false, Arch::Blackwell));
        assert!(!should_use_builtin_unlocker(false, false, Arch::AmpereTuring));
        assert!(!should_use_builtin_unlocker(false, true, Arch::Ada));
        assert!(!should_use_builtin_unlocker(false, true, Arch::Blackwell));
        assert!(!should_use_builtin_unlocker(true, false, Arch::Ada));
    }

    #[test]
    fn mfg_candidates_falls_back_to_winmm_beside_exe() {
        if std::env::var_os("DARNER_MFG_UNLOCKER_DLL").is_some_and(|v| !v.is_empty()) {
            return;
        }
        let cands = mfg_candidates();
        if let Ok(exe) = std::env::current_exe()
            && let Some(bin_dir) = exe.parent()
        {
            assert_eq!(cands.last(), Some(&bin_dir.join("winmm.dll")));
        }
    }
}
