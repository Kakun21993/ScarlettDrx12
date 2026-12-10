use std::path::Path;

use anyhow::{Context, Result};

use crate::{Console, Unimplemented};

#[path = "native_1440p.rs"]
mod native_1440p;

#[path = "heap_budget.rs"]
mod heap_budget;

/// The image folder `images` with `suffix` added to its name, made if it is
/// missing: an image patched further goes beside the others.
fn image_folder_with(images: &Path, suffix: &str) -> Result<std::path::PathBuf> {
    let name = images.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let dir = images.with_file_name(format!("{name}-{suffix}"));
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

#[cfg(any(windows, test))]
const SKIP_CPU_CHECK_ENV: &str = "DARNER_SKIP_CPU_CHECK";

#[cfg(any(windows, test))]
fn skip_cpu_check(value: Option<&str>) -> bool {
    value == Some("1")
}

#[cfg(any(windows, test))]
fn check_cpu_features_with(has_avx2: bool, skip_env: Option<&str>) -> Result<()> {
    if has_avx2 || skip_cpu_check(skip_env) {
        return Ok(());
    }
    anyhow::bail!(
        "this CPU does not support AVX2, which Xbox Series titles require; \
         set {SKIP_CPU_CHECK_ENV}=1 to bypass this check (for example under CPU emulation such as Intel SDE)"
    );
}

/// Pre-flight check of a known build's startup archive (`KnownBuild::startup_archive`):
/// there, readable, and an RPF9 archive ("9FPR"), else an error that names the file.
/// Ported from a contributor's fork.
#[cfg(windows)]
fn check_startup_archive(path: &Path) -> Result<()> {
    use std::io::Read;
    let mut magic = [0; 4];
    std::fs::File::open(path).and_then(|mut file| file.read_exact(&mut magic)).with_context(|| {
        format!(
            "cannot read the startup archive {}: the title stops at its start without it. \
             Check that this file from your package is there and readable",
            path.display()
        )
    })?;
    anyhow::ensure!(
        magic == *b"9FPR",
        "{} is not an RPF9 archive (it starts with {magic:02X?}): the title stops at its start with it. \
         Restore it from your package",
        path.display()
    );
    Ok(())
}

/// `DARNER_ARCHIVE_CHECK=0`: [`check_archives`] is not done.
#[cfg(windows)]
const ARCHIVE_CHECK_ENV: &str = "DARNER_ARCHIVE_CHECK";

/// The package's archives that do not start as RPF9 ones ("9FPR"): every `.rpf` beside the
/// executable and under its `pack` folder. All 22 of Series 1.0.2.1's are RPF9 (counted by
/// a contributor in an upstream report), so one that is not is damaged. In
/// an upstream report a resumed download had left a file of the right size with its first
/// 16 MiB zeroed (`pack\story000_restofworld\story000_restofworld.rpf`), and the title
/// trapped at +0x29defb1 one to four minutes into the start, which names nothing. Blocks
/// zeroed further in are not seen here.
#[cfg(windows)]
fn damaged_archives(title_dir: &Path) -> Vec<std::path::PathBuf> {
    use std::io::Read;
    let is_rpf = |p: &Path| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("rpf"));
    let beside = std::fs::read_dir(title_dir).into_iter().flatten().flatten().map(|e| e.path());
    let pack = walkdir::WalkDir::new(title_dir.join("pack")).into_iter().flatten().map(walkdir::DirEntry::into_path);
    let mut damaged: Vec<std::path::PathBuf> = beside
        .chain(pack)
        .filter(|p| is_rpf(p) && p.is_file())
        .filter(|p| {
            let mut magic = [0; 4];
            !std::fs::File::open(p).and_then(|mut f| f.read_exact(&mut magic)).is_ok_and(|()| magic == *b"9FPR")
        })
        .collect();
    damaged.sort();
    damaged
}

/// The archives of `names` not beside the executable, each with the files there whose name
/// begins as its own and ends in `.rpf`: a second copy of a download is saved as
/// `appdata0 (1).rpf`, which the title never opens (#1190: its stop was the one a missing
/// `appdata0.rpf` gives, until the files were renamed).
#[cfg(windows)]
fn missing_archives(title_dir: &Path, names: &[&str]) -> Vec<(String, Vec<String>)> {
    let present: Vec<String> = std::fs::read_dir(title_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_file())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names
        .iter()
        .filter(|name| !title_dir.join(name).is_file())
        .map(|name| {
            let stem = name.strip_suffix(".rpf").unwrap_or(name).to_ascii_lowercase();
            let mut alike: Vec<String> = present
                .iter()
                .filter(|p| {
                    let p = p.to_ascii_lowercase();
                    p.starts_with(&stem) && p.ends_with(".rpf")
                })
                .cloned()
                .collect();
            alike.sort();
            ((*name).to_owned(), alike)
        })
        .collect()
}

/// Before a known build runs: its archives are beside the executable by their names
/// ([`missing_archives`]) and start as RPF9 ones ([`damaged_archives`]), else an error that
/// names them, unless `DARNER_ARCHIVE_CHECK=0`.
#[cfg(windows)]
fn check_archives(title_dir: &Path, names: &[&str]) -> Result<()> {
    if std::env::var(ARCHIVE_CHECK_ENV).is_ok_and(|v| v.trim() == "0") {
        return Ok(());
    }
    let missing: Vec<String> = missing_archives(title_dir, names)
        .into_iter()
        .map(|(name, alike)| match alike.as_slice() {
            [] => name,
            _ => format!("{name} (there is {}: rename it if it is that archive)", alike.join(", ")),
        })
        .collect();
    anyhow::ensure!(
        missing.is_empty(),
        "{} of the game's archives are not beside {}: {}. The title stops without them. Put the \
         package's archives in the folder of game_scarlett_master.exe (`--set {ARCHIVE_CHECK_ENV}=0` \
         starts anyway)",
        missing.len(),
        title_dir.display(),
        missing.join("; ")
    );
    let damaged = damaged_archives(title_dir);
    let names: Vec<String> =
        damaged.iter().map(|p| p.strip_prefix(title_dir).unwrap_or(p).display().to_string()).collect();
    anyhow::ensure!(
        names.is_empty(),
        "{} of the game's archives do not start as RPF9 archives, so they are damaged (often blocks \
         zeroed by an interrupted or resumed download): {}. The title stops on them later, at an \
         address that names nothing. Restore them from your package (`--set {ARCHIVE_CHECK_ENV}=0` \
         starts anyway)",
        names.len(),
        names.join(", ")
    );
    Ok(())
}

/// Pre-flight check before executing title code: Xbox Series binaries are
/// compiled for Zen 2 and require AVX2.
#[cfg(windows)]
fn check_cpu_features() -> Result<()> {
    #[cfg(target_arch = "x86_64")]
    let has_avx2 = std::arch::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let has_avx2 = true;
    let skip = std::env::var(SKIP_CPU_CHECK_ENV).ok();
    check_cpu_features_with(has_avx2, skip.as_deref())
}

#[cfg(any(windows, test))]
const SKIP_FILE_CHECK_ENV: &str = "DARNER_SKIP_FILE_CHECK";

/// A known build's required files (`darner_game::RequiredFile`) in the
/// package folder `dir`. One that is not there stops the run before the
/// title does, naming it, unless `skip` is `1` or nothing is executed. The
/// title would stop later, with nothing saying why. One of another size is
/// only told: there may be packagings that run with it.
#[cfg(any(windows, test))]
fn check_package_files(
    build: &'static darner_game::KnownBuild,
    dir: &Path,
    execute: bool,
    skip: Option<&str>,
) -> Result<()> {
    let check = darner_game::check_package(build, dir);
    let shown = |path: &str| {
        path.split('/')
            .fold(dir.to_path_buf(), |p, part| p.join(part))
            .display()
            .to_string()
    };
    for (file, size) in &check.other_size {
        println!(
            "package files  {} is {size} bytes, not {} as in a copy that runs: if the title stops while loading, check this file",
            shown(file.path),
            file.size
        );
    }
    if check.missing.is_empty() {
        return Ok(());
    }
    let list: Vec<String> = check
        .missing
        .iter()
        .map(|f| format!("{} is not there: without it {}", shown(f.path), f.without))
        .collect();
    let message = format!(
        "the game's files are incomplete, or from another packaging than this executable: {}. \
         Verify the game's files, or copy them again",
        list.join("; ")
    );
    println!("missing files  {message}");
    if execute && skip != Some("1") {
        anyhow::bail!("{message} ({SKIP_FILE_CHECK_ENV}=1 runs it anyway)");
    }
    Ok(())
}

/// The executable a run was pointed at: the file itself, or, given a folder, the one
/// executable in it (of several, the one whose name begins with `game`).
/// What to tell when the executable is not the retail build that the 1440p
/// and DLSS patches know: often it is that build, changed in place by
/// another tool (an FPS unlock changed 6 bytes and kept the stock file as
/// `.exe.bak`: issue #6 of the public repository). A file beside it whose
/// name begins as the executable's, of the same size, that hashes to the
/// retail build is named.
fn changed_copy(exe: &Path) -> String {
    let len = std::fs::metadata(exe).map_or(0, |m| m.len());
    let stem = exe.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_ascii_lowercase();
    let stock = exe
        .parent()
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| {
            p.as_path() != exe
                && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.to_ascii_lowercase().starts_with(&stem))
                && std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() == len)
        })
        .find(|p| std::fs::read(p).is_ok_and(|bytes| blake3::hash(&bytes).to_hex().as_str() == native_1440p::RETAIL_BUILD));
    match stock {
        Some(stock) => format!(
            "{} is not the unchanged retail executable: it was changed in place (for example by an FPS patch). The unchanged one is {}: copy it back over the changed one. {WITHOUT_THE_1440P_PATCH} (For more than 30 fps, F1's FRAME RATE CAP needs no patch.)",
            exe.display(),
            stock.display()
        ),
        None => format!(
            "{} is not the unchanged retail executable of version 1.0.2.1 (another build, or changed in place, for example by an FPS patch): restore it. {WITHOUT_THE_1440P_PATCH}",
            exe.display()
        ),
    }
}

/// What starts with an executable the 1440p patch does not know ([`changed_copy`]): that patch
/// is what the Series X 2560x1440 picture (`1440`, `1080to1440`) needs, with DLSS on or off,
/// so "DLSS off", as this said before, did not help (#1300).
const WITHOUT_THE_1440P_PATCH: &str = "The 2560x1440 picture needs that file, with DLSS on or off. Without it, \
     set SERIES X PICTURE to 3840X2160 (`DARNER_MENU_RES=4k` in darner-settings.txt) or CONSOLE to SERIES S: \
     those start with this file, though DLSS may then leave the game's own upscaling in place.";

fn title_executable(given: &Path) -> Result<std::path::PathBuf> {
    if !given.is_dir() {
        anyhow::ensure!(given.exists(), "{} does not exist: give the title's executable, or the folder it is in", given.display());
        return Ok(given.to_path_buf());
    }
    let mut exes: Vec<std::path::PathBuf> = std::fs::read_dir(given)
        .with_context(|| format!("listing {}", given.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe")))
        .collect();
    exes.sort();
    let game = |p: &std::path::PathBuf| {
        p.file_name().is_some_and(|n| n.to_string_lossy().to_ascii_lowercase().starts_with("game"))
    };
    if exes.len() > 1 && exes.iter().filter(|p| game(p)).count() == 1 {
        exes.retain(game);
    }
    match exes.as_slice() {
        [one] => Ok(one.clone()),
        [] => anyhow::bail!(
            "{} is a folder with no executable in it: give the title's executable, or the folder it is in",
            given.display()
        ),
        _ => anyhow::bail!("{} is a folder with {} executables in it: give the title's own", given.display(), exes.len()),
    }
}

/// The scene scale to patch the title's `FidelityFX` path in at
/// (`native_1440p::prepare_upscaler`), if at all, and what to say of a
/// change to what was asked.
///
/// `wanted`: something needs that path (DLSS, either frame generation, or
/// `DARNER_FSR_PATH=1`). With DLSS taking the upscalings
/// (`dlss_available`) any scale goes. Without it the title's own `FidelityFX`
/// upscales, and its shipping FSR4 carries the Series S tables only (1280x720
/// or 1920x1080 in, 1920x1080 out): at another size its context is not made
/// and the title, which does not look, divides by zero at its first upscaling
/// (0xc0000094). So without DLSS the path is left out on Series X (a 1440p or
/// 4K output), and on Series S (a 1920x1080 output) the scene is at 1280x720
/// unless it is the output's own size.
#[cfg(windows)]
const fn upscaler_mode(
    wanted: bool,
    dlss_available: bool,
    series_s: bool,
    asked: darner_hle::streamline::Mode,
) -> (Option<darner_hle::streamline::Mode>, Option<&'static str>) {
    use darner_hle::streamline::Mode;
    match (wanted, dlss_available, series_s) {
        (false, _, _) => (None, None),
        (true, true, _) => (Some(asked), None),
        (true, false, false) => (
            None,
            Some(
                "the title's FidelityFX path is left out: without DLSS the title's own FidelityFX upscales, which takes the Series S sizes only (1920x1080 out), and at this output the title stops at its first upscaling; frame generation and DARNER_FSR_PATH need DLSS on Series X",
            ),
        ),
        (true, false, true) if matches!(asked, Mode::Dlaa | Mode::Quality) => (Some(asked), None),
        (true, false, true) => (
            Some(Mode::Quality),
            Some(
                "scene at 1280x720 (quality): without DLSS the title's own FidelityFX upscales, which takes 1280x720 or 1920x1080 in only",
            ),
        ),
    }
}

#[cfg(windows)]
pub fn run(
    exe: &Path,
    unimplemented: Unimplemented,
    strict: bool,
    execute: bool,
    console: Console,
) -> Result<()> {
    use std::sync::Arc;
    use darner_hle::{HleResolver, HostPolicy};
    use darner_loader::{BindReport, UnimplementedPolicy, WithTitleDlls};

    if execute {
        check_cpu_features()?;
        // RAY TRACING on the card's cores where it has them, for both launchers.
        crate::play::prefer_hardware_rt_env();
    }
    // A title that relaunched itself: the old process must be gone first.
    darner_hle::modules::lifecycle::wait_for_previous();
    // Release DualSense adaptive triggers and stop pad rumble if `run` returns
    // normally or unwinds after startup (ported from the port source, commit
    // bb3ce1d).
    struct PadReleaseGuard;
    impl Drop for PadReleaseGuard {
        fn drop(&mut self) {
            darner_hle::modules::gameinput::shutdown();
        }
    }
    let _pad_release = PadReleaseGuard;
    let cfg = darner_core::Config::load()?;
    if let Some(dir) = cfg.prepare_page_files()? {
        darner_hle::modules::xmem::use_page_files(dir);
    }
    if std::env::var("DARNER_CARD_CPU_FILE").as_deref() == Ok("1") {
        // cache_subdir enforces the asset policy; the absolute path survives
        // a title changing its process working directory after startup.
        let folder = match crate::play::linux_tmpfs_mirrors() {
            Some(folder) => folder,
            None => cfg.cache_subdir("cpu-mirrors")?.canonicalize()?,
        };
        darner_hle::cpu_mirror_files(folder)?;
    }
    // `DARNER_RAM_CENSUS=1` (off by default, a measurement): who reserves
    // large regions, seen at ntdll's two allocation entries
    // (`darner_gpu::ramcensus`), and the layer's heap by allocation site
    // from here on. After the settings (which may ask for it), before
    // Streamline, the host device and the title load.
    #[cfg(windows)]
    if execute && darner_hle::ramcensus::on() {
        darner_hle::ramcensus::heap_profile_start();
        let (hooks, refused) = darner_hle::ramcensus::alloc_hooks();
        for h in hooks {
            // SAFETY: an ntdll system-call stub whose first eight bytes are
            // its two moves (checked), no relative operand among them; the
            // hook has its signature and does only what the census needs.
            match unsafe { darner_loader::detour::detour(h.target, &h.entry, &[], h.hook, h.original) } {
                Ok(()) => darner_hle::ramcensus::alloc_hook_placed(),
                Err(e) => println!("ram census     {}: not hooked ({e})", h.name),
            }
        }
        for r in refused {
            println!("ram census     not hooked: {r}");
        }
    }
    // DLSS and frame generation (`DARNER_DLSS`, `DARNER_FRAMEGEN`): Streamline
    // is loaded before anything of the title or the host GPU, and fails soft;
    // only if it offers one of them does the title render through its
    // FidelityFX path, which DLSS takes over (`native_1440p::prepare_upscaler`).
    let mut asked = darner_hle::streamline::Asked::from_env().map_err(anyhow::Error::msg)?;
    asked.series_s = matches!(console, Console::SeriesS);
    // `DARNER_ASPECT` is a Series X choice (F1 hides it on Series S): a value
    // left from Series X would size the Series S UI targets for another
    // width than its UI pool (`ui_pool_s_bytes`) and stop the title at start.
    if asked.series_s && std::env::var_os("DARNER_ASPECT").is_some_and(|v| !v.is_empty()) {
        println!("display        DARNER_ASPECT is left out on Series S (it is a Series X choice)");
        // SAFETY: nothing else reads the environment yet; the output size is
        // first asked for below.
        unsafe { std::env::remove_var("DARNER_ASPECT") };
    }
    // No DLAA on Series S (`Mode::on_console`): the scene stays the title's own 1280x720,
    // also when frame generation alone would keep it at the picture's size.
    if asked.fit_console() {
        println!("upscaling      no DLAA on Series S: its 1920x1080 scene stops the game at the start; the game's 1280x720 (quality) instead");
    }
    // A full-size scene fits only where it is no larger than the title's own:
    // Series X with the 1440p output (below), not its 2160p one nor Series S.
    let output_1440p = ["DARNER_RENDER_1080P", "DARNER_NATIVE_1440P"].iter().any(|v| std::env::var(v).as_deref() == Ok("1"));
    let full_size_fits = matches!(console, Console::SeriesX) && output_1440p;
    let mode = asked.mode.for_scene(full_size_fits);
    if mode != asked.mode {
        println!(
            "upscaling      {} needs a scene the size of the output, which the title has no room for here (only Series X with the 1440p output): {} instead",
            asked.mode.name(),
            mode.name()
        );
        asked.mode = mode;
    }
    // Series S with the larger output (`DARNER_NATIVE_1440P`, and `DARNER_NATIVE_SIZE=3840x2160`)
    // and DLSS: a scene no larger than the 1280x720 the title has room for.
    let s_output = [native_1440p::width(), native_1440p::height()];
    let s_larger = asked.series_s && asked.dlss && output_1440p;
    let mode = if s_larger { asked.mode.for_series_s_output(s_output) } else { asked.mode };
    if mode != asked.mode {
        println!(
            "upscaling      Series S at a {}x{} output: {} instead of {} (a scene of 1280x720 at most)",
            s_output[0],
            s_output[1],
            mode.name(),
            asked.mode.name()
        );
    }
    let mode_asked = std::mem::replace(&mut asked.mode, mode);
    let available = darner_hle::streamline::init(&asked);
    if s_larger && !available.dlss {
        // Without DLSS the title's own FidelityFX sizes the scene (`upscaler_mode`).
        asked.mode = mode_asked;
    }
    // Series S with a larger output but no DLSS (not asked, off, or not available): the scene
    // would be 2560x1440 and the title stops at boot with a scene of 1080 lines or more (cafe,
    // #313). Keep the game's 1920x1080: the output patch is not written. Known here, before
    // any patch: `available.dlss` is what `streamline::init` made of the files and the request.
    if series_s_larger_output_left_out(asked.series_s, output_1440p, available.dlss) {
        println!("display        Series S: DARNER_NATIVE_1440P left out: a larger output needs DLSS (without it the scene would be 2560x1440 and the title stops at boot); the game's 1920x1080 stays");
        // SAFETY: nothing else runs yet; the later readers (the patch below, the draw path) see it unset.
        unsafe {
            for v in ["DARNER_NATIVE_1440P", "DARNER_RENDER_1080P", "DARNER_NATIVE_SIZE"] {
                std::env::remove_var(v);
            }
        }
    }
    let pc_fsr = execute
        && !available.dlss
        && std::env::var("DARNER_PC_FSR").as_deref() == Ok("1")
        && darner_hle::modules::fidelityfx::init_pc(&asked.fidelityfx_dir);
    let pc_fg4 = pc_fsr && asked.fsr_framegen
        && darner_hle::streamline::enable_host_fsr4(&asked.fidelityfx_dir);
    // `DARNER_FSR_PATH=1`: the title's FidelityFX path at DARNER_DLSS_MODE's
    // scale with its own FidelityFX upscaling (no Streamline): DLSS's
    // comparison (Series S only: see `upscaler_mode`).
    let fsr_path = std::env::var_os("DARNER_FSR_PATH").is_some_and(|v| v == "1");
    // (FSR 3 frame generation reads the upscaling's inputs as DLSS Frame
    // Generation does: the title renders through its FidelityFX path too.)
    let (upscaler, changed) = upscaler_mode(
        available.dlss || available.framegen || available.fsr_framegen || pc_fsr || fsr_path,
        // The PC upscaler takes the title's upscalings as DLSS does, so the
        // Series X "no DLSS" refusal is not for it. Passing `available.dlss`
        // alone, as the combine did, left the title's FidelityFX path out
        // and no PC upscaler was ever made (DARNER_PC_FSR=1 run, 2026-11-29:
        // "upscaler available", then no context created). As a contributor's c2717306 had it.
        available.dlss || pc_fsr,
        asked.series_s,
        asked.mode,
    );
    if pc_fsr {
        println!("upscaling      PC FidelityFX; experimental FSR 4 frame generation {}", if pc_fg4 { "requested" } else { "off" });
        if let Some(mode) = upscaler {
            darner_hle::streamline::host_upscale_mode(mode);
        }
    }
    if let Some(why) = changed {
        println!("upscaling      {why}");
    }
    // What this card does for frame generation (also on the picture for the first seconds).
    for (i, line) in darner_hle::streamline::notice_at_start().iter().enumerate() {
        println!("{}{line}", if i == 0 { "frame gen      " } else { "               " });
    }
    let audio = darner_hle::modules::audio::output::startup_notice();
    if !audio.is_empty() {
        let lines: Vec<_> = audio.iter().map(String::as_str).collect();
        for (i, line) in lines.iter().enumerate() {
            println!("{}{line}", if i == 0 { "audio          " } else { "               " });
        }
        darner_hle::start_notice::add(&lines);
    }
    if let Some(mode) = upscaler.filter(|_| fsr_path && !(asked.dlss || asked.framegen)) {
        println!("upscaling      the title's own FidelityFX at the {} scale (DARNER_FSR_PATH=1)", mode.name());
    }
    if asked.dlss || asked.framegen {
        println!(
            "upscaling      DLSS {}, frame generation {}{}",
            if available.dlss { "on" } else if asked.dlss { "asked, not available" } else { "off" },
            if available.framegen { "on" } else if asked.framegen { "asked, not available" } else { "off" },
            upscaler.map(|m| format!(", scene at the {} scale ({})", m.name(), m.scale())).unwrap_or_default()
        );
    }
    if asked.reflex.enabled() || available.reflex {
        println!(
            "latency        NVIDIA Reflex {}{}",
            if available.reflex {
                if asked.reflex.enabled() { asked.reflex.name() } else { "on (with frame gen)" }
            } else {
                "asked, not available"
            },
            if available.reflex { ", pacing CPU submission with PCL markers" } else { "" }
        );
    }
    // A folder in place of the executable: the title's executable in it (reading a folder
    // as a file fails with "Access is denied", which says nothing of the mistake).
    let found = title_executable(exe)?;
    let exe = found.as_path();
    let original = std::fs::read(exe).with_context(|| format!("reading {}", exe.display()))?;
    let mut prepared = darner_loader::prepare(&original)?;
    let hash = prepared.original_hash.to_hex();
    let build = darner_game::identify(&hash);
    match build {
        Some(build) => {
            println!("build          {} ({hash})", build.label);
            // The archive the title opens first: without it, or with another file in its
            // place, the title stops in its package mounts at a breakpoint (+0x2237178)
            // before any window, which names nothing (an upstream report and #12).
            if execute {
                let title_dir = exe.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
                // Every archive of the package first, by name (a look-alike named) and by its
                // start (`missing_archives`, `damaged_archives`), then upstream's check.
                check_archives(title_dir, build.archives)?;
                check_startup_archive(&title_dir.join(build.startup_archive))?;
            }
        }
        None => println!("build          unknown ({hash})"),
    }
    if let Some(build) = build {
        let skip = std::env::var(SKIP_FILE_CHECK_ENV).ok();
        check_package_files(build, exe.parent().unwrap_or(Path::new(".")), execute, skip.as_deref())?;
    }
    // (Not with the title's FidelityFX path asked for: DLSS, frame
    // generation and `DARNER_FSR_PATH` take the title's FidelityFX
    // upscaler, which the known build's patches turn off.)
    apply_title_patches(&mut prepared, build, upscaler.is_none())?;

    // A 1440p output instead of the Series X's 4K one (`native_1440p`): the
    // patched image goes to a folder of its own, beside the stock one.
    let render_1080p = std::env::var("DARNER_RENDER_1080P").as_deref() == Ok("1");
    let native_1440p = render_1080p || std::env::var("DARNER_NATIVE_1440P").as_deref() == Ok("1");
    // The scene's size when the title draws it at the output's (no upscaler),
    // for the budgets a wider one needs (`heap_budget::wide_scene`).
    let mut full_scene = None;
    let images = if native_1440p {
        // Series S: its UI pool grown as well (`native_1440p::prepare`).
        let series_s = matches!(console, Console::SeriesS);
        if upscaler.is_some() && render_1080p {
            println!("display        DARNER_RENDER_1080P is left out: DARNER_DLSS_MODE sets the scene's size");
        }
        let (w, h) = native_1440p::prepare(&mut prepared, render_1080p && upscaler.is_none(), series_s)
            .map_err(|e| if build.is_some() { e } else { e.context(changed_copy(exe)) })?;
        // DLSS off, or at DLAA: the scene is the title's own, at `w`x`h`.
        let dlaa = std::env::var("DARNER_DLSS_MODE").is_ok_and(|m| m.eq_ignore_ascii_case("dlaa"));
        if !series_s && upscaler.is_none() && (!available.dlss || dlaa) {
            full_scene = Some((w, h));
        }
        // The output is the title's own settings' (`native_1440p::prepare`).
        // The host draws the frontend's legacy-canvas triangle by its size
        // (`DARNER_NATIVE_OUTPUT`, `draw.rs`).
        let output = (native_1440p::width(), native_1440p::height());
        // SAFETY: nothing else runs yet; the title reads this later.
        unsafe {
            std::env::set_var("DARNER_NATIVE_1440P", "1");
            std::env::set_var("DARNER_NATIVE_OUTPUT", format!("{}x{}", output.0, output.1));
        }
        // The display mode reported to the title (`dxgi::display_size`)
        // stays the 3840x2160 default, as on Series S, while the image lists
        // it; an output of another shape is listed in its place in the image
        // (`native_1440p::display_mode`), and reported the same.
        if let Some((mode_w, mode_h)) = native_1440p::display_mode(output) {
            // SAFETY: as above, nothing else runs yet.
            unsafe {
                std::env::set_var("DARNER_DISPLAY_MODE", format!("{mode_w}x{mode_h}"));
            }
            println!("display        mode {mode_w}x{mode_h} listed for the title in place of 3840x2160 (window, UI targets and upscaler at the output's size)");
        }
        match upscaler.map(|mode| (mode, native_1440p::prepare_upscaler(&mut prepared, mode))) {
            Some((mode, Ok(()))) => {
                let [rw, rh] = mode.render_size([native_1440p::width(), native_1440p::height()]);
                println!(
                    "display        {}x{} SDR, scene {rw}x{rh} through the title's FidelityFX path ({})",
                    native_1440p::width(),
                    native_1440p::height(),
                    mode.name()
                );
                cfg.cache_subdir(&format!("images/native-{}x{}-upscaler-{}-sdr{}", native_1440p::width(), native_1440p::height(), mode.name(), if series_s { "-s" } else { "" }))?
            }
            other => {
                if let Some((_, Err(e))) = other {
                    println!("upscaling      the title's FidelityFX path was not patched in: {e:#}");
                }
                println!("display        {}x{} SDR, scene {w}x{h}", native_1440p::width(), native_1440p::height());
                cfg.cache_subdir(&format!("images/{}-{}x{}-sdr{}", if render_1080p { "1080p-to" } else if native_1440p::two_thirds_scene() { "two-thirds-to" } else { "native" }, native_1440p::width(), native_1440p::height(), if series_s { "-s" } else { "" }))?
            }
        }
    } else if let Some(mode) = upscaler {
        match native_1440p::prepare_upscaler(&mut prepared, mode) {
            Ok(()) => {
                println!("display        the title's output, scene at {} of it through its FidelityFX path ({})", mode.scale(), mode.name());
                cfg.cache_subdir(&format!("images/upscaler-{}", mode.name()))?
            }
            Err(e) => {
                println!("upscaling      the title's FidelityFX path was not patched in: {e:#}");
                cfg.cache_subdir("images")?
            }
        }
    } else if std::env::var("DARNER_RENDERER_TEMPORAL").as_deref() == Ok("1") {
        match native_1440p::prepare_temporal(&mut prepared) {
            Ok(()) => {
                println!("display        the title's own temporal pass (renderer 6), not its FidelityFX path (DARNER_RENDERER_TEMPORAL=1)");
                cfg.cache_subdir("images/renderer-temporal")?
            }
            Err(e) => {
                println!("display        the renderer was not patched: {e:#}");
                cfg.cache_subdir("images")?
            }
        }
    } else if std::env::var("DARNER_NATIVE_4K").as_deref() == Ok("1") && matches!(console, Console::SeriesX) {
        // The scene at the output's size with no upscaler at all: the stock
        // path, its temporal pass at scale 1 (`prepare_native_scene`). With
        // DLSS on, `DARNER_DLSS_MODE=dlaa` above is the full-size scene.
        match native_1440p::prepare_native_scene(&mut prepared) {
            Ok(()) => {
                println!("display        the title's output, scene at its full size through the title's own temporal pass (no upscaler)");
                cfg.cache_subdir("images/native-scene")?
            }
            Err(e) => {
                println!("display        the full-size scene was not patched in: {e:#}");
                cfg.cache_subdir("images")?
            }
        }
    } else {
        cfg.cache_subdir("images")?
    };
    // Room for a full-size scene on Series X, or for a larger output on
    // Series S (`heap_budget`): the title's render-target heap (both) and its
    // scene pool (both) made bigger, each in a folder of its own beside
    // the others.
    let series_x = matches!(console, Console::SeriesX);
    let rt_heap = if series_x { &heap_budget::SERIES_X } else { &heap_budget::SERIES_S };
    // Series S at 3840x2160 with DLSS: the Series X's sizes unless others are asked for.
    let s_4k = !series_x && s_larger && available.dlss && s_output == [3840, 2160];
    if s_4k {
        println!("display        3840x2160 on Series S is experimental: on a card under 10 GB it may run out of video memory, stutter or crash (one test peaked at 5.6 GB)");
    }
    // A scene wider than the console's 2560x1440 (21:9 or 32:9 with DLSS off
    // or at DLAA): both budgets as big as such a scene was seen to need.
    let wide = full_scene.and_then(heap_budget::wide_scene).filter(|_| series_x);
    if let Some((heap, pool)) = wide {
        println!("memory         a scene wider than 2560x1440: render-target heap {heap} MB, scene pool {pool} MB (unless DARNER_RT_HEAP_MB or DARNER_SCENE_POOL_MB says otherwise)");
    }
    let images = match heap_budget::rt_heap_asked(rt_heap)
        .or(s_4k.then_some(heap_budget::S_4K_RT_HEAP))
        .or(wide.map(|(heap, _)| u64::from(heap) << 20))
    {
        Some(bytes) => match heap_budget::prepare_rt_heap(&mut prepared, rt_heap, bytes) {
            Ok(()) => {
                println!("memory         render-target heap {} MB (stock {} MB)", bytes >> 20, rt_heap.stock_heap >> 20);
                image_folder_with(&images, &format!("rtheap{}", bytes >> 20))?
            }
            Err(e) => {
                println!("memory         the render-target heap was not made bigger: {e:#}");
                images
            }
        },
        None => images,
    };
    let images = match heap_budget::scene_pool_s_asked().or(s_4k.then_some(heap_budget::S_4K_SCENE_POOL)).filter(|_| !series_x) {
        Some(units) => match heap_budget::prepare_scene_pool_s(&mut prepared, units) {
            Ok(()) => {
                println!("memory         scene pool {} MB (stock 297 MB)", units / 16);
                image_folder_with(&images, &format!("scenepool{}", units / 16))?
            }
            Err(e) => {
                println!("memory         the scene pool was not made bigger: {e:#}");
                images
            }
        },
        None => images,
    };
    let images = match heap_budget::scene_pool_asked().or(wide.map(|(_, pool)| pool * 16)).filter(|_| series_x) {
        Some(units) => match heap_budget::prepare_scene_pool(&mut prepared, units) {
            Ok(array) => {
                println!("memory         scene pool {} MB (stock 710 MB), its array of units in a new section at +{array:#x}", units / 16);
                image_folder_with(&images, &format!("scenepool{}", units / 16))?
            }
            Err(e) => {
                println!("memory         the scene pool was not made bigger: {e:#}");
                images
            }
        },
        None => images,
    };
    // A smaller streaming heap (`DARNER_TILE_HEAP_MB`, off without it), for a PC with little RAM.
    let images = match heap_budget::tile_heap_asked().filter(|_| series_x) {
        Some(mb) => match heap_budget::prepare_tile_heap(&mut prepared, mb) {
            Ok(()) => {
                println!("memory         streaming heap {mb} MiB (stock 6236 MiB)");
                image_folder_with(&images, &format!("tileheap{mb}"))?
            }
            Err(e) => {
                println!("memory         the streaming heap was not made smaller: {e:#}");
                images
            }
        },
        None => images,
    };
    // A smaller transient view pool (`DARNER_TRANSIENT_PAGES`, off without it):
    // the title's view heap shrinks with it, and the page census follows.
    let mut transient_pages = None;
    let images = match heap_budget::transient_pages_asked() {
        Some(pages) => match heap_budget::prepare_transient_pages(&mut prepared, pages) {
            Ok(()) => {
                transient_pages = Some(pages);
                let slots = heap_budget::title_view_slots(pages);
                println!(
                    "memory         transient view pool {pages} pages (stock {} pages of 128 KiB found at its size's load); the title's view heap 360,448 + 4,096 x {pages} = {slots} slots (stock {})",
                    heap_budget::STOCK_TRANSIENT_PAGES,
                    heap_budget::title_view_slots(heap_budget::STOCK_TRANSIENT_PAGES)
                );
                #[cfg(windows)]
                darner_hle::viewpages::set_title_slots(slots);
                image_folder_with(&images, &format!("transpages{pages}"))?
            }
            Err(e) => {
                println!("memory         the transient view pool was not made smaller: {e:#}");
                images
            }
        },
        None => images,
    };
    // The port source's own pipeline folder (`DARNER_PIPELINE_CACHE_DIR`, or `pipeline_cache_dir` in the
    // title's settings file) where one is named; else Darner's (`<cache>\pipelines`).
    match ported_pipelines_dir(&cfg, exe) {
        Some(pipelines) => darner_hle::modules::d3d12x::use_shader_cache_in(cfg.cache_subdir("shaders")?, pipelines),
        None => darner_hle::modules::d3d12x::use_shader_cache(cfg.cache_subdir("shaders")?),
    }
    // The port source's graphics pipelines kept made (`DARNER_KEEP_GRAPHICS_PIPELINES=1`, or
    // `keep_graphics_pipelines = on` in the title's settings file): off by default.
    if ported_keep_graphics_pipelines(&cfg, exe) {
        darner_hle::modules::d3d12x::configure_graphics_pipeline_residency(true);
    }
    // The port source's replacement shaders (`shaders/replace`, compiled by `build.rs` into
    // `target\shader-replace`) with `DARNER_PORTED_SHADER_REPLACE=1`, before the title starts.
    // A folder that cannot be read is said, and the run goes on without them.
    if std::env::var("DARNER_PORTED_SHADER_REPLACE").is_ok_and(|v| v.trim() == "1")
        && let Err(e) = darner_hle::modules::d3d12x::shader_replace::open()
    {
        println!("shaders        the port source's replacements not used: {e}");
    }
    // DARNER_DSTORAGE_CACHE=1: decoded BCPack results kept in cache\dstorage.
    if darner_hle::modules::dstorage::cache_on() {
        match cfg.cache_subdir("dstorage") {
            Ok(dir) => darner_hle::modules::dstorage::use_cache(std::path::absolute(&dir).unwrap_or(dir)),
            Err(error) => println!("dstorage cache  off: no folder for it: {error:#}"),
        }
    }
    let image = darner_loader::load(&prepared, &images)?;
    // The port source: the title's watchdog is fed while a draw or dispatch waits for its pipeline
    // (`DARNER_PORTED_WATCHDOG_FEED=1`; Darner tells the watchdog to quit instead,
    // `quiet_title_watchdog`).
    if std::env::var("DARNER_PORTED_WATCHDOG_FEED").is_ok_and(|v| v.trim() == "1")
        && let Some(heartbeat) = darner_loader::watchdog_heartbeat(image.base(), &prepared.original_hash)
    {
        darner_hle::modules::d3d12x::feed_watchdog_at(heartbeat);
    }
    // The program is mapped from the copy `load` wrote: the file's bytes
    // and their patched copy are not read again, and were held for the
    // whole run (two blocks of 114.7 MB each for the title, in
    // physical memory: run 65's memory map).
    let image_name = prepared.file_name();
    drop(prepared);
    // The port source's virtual HUD reads the executable's bytes (`DARNER_PORTED_HOOKS=1`); else they go.
    let original = if execute && ported_hooks_wanted() {
        Some(original)
    } else {
        drop(original);
        None
    };
    darner_hle::runtime::set_main_image(image.base());
    darner_hle::runtime::set_image_path(image.base(), exe);
    println!(
        "mapped at      {:#x} (preferred {:#x})",
        image.base(),
        image.info().image_base
    );
    let resolver = HleResolver::new(if strict {
        HostPolicy::none()
    } else {
        HostPolicy::default()
    });
    let wanted = |dll: &str| title_dll(&resolver.host, dll);
    let title_dir = exe.parent().unwrap_or(Path::new("."));
    // A missing manifest leaves id 0 and no storage quota.
    let manifest =
        std::fs::read_to_string(title_dir.join("MicrosoftGame.config")).unwrap_or_default();
    let title = darner_hle::runtime::Title::from_manifest(&manifest);
    let storage = cfg.data_subdir(&format!("{:08X}/storage", title.id))?;
    println!(
        "title          {:08X}, storage {} ({} MB)",
        title.id,
        storage.display(),
        title.storage_bytes >> 20
    );
    // The console's fixed drives: the package as `G:`, temporary files `T:`.
    darner_hle::modules::files::mount_at('G', title_dir);
    // DARNER_GDEFLATE=count: the GDeflate side stores of the game's archives, counted.
    darner_hle::modules::dstorage::use_side_stores(title_dir);
    let temp =cfg.data_subdir(&format!("{:08X}/temp", title.id))?;
    darner_hle::modules::files::mount_at('T', &temp);
    // The F1 menu's save sharing, and an import it staged put in place before the title runs.
    if let Some(data) = storage.parent()
        && let Some(line) = darner_hle::save_share::start(data, title_dir)
    {
        println!("saves          {line}");
    }
    darner_hle::runtime::set_title(darner_hle::runtime::Title { storage, ..title });
    darner_hle::console::set(match console {
        Console::SeriesX => darner_hle::console::Console::SeriesX,
        Console::SeriesS => darner_hle::console::Console::SeriesS,
    });
    println!("console        {}", darner_hle::console::current().name());
    // The port source's `--card-budget` (or its settings menu's): the card's memory the layer goes by.
    if let Some(mb) = ported_budgets_asked().1 {
        darner_hle::cardmem::ask(Some(mb << 20));
    }
    let dlls = darner_loader::load_title_dlls(image.info(), title_dir, &images, &wanted)?;
    for (name, dll) in &dlls {
        println!("title dll      {name} at {:#x}", dll.base());
        darner_hle::runtime::set_image_path(dll.base(), &title_dir.join(name));
    }
    let imported: Vec<&str> = image
        .info()
        .imports
        .iter()
        .map(|m| m.dll.as_str())
        .collect();
    let mapped: Vec<&str> = dlls.iter().map(|(name, _)| name.as_str()).collect();
    let absent = absent_title_dlls(&imported, &mapped, &wanted);
    if !absent.is_empty() {
        let message = format!(
            "{} not in {}, and neither the host nor Darner provides {}: the package is \
             incomplete; copy every file of the package next to the executable",
            absent.join(", "),
            title_dir.display(),
            if absent.len() == 1 { "it" } else { "them" },
        );
        println!("missing dlls   {message}");
        // None of their imports can be bound, so the title stops at its first
        // call into one (the game, build 1.0.2.1, at +0x2237178 during
        // System Init, #930) with nothing saying why. Stubs only if asked for.
        if execute && matches!(unimplemented, Unimplemented::Trap) {
            anyhow::bail!(
                "the title's own DLLs are missing: {message} (`--unimplemented zero` runs it anyway)"
            );
        }
    }

    let policy = match unimplemented {
        Unimplemented::Trap => UnimplementedPolicy::Trap,
        Unimplemented::Zero => UnimplementedPolicy::ReturnZero,
    };
    let with_dlls = WithTitleDlls {
        inner: &resolver,
        dlls: &dlls,
    };
    // The title's Bink exports go through the movie skipper when
    // DARNER_SKIP_BINK asks for it (bound as before otherwise); beneath
    // the FidelityFX interposer, which only looks at its own DLL.
    let with_dlls = darner_hle::modules::bink::SkipMovies { inner: &with_dlls };
    // The builder's two methods get wrappers when compacted sizes are
    // answered; every other import binds as before.
    #[cfg(windows)]
    let with_dlls = BuilderWatch(&with_dlls);
    let show = |name: &str, report: BindReport| {
        println!(
            "bound          {name}: {} hle, {} host, {} title, {} missing",
            report.hle,
            report.host,
            report.title,
            report.missing.len()
        );
        for m in &report.missing {
            println!("  missing      {}!{}", m.dll, m.symbol);
        }
    };
    for (name, dll) in &dlls {
        show(name, dll.bind_imports(&with_dlls, policy)?);
    }
    let exe_name = exe.file_name().unwrap_or_default().to_string_lossy();
    // The title's FidelityFX calls go through ours when DLSS or frame
    // generation is on (bound as before otherwise).
    let interposed = darner_hle::modules::fidelityfx::Interpose { inner: &with_dlls };
    show(&exe_name, image.bind_imports(&interposed, policy)?);
    // `DARNER_HOOKS_CHECK=1` (off by default): reads the entry bytes of every hook site
    // of the known build's table (`darner_game::hooks`, from the port source) out of the loaded
    // image and says how many match. Writes nothing and installs nothing; it comes
    // before every change below.
    #[cfg(windows)]
    if execute && std::env::var("DARNER_HOOKS_CHECK").as_deref() == Ok("1") {
        if let Some((build, hooks)) = build.and_then(|b| b.hooks().map(|h| (b, h))) {
            let size = image.info().size_of_image as usize;
            let base = image.base();
            let read = |rva: usize, len: usize| {
                let end = rva.checked_add(len)?;
                if end > size {
                    return None;
                }
                // SAFETY: inside the mapped image, which stays mapped.
                Some(unsafe { std::slice::from_raw_parts((base + rva) as *const u8, len) }.to_vec())
            };
            let line = hooks.check(build.patches, read).line();
            println!("hooks check    {line}");
            hooks_check_note(&line);
        } else {
            println!("hooks check    no hook table for this build");
            hooks_check_note("no hook table for this build");
        }
    }
    // `DARNER_RECORDING_THREADS=6|7|8` (unset: from the machine, 8 from 8 work
    // units, 6 from 6; `=title` or `=5`: the title's own) or
    // `DARNER_TITLE_ASYNC_COMPUTE=0` (off by default): more recording threads,
    // or the title's async compute off (`subrender`, from the port source). Before any other hook or patch of the code
    // after loading: it aims the title's instructions at moved arrays, and a
    // detour's copy of some would not follow.
    #[cfg(windows)]
    if execute {
        crate::subrender::install(hash.as_str(), image.base());
        // `DARNER_RANGE_ALLOCATOR_FIX=0` (on by default): the title's range
        // allocator's slot ensure under its own lock and its free-node check
        // rejecting -1 (`range_allocator`, from the base via the port source).
        crate::range_allocator::install(hash.as_str(), image.base());
        // `DARNER_AUDIO_LOCK_FIX=0` (on by default): the title's audio mix
        // without an output stream gives its lock back (`audio_lock`, from
        // the port source).
        crate::audio_lock::install(hash.as_str(), image.base());
        // `DARNER_RECORD_GUARD=0` (on by default): the title's record sets
        // kept from passing their 16-bit capacity, which writes below their
        // buffer (`record_guard`, from the port source).
        crate::record_guard::install(hash.as_str(), image.base());
        // `DARNER_RAIN_RANGE=0` (on by default): the height map's build reads
        // the rain collision range copied with its view at the phase's
        // prepare (`rain_range`, from the port source).
        crate::rain_range::install(hash.as_str(), image.base());
        // `DARNER_HW_RT=1` (the in-place host is the default; `=legacy` for the other): the
        // title's ray-tracing structure memory is host buffers, the
        // structures built in it (`bvh_memory`, from the port source).
        crate::bvh_memory::install(hash.as_str(), image.base());
        // Upstream's port (`DARNER_RECORD_THREADS`, off by default): nothing
        // while ours above is asked for (and ours, unset, steps aside for
        // this one).
        crate::subrender_up::recording_threads(hash.as_str(), image.base());
    }
    // `DARNER_PIECES=1` (off by default): streamed buffers as pieces of our
    // card buffers (`pieces`, from the port source): six functions replaced, thirteen
    // loads rewritten. Where the port source places it: after the moved arrays above
    // (none of its sites is theirs) and before every other hook and patch, so
    // its compares see the build's own bytes. The stream pager's detours
    // below tell it the releases.
    #[cfg(windows)]
    if execute && darner_hle::pieces::on() {
        match build.and_then(darner_game::KnownBuild::hooks) {
            Some(hooks) => {
                if let Err(e) = crate::pieces::install_with_title_pager(hooks, image.base()) {
                    darner_hle::heap_announce::say(true, format_args!("DARNER_PIECES=1: {e}; nothing is placed"));
                }
            }
            None => darner_hle::heap_announce::say(true, format_args!("DARNER_PIECES=1: no hook table for this build; nothing is placed")),
        }
    }
    // Prompts follow the settings: keyboard keys when CONTROLS is KEYBOARD or
    // MOUSE AND KEYBOARD is on, PlayStation buttons when CONTROLS is DUALSENSE
    // or DARNER_PROMPTS is playstation, or a PlayStation pad is connected at
    // the start (unless DARNER_PROMPTS is xbox), the title's own Xbox
    // pictures otherwise. (Keys used to be drawn unless DARNER_PROMPTS said
    // otherwise, so players on a pad saw keys.)
    if execute && keyboard_selected() {
        redraw_prompts(&image, build, darner_game::prompts::Style::KeyCaps);
    } else if execute && playstation_selected() {
        redraw_prompts(&image, build, darner_game::prompts::Style::PlayStation);
    } else if execute {
        println!(
            "prompts        gamepad pictures: CONTROLS is not KEYBOARD or DUALSENSE, MOUSE AND KEYBOARD is off, DARNER_PROMPTS is not playstation and no PlayStation pad is connected (or DARNER_PROMPTS is xbox)"
        );
    }
    // `DARNER_VIEW_FINISH_GUARD=0` (on by default): the view-finish job's
    // endless probe of the frame's instance map kept from turning for ever
    // (`heap_events::view_finish_guard`, from the port source).
    // Before the heap-event detours, which then leave its detour in place.
    #[cfg(windows)]
    if execute {
        match build.and_then(darner_game::KnownBuild::hooks) {
            Some(hooks) => crate::heap_events::view_finish_guard(hooks, image.base()),
            None => darner_hle::heap_announce::say(true, format_args!("hook: no hook table for this build (view finish guard); nothing is placed")),
        }
    }
    // `DARNER_TRANSIENT_CENSUS=1` (off by default, logging only): the census of
    // the title's transient pool reads the pool's globals (no hook is placed;
    // the heap events below, when asked for, also tell it the pages enqueued).
    #[cfg(windows)]
    if execute && darner_hle::transient_census::on() {
        match build.and_then(darner_game::KnownBuild::hooks).and_then(|h| h.heap_events) {
            Some(events) => {
                let (tp, base) = (&events.transient, image.base());
                darner_hle::transient_census::globals(base + tp.pool_base, base + tp.pool_size, base + tp.page_count, base + tp.page_size);
                println!("transient pool census on (DARNER_TRANSIENT_CENSUS=1): a line every 5 s");
            }
            None => println!("transient pool census: no hook table for this build (DARNER_TRANSIENT_CENSUS)"),
        }
    }
    // `DARNER_TABLE_BUFFERS=census` (off by default, logging only): the census
    // of the title's table buffer entries tells tables in the transient pool
    // by the same globals (given once; a second giving is ignored).
    #[cfg(windows)]
    if execute && darner_hle::table_buffers::census() {
        if let Some(events) = build.and_then(darner_game::KnownBuild::hooks).and_then(|h| h.heap_events) {
            let (tp, base) = (&events.transient, image.base());
            darner_hle::transient_census::globals(base + tp.pool_base, base + tp.pool_size, base + tp.page_count, base + tp.page_size);
        }
        println!("table buffers census on (DARNER_TABLE_BUFFERS=census): a line every 5 s");
    }
    // `DARNER_TRANSIENT_PAGES` (off by default): whether the title made the
    // pool it was patched for, told once `transient_pool_init` has run.
    #[cfg(windows)]
    if execute && let Some(pages) = transient_pages {
        match build.and_then(darner_game::KnownBuild::hooks).and_then(|h| h.heap_events) {
            Some(events) => {
                let tp = events.transient;
                heap_budget::check_transient_pages(image.base() + tp.page_count, image.base() + tp.page_size, pages);
            }
            None => println!("transient pool: no hook table for this build; the page count is not checked"),
        }
    }
    // `DARNER_HEAP_ANNOUNCE=check|replace` with `DARNER_HEAP_TWIN=1` (both off by
    // default): the detours that hear the title's statements of graphics heap
    // writes (`heap_events`, from the port source), placed before the title runs.
    // Without the switches nothing is placed.
    #[cfg(windows)]
    if execute && darner_hle::heap_announce::asked() {
        match build.and_then(darner_game::KnownBuild::hooks) {
            Some(hooks) => crate::heap_events::heap_announce_events(hooks, image.base()),
            None => darner_hle::heap_announce::say(true, format_args!("DARNER_HEAP_ANNOUNCE: no hook table for this build; nothing is placed")),
        }
    }
    // `DARNER_STREAM_PAGER=count` or `DARNER_STREAMED_FINAL=1` (both off by
    // default): detours on the title's streaming pager (`stream_pager`, from
    // the port source's hook tables) that count its calls or tell `streamed`; with
    // `DARNER_PIECES=1` they also tell the pieces.
    #[cfg(windows)]
    if execute
        && (std::env::var("DARNER_STREAM_PAGER").as_deref() == Ok("count")
            || darner_hle::streamed::on()
            || crate::pieces::told())
    {
        match build.and_then(darner_game::KnownBuild::hooks) {
            Some(hooks) => crate::stream_pager::stream_pager(hooks, image.base()),
            None => darner_hle::heap_announce::say(true, format_args!("DARNER_STREAM_PAGER, DARNER_STREAMED_FINAL: no hook table for this build; nothing is placed")),
        }
    }
    // The known build's graphics heap, for `DARNER_HEAP_TWIN=1` (experimental,
    // off by default): with the switch off, or for another build, nothing
    // changes (`darner-gpu`'s `heap_twin`).
    #[cfg(windows)]
    if execute && let Some(heap) = build.and_then(|b| b.graphics_heap) {
        darner_hle::heap_twin_layout(heap.total, heap.prefix, heap.kind);
    }
    // `DARNER_CBV_ALIGN=1|2` with `DARNER_HEAP_TWIN=1` (experimental, off by
    // default): the known build's constant buffers placed at 256 bytes
    // (`darner_loader::cbv_align`), each place checked first.
    #[cfg(windows)]
    if execute
        && let Some(cbv) = build.and_then(|b| b.cbv_align)
        && darner_hle::cbv_align_level() > 0
    {
        use darner_loader::cbv_align::{Detour, Plan, Swap, install};
        let swap = |p: &darner_game::CodePatch| Swap { name: p.name, rva: p.rva as usize, expect: p.expect, write: p.write };
        let plan = Plan {
            pool: cbv.pool.iter().map(swap).collect(),
            view_block: Some(swap(&cbv.view_block)),
            heap_shifts: cbv.heap_shifts.iter().map(swap).collect(),
            heap_rounds: cbv.heap_rounds.iter().map(|d| Detour { name: d.name, rva: d.rva as usize, expect: d.expect, body: d.body }).collect(),
        };
        let level = darner_hle::cbv_align_level();
        let size = image.info().size_of_image as usize;
        // SAFETY: the original executable's hash matched this build; the
        // image stays mapped and nothing of it has run yet.
        let done = unsafe { install(image.base(), size, level, &plan) };
        println!(
            "constants      at 256 bytes (DARNER_CBV_ALIGN={level}): {} of {} pool places{}",
            done.pool,
            plan.pool.len(),
            if level >= 2 { format!(", per-view block {}, material heap {}", if done.view_block { "changed" } else { "left" }, if done.heap { "changed" } else { "left" }) } else { String::new() }
        );
    }
    if execute {
        let size = image.info().size_of_image as usize;
        // (`auto`: the known build's places, from `darner-game`.)
        let known = build.map_or(&[][..], |b| b.write_sites);
        // SAFETY: the image stays mapped, and nothing of it has run yet.
        unsafe { darner_loader::write_sites::apply_asked(&image_name, image.base(), size, known) };
    }
    // `DARNER_STREAM_ARENA=1` (experimental, off by default): the known
    // build's streaming pager replaced by an arena committed as it is handed
    // out (`darner_hle::pager`), in place of the title's physical pool, and
    // right after it the title's mip streaming functions by the port
    // source's (`crate::mips::install`), as the port source runs its arena:
    // without them the title's mip streaming reads the pool's page table the
    // arena never builds. Neither is placed unless both can be.
    // `DARNER_STREAM_BUDGET_MB=n` (off by default): the title's stream pool
    // and its category budgets lowered to n MB at the pager's init.
    #[cfg(windows)]
    if execute && !darner_hle::pager::wanted() && darner_hle::pager::budget_wanted() > 0 {
        match build.and_then(|b| b.stream_pager) {
            None => println!("stream budget  not for this build (DARNER_STREAM_BUDGET_MB)"),
            Some(p) => {
                let base = image.base();
                let asked = darner_hle::pager::budget_wanted();
                // SAFETY: the original executable's hash matched this build;
                // the image stays mapped and nothing of it has run yet.
                match unsafe {
                    darner_hle::pager::lower_budget(base + p.init.rva as usize, p.init.entry, base + p.budget as usize, base + p.categories as usize, asked)
                } {
                    Ok(()) => println!("stream budget  the title's stream pool at most {} MB (DARNER_STREAM_BUDGET_MB)", asked >> 20),
                    Err(e) => println!("stream budget  not placed: {e}"),
                }
            }
        }
    }
    #[cfg(windows)]
    if execute && darner_hle::pager::wanted() {
        let mips = crate::mips::check(hash.as_str(), image.base());
        match build.and_then(|b| b.stream_pager) {
            None => println!("stream arena   not for this build: the title's pager stays (DARNER_STREAM_ARENA=1)"),
            Some(_) if mips.is_err() => {
                let e = mips.as_ref().err().map_or("", String::as_str);
                println!("stream arena   not placed: the mip streaming replacements cannot be: {e} (DARNER_STREAM_ARENA=1)");
            }
            Some(p) => {
                let base = image.base();
                let f = |t: darner_game::TitleFn| (base + t.rva as usize, t.entry);
                let a = |rva: u32| base + rva as usize;
                let c = p.readback_calls;
                let hooks = darner_hle::pager::Hooks {
                    title: darner_hle::pager::Title {
                        lock: a(p.lock),
                        lock_fn: a(p.lock_fn),
                        unlock_fn: a(p.unlock_fn),
                        used: a(p.used),
                        budget: a(p.budget),
                        starved: a(p.starved),
                        peak: a(p.peak),
                    },
                    init: f(p.init),
                    alloc_map: f(p.alloc_map),
                    free_map: f(p.free_map),
                    span_encode: f(p.span_encode),
                    readback_dest: f(p.readback_dest),
                    readback_calls: [
                        a(c.substitute),
                        a(c.blocks),
                        a(c.bits),
                        a(c.getter),
                        a(c.set_getter),
                        a(c.copy_wanted),
                        a(c.new16),
                        a(c.plain_size),
                    ],
                    prereserved: a(p.prereserved),
                    prereserved_size: a(p.prereserved_size),
                    window_a: a(p.window_a),
                    window_size: a(p.window_size),
                    window_b: a(p.window_b),
                };
                // SAFETY: the original executable's hash matched this build;
                // the image stays mapped and nothing of it has run yet.
                match unsafe { darner_hle::pager::replace(hooks) } {
                    Ok(()) => {
                        println!("stream arena   the title's pager is replaced: streamed memory committed as handed out (DARNER_STREAM_ARENA=1)");
                        // Right after the pager, as the port source orders
                        // them (its `run`: `stream_pager`, then `mips::install`).
                        if let Err(e) = crate::mips::install(hash.as_str(), image.base()) {
                            // (Checked above: the replacements matched.)
                            anyhow::bail!("the mip streaming replacements could not be placed after the stream arena: {e}");
                        }
                    }
                    Err(e) => println!("stream arena   not placed: {e}"),
                }
            }
        }
    }
    // `DARNER_WC_ON_DEMAND=1` (off by default): the title's write-combined
    // heap only reserved, its pages committed as its allocator hands them
    // out and given back as it frees them (`darner_hle::wcdemand`).
    #[cfg(windows)]
    if execute && darner_hle::wcdemand::wanted() {
        match build.and_then(|b| b.wc_heap) {
            None => println!("wc heap        not for this build: committed whole (DARNER_WC_ON_DEMAND=1)"),
            Some(h) => {
                let base = image.base();
                let f = |t: darner_game::TitleFn| (base + t.rva as usize, t.entry);
                // SAFETY: the original executable's hash matched this build;
                // the image stays mapped and nothing of it has run yet.
                match unsafe { darner_hle::wcdemand::install(base + h.allocator as usize, f(h.alloc), f(h.free)) } {
                    Ok(()) => println!("wc heap        committed as the title allocates from it (DARNER_WC_ON_DEMAND=1)"),
                    Err(e) => println!("wc heap        not hooked, committed whole: {e}"),
                }
            }
        }
    }
    // No vignette when aiming or moving fast (DARNER_NO_AIM_VIGNETTE=1), no
    // lens flare (DARNER_NO_LENS_FLARE=1).
    #[cfg(windows)]
    if execute {
        use darner_loader::vi_patch::{Patched, apply_aim_vignette, apply_lens_flare};
        let size = image.info().size_of_image as usize;
        type Apply = unsafe fn(usize, usize) -> Patched;
        let asked: [(&str, &str, Apply); 2] = [
            ("DARNER_NO_AIM_VIGNETTE", "no vignette when aiming or moving fast", apply_aim_vignette),
            ("DARNER_NO_LENS_FLARE", "no lens flare", apply_lens_flare),
        ];
        for (name, what, apply) in asked {
            if std::env::var(name).as_deref() != Ok("1") {
                continue;
            }
            // SAFETY: the image stays mapped, and nothing of it has run yet.
            match unsafe { apply(image.base(), size) } {
                Patched::Done => println!("title patch    {what} ({name}=1)"),
                Patched::Differs => println!("title patch    {name} left out: the title's bytes are not the ones expected (another build?)"),
                Patched::Failed(why) => println!("title patch    {name} left out: {why}"),
            }
        }
    }
    // DARNER_WEATHER=classic (off unless set): the weather walks every
    // weather type instead of the stuck cycle (`darner_loader::weather`, from
    // the port source after ZiZc3's VI-Patch).
    #[cfg(windows)]
    if execute {
        use darner_hle::heap_announce as log;
        use darner_loader::vi_patch::Patched;
        match darner_loader::weather::asked() {
            Ok(false) => {}
            Err(other) => log::say(true, format_args!("hook: DARNER_WEATHER={other} is not known (off, classic): weather left as the title has it")),
            Ok(true) => {
                let size = image.info().size_of_image as usize;
                // SAFETY: the image stays mapped, and nothing of it has run yet.
                match unsafe { darner_loader::weather::apply_classic(image.base(), size) } {
                    Patched::Done => log::info(format_args!(
                        "hook: weather walks every weather type, not the stuck cycle; seasons and story chapters not followed (DARNER_WEATHER=classic, after ZiZc3's VI-Patch)"
                    )),
                    Patched::Differs => log::say(true, format_args!("hook: DARNER_WEATHER=classic left out: the title's bytes are not the ones expected (another build?)")),
                    Patched::Failed(why) => log::say(true, format_args!("hook: DARNER_WEATHER=classic left out: {why}")),
                }
            }
        }
    }
    // Descriptor heap hooks (DARNER_HEAP_HOOKS=1): every store of the title's
    // into its view heap goes through our view of its pages and notes its
    // slots, so a round of the heaps' records reads those slots and no others
    // (`darner-gpu`'s `heap_hooks`). All of them or none: a site whose bytes
    // differ leaves the title as it is, and says which.
    #[cfg(windows)]
    if execute && darner_hle::heap_hooks::on() {
        use darner_loader::heap_sites::{apply, sites};
        let size = image.info().size_of_image as usize;
        let sites = sites();
        // SAFETY: the image stays mapped, nothing of it has run yet, and the
        // cells and the call are statics of `darner-gpu`.
        match unsafe { apply(image.base(), size, darner_hle::heap_hooks::cells_address(), darner_hle::heap_hooks::resolve_address(), &sites) } {
            Ok((hooked, mirror)) => {
                println!("heap hooks: {} places of the title's stores into its view heap hooked", hooked.len());
                darner_hle::heap_hooks::hooked(image.base(), size, hooked.iter().map(|h| (h.span, h.stub, h.len)).collect(), mirror);
                // The trace of the writers no hook took, beside the crash log.
                darner_hle::heap_hooks::trace_to(temp.with_file_name("heap-writers.tsv"));
            }
            Err(why) => {
                println!("heap hooks: off for this executable: {why}");
                darner_hle::heap_hooks::refused(&why);
            }
        }
    }
    // DARNER_TABLEFILL=1 (experimental, off by default): the title's two
    // descriptor table fills tell which tables a bind has just filled, so a
    // draw's table entries known up to date are skipped as a group
    // (`darner-gpu`'s `tablefill`). Another build, or a fill whose bytes
    // differ: nothing changes.
    #[cfg(windows)]
    if execute && darner_hle::tablefill::wanted() {
        match build.and_then(|b| b.table_fills) {
            None => println!("table fills    not for this build (DARNER_TABLEFILL)"),
            Some(fills) => {
                let base = image.base();
                let at = |f: darner_game::TitleFn| (base + f.rva as usize, f.entry);
                // SAFETY: the original executable's hash matched this build;
                // the image stays mapped and nothing of it has run yet.
                match unsafe { darner_hle::tablefill::install([at(fills[0]), at(fills[1])]) } {
                    Ok(()) => println!("table fills    hooked: draws skip table entries known up to date (DARNER_TABLEFILL=1)"),
                    Err(e) => println!("table fills    not placed: {e}"),
                }
            }
        }
    }
    // First-person view (DARNER_FIRST_PERSON=1, off by default): the
    // title's camera selector holds the first-person camera when the view
    // mode says so (`darner_hle::firstperson`). Another build: nothing.
    #[cfg(windows)]
    if execute && darner_hle::firstperson::wanted() {
        match build.and_then(|b| b.first_person) {
            None => println!("first person  not for this build (DARNER_FIRST_PERSON)"),
            Some(fp) => {
                let base = image.base();
                // SAFETY: the original executable's hash matched this build;
                // the image stays mapped and nothing of it has run yet.
                match unsafe {
                    darner_hle::firstperson::install((base + fp.select.rva as usize, fp.select.entry), base + fp.view_state as usize, fp.view_mode_at as usize)
                } {
                    Ok(()) => {}
                    Err(e) => println!("first person  not installed: {e}"),
                }
            }
        }
    }
    // The frame rate. DARNER_FRAME_INTERVAL_MS, or else
    // DARNER_FRAME_INTERVAL_US (the launcher's no-cap default of 1000):
    // our frame clock ticks at that interval (darner-gpu), and the title
    // is given the matching rate in place of its setting's 30
    // (DARNER_TITLE_FPS overrides it; `off` leaves the title alone).
    // The US switch used to move only our clock. The title then kept its
    // 30, and a frame that ran past 33.3 ms waited for the next tick of
    // that clock: the present locked at 66.7 ms while the frame was ~30 ms
    // of work.
    #[cfg(windows)]
    if execute {
        use darner_loader::frame_rate::{
            Patched, SITES, apply, asked_interval_ms, asked_interval_us, title_interval_us, title_rate,
        };
        let coupled = asked_interval_ms();
        let clock = coupled
            .map(|ms| (ms, "DARNER_FRAME_INTERVAL_MS"))
            .or_else(|| asked_interval_us().map(|us| (us as f64 / 1000.0, "DARNER_FRAME_INTERVAL_US")));
        if let Some((ms, from)) = clock {
            let asked = std::env::var("DARNER_TITLE_FPS").ok();
            if let Some(rate) = title_rate(ms, asked.as_deref()) {
                let size = image.info().size_of_image as usize;
                // SAFETY: the image stays mapped and nothing of it has run yet.
                let done = unsafe { apply(image.base(), size, rate, &SITES) };
                if done.iter().all(|&status| status == Patched::Done) {
                    println!("frame rate: our clock {ms} ms ({from}); the title's rate {rate} ({} reads patched; it asks for {} us at 60 Hz)", done.len(), title_interval_us(rate, false));
                } else {
                    if coupled.is_some() {
                        darner_hle::decline_coupled_interval();
                    }
                    eprintln!("frame rate: could not patch all title-rate sites for {from}={ms} ms");
                }
            } else if asked.as_deref().is_some_and(|spec| spec.trim() == "off") {
                println!("frame rate: our clock {ms} ms ({from}); the title's own rate left as it is");
            } else {
                if coupled.is_some() {
                    darner_hle::decline_coupled_interval();
                }
                eprintln!("frame rate: invalid DARNER_TITLE_FPS with {from}={ms} ms");
            }
        }
    }
    // The port source's title hooks, replaced title functions, upscaler path and output size
    // (`DARNER_PORTED_HOOKS=1`, off by default: `ported_title_hooks`).
    #[cfg(windows)]
    if execute && ported_hooks_wanted() {
        ported_title_hooks(&image, &hash, original.as_deref(), console)?;
    } else if execute {
        ported_core_hooks(&image, &hash)?;
    }
    drop(original);
    // The port source's map mouse and vehicle hooks: each placed only when the port source's mouse and keyboard
    // (`DARNER_PORTED_INPUT=1`) or its own settings ask for it, so nothing by default.
    #[cfg(windows)]
    if execute {
        // SAFETY: the mapped title image; no title thread runs yet.
        unsafe { darner_hle::mapmouse::install(image.base()) };
        // SAFETY: the mapped title image; no title thread runs yet.
        unsafe { darner_hle::vehicle::install(&hash, image.base()) };
    }
    if !execute {
        println!("not executing (pass --execute to start the title)");
        return Ok(());
    }
    darner_loader::report_crashes();
    darner_loader::log_crashes_to(temp.with_file_name("crashes.log"));
    // A driver's compiler that faults while making a pipeline: the crash names the pipeline.
    darner_loader::note_at_crash(darner_hle::running_calls_at_crash);
    // From the port source: where the host C runtime's `abort` was called from (an exit with code 3), and
    // every thread's stack when the title stops for good (the stall observer).
    darner_hle::modules::kernel::report_host_aborts();
    // In every build: it runs only once a stall has lasted three times
    // `DARNER_PORTED_STALL_S` (off unless that is set).
    darner_hle::modules::d3d12x::stacks_at_stall(darner_loader::dump_stacks);
    darner_hle::runtime::use_console_timers();
    // SAFETY: the title image is mapped and bound, and no title thread runs yet.
    unsafe { darner_hle::mousehook::install(image.base()) };
    #[cfg(feature = "diagnostics")]
    diagnostics(&image, &cfg);
    // In every build, so a release run can be timed on the game clock.
    timers(image.base(), image.info().size_of_image as usize);
    // The capture is diagnostics only: a run set up for it on a plain build
    // would otherwise save no picture and say nothing.
    #[cfg(not(feature = "diagnostics"))]
    if std::env::var_os("DARNER_CAPTURE").is_some() {
        eprintln!("Darner: DARNER_CAPTURE is set, but this build has no diagnostics feature: nothing is captured");
    }
    quiet_title_watchdog(image.base(), image.info().size_of_image as usize);
    // The console-only instructions at the places the build's table names, replaced as their
    // first fault would replace them (`DARNER_PATCH_AT_LOAD=0`: not one byte changes here);
    // every place that still faults is logged once. After every hook and patch above, so
    // their compares saw the build's own bytes. No thread of the title can be running: none
    // is made before `spawn_main` below, and nothing above calls into the title's code (its
    // DLLs' entries and TLS callbacks run in `spawn_main` too).
    #[cfg(windows)]
    {
        let places = build.and_then(darner_game::KnownBuild::hooks).map_or(&[][..], |h| h.console_places);
        // SAFETY: the title's image is mapped and stays mapped, and no thread runs its code
        // yet (above).
        unsafe {
            darner_loader::replace_known(places, image.base(), image.info().size_of_image as usize)
        };
    }
    let late = LateDlls {
        host: resolver.host.clone(),
        title_dir: title_dir.to_owned(),
        cache_dir: images,
        policy,
        mapped: std::sync::Mutex::new(dlls.clone()),
        lock: LoaderLock::default(),
    };
    darner_hle::runtime::set_title_dll_loader(Box::new(move |file| {
        late.load(file, show).map_err(|e| format!("{e:#}"))
    }));
    // The screen stays on while the title runs: the pad's input reaches the
    // title through GameInput's synthetic pad, which the system's own activity
    // timer never counts, so the power plan's display timeout would turn the
    // picture off with the pad still in hand (`DARNER_KEEP_AWAKE=0`: leave it
    // to the power plan). Held until the title's main thread ends.
    let _awake = if darner_hle::awake::asked() {
        if let Some(held) = darner_hle::awake::hold() {
            println!("display        the screen stays on while the title runs");
            Some(held)
        } else {
            println!("display        the screen could not be held on: the power plan's timeouts apply");
            None
        }
    } else {
        println!("display        the power plan's own screen timeout (DARNER_KEEP_AWAKE=0)");
        None
    };
    // SAFETY: imports are bound; from here on we run title code.
    let main = unsafe {
        Arc::new(image).spawn_main(dlls, darner_hle::modules::placement::title_main_thread)?
    };
    let code = main
        .join()
        .map_err(|_| anyhow::anyhow!("title main thread panicked"))??;
    // A PlayStation pad's rumble stopped as the title ends (from the port source).
    if darner_hle::modules::gameinput::stop_playstation_rumble() {
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
    println!("title exited with {code}");
    #[cfg(windows)]
    darner_hle::heap_hooks::write_trace();
    Ok(())
}

/// Whether the settings ask for keyboard prompts: CONTROLS is KEYBOARD
/// (`DARNER_CONTROLS=keyboard`) or MOUSE AND KEYBOARD is on (`DARNER_MNK=1`).
fn keyboard_selected() -> bool {
    keyboard_selected_by(std::env::var("DARNER_CONTROLS").ok().as_deref(), std::env::var("DARNER_MNK").ok().as_deref())
        && !xbox_asked(std::env::var("DARNER_PROMPTS").ok().as_deref())
}

fn keyboard_selected_by(controls: Option<&str>, mnk: Option<&str>) -> bool {
    controls.is_some_and(|c| c.eq_ignore_ascii_case("keyboard")) || mnk == Some("1")
}

/// `DARNER_PROMPTS=xbox`: the title's own Xbox pictures whatever CONTROLS and
/// MOUSE AND KEYBOARD say (players on keyboard and mouse who know the pad's
/// buttons better than our key caps).
fn xbox_asked(prompts: Option<&str>) -> bool {
    prompts.is_some_and(|p| p.eq_ignore_ascii_case("xbox"))
}

/// Whether the settings ask for `PlayStation` prompts, when they do not ask
/// for keyboard ones: CONTROLS is DUALSENSE (`DARNER_CONTROLS=dualsense`),
/// or `DARNER_PROMPTS=playstation` (a `PlayStation` pad through a remapper,
/// say), or, unless `DARNER_PROMPTS=xbox`, a `PlayStation` pad connected at the
/// start (the title reads its icon movie once, so a pad connected later
/// changes nothing until the next start). Finding the pad used to wait for
/// `DARNER_PROMPTS=auto`, so a `DualSense` player who had not set it saw Xbox
/// buttons.
fn playstation_selected() -> bool {
    let prompts = std::env::var("DARNER_PROMPTS").ok();
    match playstation_selected_by(std::env::var("DARNER_CONTROLS").ok().as_deref(), prompts.as_deref()) {
        PadPrompts::PlayStation => true,
        PadPrompts::Xbox => false,
        PadPrompts::Find => {
            let found = darner_hle::modules::gameinput::playstation_pad_present();
            println!(
                "prompts        {}",
                if found { "a PlayStation pad is connected" } else { "no PlayStation pad connected" }
            );
            found
        }
    }
}

/// What the settings say of the pad prompts before any pad is looked for.
#[derive(Debug, PartialEq, Eq)]
enum PadPrompts {
    PlayStation,
    Xbox,
    /// `PlayStation` buttons when a `PlayStation` pad is connected at the start.
    Find,
}

fn playstation_selected_by(controls: Option<&str>, prompts: Option<&str>) -> PadPrompts {
    let prompts = prompts.map(str::trim);
    if controls.is_some_and(|c| c.eq_ignore_ascii_case("dualsense"))
        || prompts.is_some_and(|p| p.eq_ignore_ascii_case("playstation"))
    {
        PadPrompts::PlayStation
    } else if prompts.is_some_and(|p| p.eq_ignore_ascii_case("xbox")) {
        PadPrompts::Xbox
    } else {
        PadPrompts::Find
    }
}

#[cfg(test)]
mod prompt_choice_tests {
    use super::{PadPrompts, keyboard_selected_by, playstation_selected_by};

    /// Keys only when keyboard is selected; a pad setting or nothing set gives the Xbox pictures.
    #[test]
    fn keys_only_when_keyboard_is_selected() {
        assert!(keyboard_selected_by(Some("keyboard"), None));
        assert!(keyboard_selected_by(None, Some("1")));
        assert!(keyboard_selected_by(Some("gamepad"), Some("1")));
        assert!(!keyboard_selected_by(None, None));
        assert!(!keyboard_selected_by(Some("gamepad"), None));
        assert!(!keyboard_selected_by(Some("dualsense"), Some("0")));
    }

    /// `DARNER_PROMPTS=xbox` keeps the Xbox pictures; other values do not ask for them.
    #[test]
    fn xbox_pictures_when_asked() {
        assert!(super::xbox_asked(Some("xbox")));
        assert!(super::xbox_asked(Some("Xbox")));
        assert!(!super::xbox_asked(Some("playstation")));
        assert!(!super::xbox_asked(None));
        assert_eq!(playstation_selected_by(None, Some("xbox")), PadPrompts::Xbox);
    }

    /// `PlayStation` buttons with CONTROLS DUALSENSE or `DARNER_PROMPTS=playstation`; the
    /// keyboard modes are asked first, so they still give keys.
    #[test]
    fn playstation_buttons_with_dualsense_or_when_asked() {
        assert_eq!(playstation_selected_by(Some("dualsense"), None), PadPrompts::PlayStation);
        assert_eq!(playstation_selected_by(None, Some("playstation")), PadPrompts::PlayStation);
        assert_eq!(playstation_selected_by(Some("gamepad"), Some("PlayStation")), PadPrompts::PlayStation);
        assert_eq!(playstation_selected_by(Some("dualsense"), Some("xbox")), PadPrompts::PlayStation);
    }

    /// With nothing set (or `auto`, or a value it does not know) the connected pad
    /// decides; `DARNER_PROMPTS=xbox` keeps the title's pictures whatever is connected.
    #[test]
    fn the_connected_pad_decides_unless_xbox_is_asked() {
        assert_eq!(playstation_selected_by(None, None), PadPrompts::Find);
        assert_eq!(playstation_selected_by(Some("gamepad"), None), PadPrompts::Find);
        assert_eq!(playstation_selected_by(None, Some("auto")), PadPrompts::Find);
        assert_eq!(playstation_selected_by(None, Some("")), PadPrompts::Find);
        assert_eq!(playstation_selected_by(Some("keyboard"), Some("keys")), PadPrompts::Find);
        assert_eq!(playstation_selected_by(None, Some("xbox")), PadPrompts::Xbox);
        assert_eq!(playstation_selected_by(Some("gamepad"), Some(" XBox ")), PadPrompts::Xbox);
    }
}

/// Places the hook that redraws the title's Xbox button pictures in `style`:
/// key caps or a `PlayStation` pad's buttons.
#[cfg(windows)]
fn redraw_prompts(
    image: &darner_loader::LoadedImage,
    build: Option<&darner_game::KnownBuild>,
    style: darner_game::prompts::Style,
) {
    use darner_game::prompts::Style;
    let what = match style {
        Style::KeyCaps => "keyboard keys",
        Style::PlayStation => "PlayStation symbols",
    };
    let Some(build) = build else {
        println!("prompts        gamepad pictures: {what} require a known build");
        return;
    };
    if style == Style::KeyCaps {
        if !darner_hle::modules::gameinput::uses_stock_key_prompts() {
            println!("prompts        gamepad pictures: controller mode or legacy keyboard profile");
            return;
        }
        // The keys `bindings.ini` binds, where it is in use: the prompts drew the stand-in
        // pad's own keys whatever was bound (old tracker #76). Read once, here: a key bound
        // while playing shows after the next start.
        if let Some(keys) = darner_hle::modules::gameinput::prompt_keys() {
            darner_game::prompts::use_bound_keys(keys);
        }
        // Letters as the player's keyboard prints them (Z for forward on AZERTY).
        darner_game::prompts::use_printed_letters(darner_hle::modules::gameinput::printed_letters());
    }
    // SAFETY: the original executable's hash matched this build. The mapped
    // image is bound and no title thread is running yet.
    match unsafe { darner_game::prompts::hook::install(image, build.key_prompts, style) } {
        Ok(()) => println!("prompts        {what}: hook placed"),
        Err(refused) => println!("prompts        gamepad pictures: {refused}"),
    }
}

/// The debugging aids (README): scheduled stack dumps, watched values and
/// memory saved on a crash.
#[cfg(all(windows, feature = "diagnostics"))]
fn diagnostics(image: &darner_loader::LoadedImage, cfg: &darner_core::Config) {
    darner_loader::dump_stacks_on_schedule();
    darner_loader::profile_on_schedule(darner_hle::frame_phase);
    // `DARNER_PROFILE=1`: the sampling profiler, its files beside the log
    // (`darner play` names one), else in `<cache>/logs`.
    darner_loader::sample_on_request(|| {
        let beside_log = std::env::var_os("DARNER_LOG_FILE")
            .filter(|p| !p.is_empty())
            .and_then(|p| Some(std::path::PathBuf::from(p).parent()?.to_path_buf()))
            .filter(|dir| !dir.as_os_str().is_empty());
        beside_log.or_else(|| cfg.cache_subdir("logs").ok())
    });
    darner_hle::modules::audio::capture::start();
    watch(image.base(), image.info().size_of_image as usize);
    poke(image.base(), image.info().size_of_image as usize);
    // Debugging aid: `DARNER_CRASH_SAVE=<rva>:<len>,...` (hex) writes those
    // title ranges to `crash-<rva>.bin` in the cache dir on a crash.
    let size = image.info().size_of_image as usize;
    let ranges = std::env::var("DARNER_CRASH_SAVE").unwrap_or_default();
    let hex = |s: &str| usize::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok();
    darner_loader::save_on_crash(
        ranges
            .split(',')
            .filter_map(|r| r.split_once(':'))
            .filter_map(|(rva, len)| Some((hex(rva)?, hex(len)?)))
            .filter(|&(rva, len)| rva.checked_add(len).is_some_and(|end| end <= size))
            .map(|(rva, len)| {
                let file = cfg.cache_dir.join(format!("crash-{rva:x}.bin"));
                (image.base() + rva, len, file)
            })
            .collect(),
    );
}

/// Debugging aid: `DARNER_WATCH=<rva>,...` (hex) logs the u32 at each
/// title+rva whenever it changes, polled every 5 ms (an engine's state, say).
#[cfg(all(windows, feature = "diagnostics"))]
fn watch(base: usize, size: usize) {
    let Ok(list) = std::env::var("DARNER_WATCH") else {
        return;
    };
    let rvas: Vec<usize> = list
        .split(',')
        .filter_map(|r| usize::from_str_radix(r.trim().trim_start_matches("0x"), 16).ok())
        .filter(|&rva| rva.checked_add(4).is_some_and(|end| end <= size))
        .collect();
    std::thread::spawn(move || {
        let mut seen = vec![None; rvas.len()];
        loop {
            for (&rva, seen) in rvas.iter().zip(&mut seen) {
                // SAFETY: four bytes inside the mapped image, checked above.
                let value = unsafe { ((base + rva) as *const u32).read_volatile() };
                if *seen != Some(value) {
                    eprintln!("Darner: title+{rva:#x} = {value:#x}");
                    *seen = Some(value);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
}

/// Debugging aid: `DARNER_TIMER_LOG=1` logs the title's timers once a
/// second (`darner_loader::frame_rate`): its frame time and limiter flag,
/// and each timer's two times, step in seconds and in milliseconds. Whether
/// game time keeps to the wall clock at any frame rate is read from these.
#[cfg(windows)]
fn timers(base: usize, size: usize) {
    use darner_loader::frame_rate::{FRAME_US, LIMITER_ON, TIMERS};
    if std::env::var("DARNER_TIMER_LOG").ok().as_deref() != Some("1") {
        return;
    }
    if TIMERS.iter().chain([&FRAME_US, &LIMITER_ON]).any(|&rva| rva + 0x14 > size) {
        return;
    }
    std::thread::spawn(move || {
        let start = std::time::Instant::now();
        let u32_at = |rva: usize| {
            // SAFETY: inside the mapped image (checked above), title data.
            unsafe { ((base + rva) as *const u32).read_volatile() }
        };
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let timers: Vec<String> = TIMERS
                .iter()
                .map(|&t| {
                    let step = f32::from_bits(u32_at(t + 0xc));
                    format!("{} {} {step:.4} {}", u32_at(t), u32_at(t + 4), u32_at(t + 0x10))
                })
                .collect();
            eprintln!(
                "Darner: the title's timers at {} ms: frame_us {} limiter {} frames {}; timers (time ms, frames, step s, step ms): {}",
                start.elapsed().as_millis(),
                u32_at(FRAME_US),
                u32_at(LIMITER_ON) & 0xff,
                darner_hle::frames_begun(),
                timers.join(" | ")
            );
        }
    });
}

/// The title's watchdog thread ends the process when the title's heartbeat has not changed for 30
/// one-second ticks: it writes `0x4D8BD421` to address 0 (`+0x23cf683`, an access violation
/// that reads as a crash). Here a stall that recovers (a long shader build or stream-in on a slow
/// PC) is not a hang, and every run on an RTX 5060 Laptop that ended at `+0x23cf683` had stood 30 s
/// with its frames stopped first. Bit 0 of the byte at `+0x71b6340` is the watchdog's quit flag:
/// set, its thread leaves before it counts (found in old tracker #1428). Set here
/// only for the image this was read from: the trap must be where it was found. Set again every
/// half second, as the title may clear it while it starts. `DARNER_TITLE_WATCHDOG=1`: the
/// title's watchdog is left alone.
#[cfg(windows)]
fn quiet_title_watchdog(base: usize, size: usize) {
    const TRAP: usize = 0x23cf683;
    const TRAP_BYTES: [u8; 11] = [0xc7, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, 0x21, 0xd4, 0x8b, 0x4d];
    const QUIT: usize = 0x71b6340;
    if std::env::var_os("DARNER_TITLE_WATCHDOG").is_some_and(|v| v == "1") {
        return;
    }
    if TRAP + TRAP_BYTES.len() > size || QUIT >= size {
        return;
    }
    // SAFETY: inside the mapped image (checked above); code is readable.
    let found = unsafe { std::slice::from_raw_parts((base + TRAP) as *const u8, TRAP_BYTES.len()) };
    if found != TRAP_BYTES {
        eprintln!("Darner: the title's watchdog was not found where it is in the image this was made for: left alone");
        return;
    }
    eprintln!(
        "Darner: the title's 30 s watchdog is told to quit, so a long stall is not ended as a crash at +0x23cf683 \
         (DARNER_TITLE_WATCHDOG=1: left alone)"
    );
    let flag = base + QUIT;
    let started = std::thread::Builder::new().name("darner-watchdog-off".to_owned()).spawn(move || {
        loop {
            // SAFETY: a byte of the image's writable data (the flag the watchdog reads), checked above.
            let byte = unsafe { &*(flag as *const std::sync::atomic::AtomicU8) };
            byte.fetch_or(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    });
    if let Err(error) = started {
        eprintln!("Darner: the title's watchdog could not be told to quit: {error}");
    }
}

#[cfg(not(windows))]
fn quiet_title_watchdog(_: usize, _: usize) {}

/// Debugging aid: `DARNER_POKE=<rva>:<byte>,...` (hex) writes the byte at
/// each title+rva twice a second. A title that ends itself when its main
/// loop has not ticked for a while (the game: 30 s) runs on
/// through slower frames with its tick flag poked. The address must be
/// writable title data.
#[cfg(all(windows, feature = "diagnostics"))]
fn poke(base: usize, size: usize) {
    let Ok(list) = std::env::var("DARNER_POKE") else {
        return;
    };
    let hex = |s: &str| usize::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok();
    let pokes: Vec<(usize, u8)> = list
        .split(',')
        .filter_map(|p| p.split_once(':'))
        .filter_map(|(rva, byte)| Some((hex(rva)?, u8::try_from(hex(byte)?).ok()?)))
        .filter(|&(rva, _)| rva < size)
        .collect();
    std::thread::spawn(move || {
        loop {
            for &(rva, byte) in &pokes {
                // SAFETY: a byte inside the mapped image, checked above.
                unsafe { ((base + rva) as *mut u8).write_volatile(byte) };
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    });
}

/// DLLs the host or our runtime provide are never taken from the title.
#[cfg(windows)]
fn title_dll(host: &darner_hle::HostPolicy, dll: &str) -> bool {
    !host.allows(dll) && !darner_hle::registry().iter().any(|m| m.serves(dll))
}

/// Binds imports of the title's acceleration-structure builder to the
/// wrappers that answer its compacted-size queries, when they are on.
#[cfg(windows)]
struct BuilderWatch<'a>(&'a dyn darner_loader::ImportResolver);

#[cfg(windows)]
impl darner_loader::ImportResolver for BuilderWatch<'_> {
    fn resolve(&self, dll: &str, symbol: &darner_pe::ImportSymbol) -> darner_loader::Resolution {
        use darner_loader::{Provenance, Resolution};
        let found = self.0.resolve(dll, symbol);
        if let Resolution::Found {
            address,
            provenance: Provenance::Title,
        } = found
            && dll.eq_ignore_ascii_case("XboxBvhBuilder.dll")
            && let darner_pe::ImportSymbol::Name { name, .. } = symbol
            && let Some(wrapper) = darner_hle::dxr::hook(name, address)
        {
            return Resolution::Found {
                address: wrapper,
                provenance: Provenance::Title,
            };
        }
        found
    }
}

/// The DLLs among `imported` (the main image's static imports) that must
/// come from the title's folder (`wanted`) but were not mapped from it:
/// none of their imports can be bound. Each named once, case ignored.
#[cfg(any(windows, test))]
fn absent_title_dlls(
    imported: &[&str],
    mapped: &[&str],
    wanted: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let mut absent: Vec<String> = Vec::new();
    for &dll in imported {
        let known = |list: &[&str]| list.iter().any(|m| m.eq_ignore_ascii_case(dll));
        if wanted(dll) && !known(mapped) && !absent.iter().any(|a| a.eq_ignore_ascii_case(dll)) {
            absent.push(dll.to_owned());
        }
    }
    absent
}

/// Title DLLs the title loads itself (`LoadLibrary`) that nothing imports,
/// e.g. The title's upscaler behind its `FidelityFX` loader.
#[cfg(windows)]
struct LateDlls {
    host: darner_hle::HostPolicy,
    title_dir: std::path::PathBuf,
    cache_dir: std::path::PathBuf,
    policy: darner_loader::UnimplementedPolicy,
    /// Every title DLL mapped so far, to bind new ones against.
    mapped: std::sync::Mutex<Vec<(String, darner_loader::LoadedImage)>>,
    lock: LoaderLock,
}

#[cfg(windows)]
impl LateDlls {
    /// Every `LoadLibrary` of the title comes here first. Returns a title
    /// image called `file`, mapping it and the title DLLs it needs first,
    /// binding them and running their `DllMain` on the calling thread, as
    /// the Windows loader would; `None` if `file` is no title image.
    fn load(
        &self,
        file: &str,
        show: impl Fn(&str, darner_loader::BindReport),
    ) -> Result<Option<usize>> {
        self.load_with(
            file,
            |wanted| darner_loader::load_title_dll(file, &self.title_dir, &self.cache_dir, wanted),
            |name, dll, resolver| {
                println!(
                    "title dll      {name} at {:#x} (loaded by the title)",
                    dll.base()
                );
                show(name, dll.bind_imports(resolver, self.policy)?);
                Ok(())
            },
            |_, dll| {
                // SAFETY: bound above, dependencies attached first.
                unsafe { dll.attach() }
            },
        )
    }

    fn load_with(
        &self,
        file: &str,
        map: impl FnOnce(&dyn Fn(&str) -> bool) -> Result<Vec<(String, darner_loader::LoadedImage)>>,
        mut bind: impl FnMut(
            &str,
            &darner_loader::LoadedImage,
            &dyn darner_loader::ImportResolver,
        ) -> Result<()>,
        mut attach: impl FnMut(&str, &darner_loader::LoadedImage) -> Result<()>,
    ) -> Result<Option<usize>> {
        use darner_hle::runtime::{forget_image, image_named, publish_images, stage_image_path};
        // Waits while another thread initialises a DLL; a `DllMain` that
        // loads another DLL re-enters.
        self.lock.hold(|| {
            if let Some(base) = image_named(file) {
                return Ok(Some(base));
            }
            let new = {
                let mut mapped = self.mapped.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let wanted = |dll: &str| title_dll(&self.host, dll) && image_named(dll).is_none();
                let new = map(&wanted)?;
                let hle = darner_hle::HleResolver::new(self.host.clone());
                let old = darner_loader::WithTitleDlls {
                    inner: &hle,
                    dlls: &mapped,
                };
                let resolver = darner_loader::WithTitleDlls {
                    inner: &old,
                    dlls: &new,
                };
                // As at startup: Bink imports of DLLs loaded later too
                // (DARNER_SKIP_BINK; bound as before otherwise).
                let resolver = darner_hle::modules::bink::SkipMovies { inner: &resolver };
                let bound = (|| -> Result<()> {
                    for (name, dll) in &new {
                        bind(name, dll, &resolver)?;
                    }
                    Ok(())
                })();
                if let Err(error) = bound {
                    for (_, dll) in new.into_iter().rev() {
                        // SAFETY: never attached or published, so no title code holds it.
                        unsafe { dll.unload() };
                    }
                    return Err(error);
                }
                for (name, dll) in &new {
                    stage_image_path(dll.base(), &self.title_dir.join(name));
                }
                // Visible to this thread before their `DllMain`s run (which
                // may load more), and hidden from other threads until every
                // `DllMain` in this batch succeeds.
                mapped.extend(new.iter().cloned());
                new
            };
            if new.is_empty() {
                return Ok(None);
            }
            let failed = new.iter().enumerate().find_map(|(i, (name, dll))| {
                attach(name, dll)
                    .err()
                    .map(|e| (i, e.context(format!("attaching {name}"))))
            });
            let bases: Vec<_> = new.iter().map(|(_, d)| d.base()).collect();
            let Some((i, error)) = failed else {
                publish_images(&bases);
                return Ok(new.last().map(|(_, dll)| dll.base()));
            };
            // As `LoadLibrary` does when a `DllMain` fails: detach what this
            // load attached (the failed one too) and unmap all of it.
            self.mapped
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|(_, d)| !bases.contains(&d.base()));
            for (_, done) in new[..=i].iter().rev() {
                // SAFETY: attached (or failing to) on this thread just now.
                unsafe { done.detach() };
            }
            for (_, dll) in new.into_iter().rev() {
                forget_image(dll.base());
                // SAFETY: detached, and never published to any other thread.
                unsafe { dll.unload() };
            }
            Err(error)
        })
    }
}

/// The Windows loader lock's shape: one thread at a time, re-entered by
/// the thread that holds it.
#[cfg(windows)]
#[derive(Default)]
struct LoaderLock {
    owner: std::sync::Mutex<(Option<std::thread::ThreadId>, usize)>,
    free: std::sync::Condvar,
}

#[cfg(windows)]
impl LoaderLock {
    fn hold<T>(&self, f: impl FnOnce() -> T) -> T {
        let me = std::thread::current().id();
        let lock = || self.owner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        {
            let mut owner = lock();
            while owner.0.is_some_and(|o| o != me) {
                owner = self.free.wait(owner).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            *owner = (Some(me), owner.1 + 1);
        }
        let result = f();
        let mut owner = lock();
        owner.1 -= 1;
        if owner.1 == 0 {
            owner.0 = None;
            self.free.notify_one();
        }
        result
    }
}

#[cfg(test)]
mod package_tests {
    use super::check_package_files;

    #[test]
    fn a_missing_required_file_stops_the_run_unless_skipped() {
        let build = &darner_game::KNOWN_BUILDS[0];
        assert!(!build.required_files.is_empty());
        let dir = std::env::temp_dir().join(format!("darner-package-check-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let err = check_package_files(build, &dir, true, None).unwrap_err().to_string();
        assert!(err.contains("ttdb_graphics.ttpf") && err.contains("DARNER_SKIP_FILE_CHECK=1"), "{err}");
        assert!(check_package_files(build, &dir, true, Some("1")).is_ok());
        assert!(check_package_files(build, &dir, false, None).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod absent_tests {
    use super::absent_title_dlls;

    #[test]
    fn title_dlls_missing_from_the_folder_are_named_once() {
        // The host provides kernel32, our runtime d3d12_xs; the rest are the
        // title's own (#930: the four DLLs beside the executable missing).
        let wanted = |dll: &str| {
            !["KERNEL32.dll", "d3d12_xs.dll"]
                .iter()
                .any(|h| h.eq_ignore_ascii_case(dll))
        };
        let imported = [
            "KERNEL32.dll",
            "d3d12_xs.dll",
            "XboxBvhBuilder.dll",
            "MSVCP140.dll",
            "Bink2Scarlett.dll",
            "xboxbvhbuilder.dll",
        ];
        let mapped = ["msvcp140.dll"];
        assert_eq!(
            absent_title_dlls(&imported, &mapped, &wanted),
            ["XboxBvhBuilder.dll", "Bink2Scarlett.dll"]
        );
    }

    #[test]
    fn a_complete_package_has_nothing_absent() {
        let wanted = |dll: &str| dll.starts_with("Title");
        assert!(absent_title_dlls(&["Title.dll", "Host.dll"], &["TITLE.DLL"], &wanted).is_empty());
        assert!(absent_title_dlls(&[], &[], &wanted).is_empty());
    }
}

/// Whether Series S's larger output (`DARNER_NATIVE_1440P`, `DARNER_RENDER_1080P`) is left out:
/// it needs DLSS (without it the scene is the output's size, and the title stops at boot with
/// a scene of 1080 lines or more). Series X is not affected.
const fn series_s_larger_output_left_out(series_s: bool, output_1440p: bool, dlss_available: bool) -> bool {
    series_s && output_1440p && !dlss_available
}

#[cfg(test)]
mod larger_output_tests {
    use super::series_s_larger_output_left_out as left_out;

    #[test]
    fn series_s_larger_output_needs_dlss() {
        assert!(left_out(true, true, false), "Series S, 1440p, no DLSS: left out");
        assert!(!left_out(true, true, true), "Series S, 1440p, DLSS: applied");
        assert!(!left_out(false, true, false), "Series X, no DLSS: unchanged");
        assert!(!left_out(true, false, false), "Series S, no larger output asked: nothing to leave out");
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Mutex};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("darner-late-dll-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Writes a real PE DLL (a copy of Windows' `version.dll` with a unique
    /// trailing overlay tag so each test DLL gets its own prepared cache file
    /// and its own distinct Windows `HMODULE` / base address).
    fn write_unique_dll(dir: &Path, name: &str, tag: &[u8]) {
        let mut bytes = std::fs::read(
            PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\version.dll"),
        )
        .unwrap();
        // Wine's version.dll carries its builtin mark after the DOS header,
        // and Wine's loader answers a file with that mark with the builtin it
        // already has loaded. Without the mark the copy loads as a DLL of its
        // own, as it does on Windows, which has no such mark.
        const WINE_BUILTIN: &[u8] = b"Wine builtin DLL";
        if bytes.get(0x40..0x40 + WINE_BUILTIN.len()) == Some(WINE_BUILTIN) {
            bytes[0x40..0x40 + WINE_BUILTIN.len()].fill(0);
        }
        bytes.extend_from_slice(tag);
        std::fs::write(dir.join(name), bytes).unwrap();
    }

    fn load_prepared(
        title_dir: &Path,
        cache_dir: &Path,
        name: &str,
    ) -> darner_loader::LoadedImage {
        let original = std::fs::read(title_dir.join(name)).unwrap();
        let prepared = darner_loader::prepare(&original).unwrap();
        darner_loader::load(&prepared, cache_dir).unwrap()
    }

    fn is_module_mapped(base: usize) -> bool {
        const FROM_ADDRESS: u32 = 0x4;
        const UNCHANGED_REFCOUNT: u32 = 0x2;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetModuleHandleExW(
                flags: u32,
                module_name: *const u16,
                module: *mut *mut c_void,
            ) -> i32;
        }
        let mut handle = std::ptr::null_mut();
        // SAFETY: `FROM_ADDRESS | UNCHANGED_REFCOUNT` queries whether `base`
        // currently falls inside a mapped module without mutating refcounts.
        unsafe {
            GetModuleHandleExW(
                FROM_ADDRESS | UNCHANGED_REFCOUNT,
                base as *const u16,
                &raw mut handle,
            ) != 0
        }
    }

    fn wide_nul(text: &str) -> Vec<u16> {
        std::ffi::OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn late_dlls(title_dir: &Path, cache_dir: &Path) -> Arc<super::LateDlls> {
        let mut host = darner_hle::HostPolicy::default();
        // `System32\version.dll` imports `msvcrt.dll`, which is outside the
        // console's default UCRT allowlist.
        host.allow.push("msvcrt.dll".to_owned());
        Arc::new(super::LateDlls {
            host,
            title_dir: title_dir.to_owned(),
            cache_dir: cache_dir.to_owned(),
            policy: darner_loader::UnimplementedPolicy::ReturnZero,
            mapped: Mutex::new(Vec::new()),
            lock: super::LoaderLock::default(),
        })
    }

    fn cleanup_loaded(late: &super::LateDlls, bases: &[usize]) {
        let mut removed = Vec::new();
        {
            let mut mapped = late.mapped.lock().unwrap();
            let mut i = 0;
            while i < mapped.len() {
                if bases.contains(&mapped[i].1.base()) {
                    removed.push(mapped.remove(i).1);
                } else {
                    i += 1;
                }
            }
        }
        for dll in removed.into_iter().rev() {
            darner_hle::runtime::forget_image(dll.base());
            // SAFETY: test teardown after all observer threads joined.
            unsafe {
                dll.detach();
                dll.unload();
            }
        }
    }

    /// Serialises tests that inspect freed `HMODULE` addresses so a sibling
    /// test cannot remap a freshly-unloaded address before the assertion runs.
    static MODULE_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn late_dll_stays_hidden_from_other_threads_during_attach_and_rolls_back_on_failure() {
        let _serial = MODULE_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        use darner_hle::modules::kernel::{GetModuleFileNameW, GetModuleHandleW};
        use darner_hle::runtime::{image_named, image_path};

        let title = TempDir::new("fail-title");
        let cache = TempDir::new("fail-cache");
        let dep_name = "late_fail_dep.dll";
        let top_name = "late_fail_top.dll";
        write_unique_dll(title.path(), dep_name, b"late-fail-dep-1");
        write_unique_dll(title.path(), top_name, b"late-fail-top-1");
        let late = late_dlls(title.path(), cache.path());

        let entered = Arc::new(Barrier::new(2));
        let checked = Arc::new(Barrier::new(2));
        let bases = Arc::new(Mutex::new((0usize, 0usize)));

        let observer_entered = entered.clone();
        let observer_checked = checked.clone();
        let observer_bases = bases.clone();
        let observer = std::thread::spawn(move || {
            observer_entered.wait();
            let (dep_base, top_base) = *observer_bases.lock().unwrap();
            let seen = (
                image_named(dep_name),
                image_named(top_name),
                GetModuleHandleW(wide_nul(dep_name).as_ptr()) as usize,
                GetModuleHandleW(wide_nul(top_name).as_ptr()) as usize,
                image_path(dep_base),
                image_path(top_base),
            );
            observer_checked.wait();
            seen
        });

        let title_dir = title.path().to_owned();
        let cache_dir = cache.path().to_owned();
        let outcome = late.load_with(
            top_name,
            |_| {
                let dep = load_prepared(&title_dir, &cache_dir, dep_name);
                let top = load_prepared(&title_dir, &cache_dir, top_name);
                *bases.lock().unwrap() = (dep.base(), top.base());
                Ok(vec![(dep_name.to_owned(), dep), (top_name.to_owned(), top)])
            },
            |_, dll, resolver| {
                dll.bind_imports(resolver, late.policy)?;
                Ok(())
            },
            |name, dll| {
                // SAFETY: bound above; real `version.dll` attach so rollback detach is valid.
                unsafe { dll.attach() }?;
                if name == top_name {
                    // The loading thread itself must still see both DLLs inside `DllMain`.
                    let (dep_base, top_base) = *bases.lock().unwrap();
                    assert_eq!(image_named(dep_name), Some(dep_base));
                    assert_eq!(image_named(top_name), Some(top_base));
                    let mut buf = [0u16; 512];
                    let len = GetModuleFileNameW(
                        dll.base() as *mut c_void,
                        buf.as_mut_ptr(),
                        buf.len() as u32,
                    ) as usize;
                    let reported = String::from_utf16_lossy(&buf[..len]);
                    assert!(
                        reported.to_ascii_lowercase().ends_with(top_name),
                        "loading thread should see title path during DllMain, got {reported}"
                    );
                    entered.wait();
                    checked.wait();
                    anyhow::bail!("DllMain returned FALSE");
                }
                Ok(())
            },
        );

        let (other_dep, other_top, other_dep_h, other_top_h, other_dep_path, other_top_path) =
            observer.join().unwrap();
        assert!(outcome.is_err(), "failed attach must propagate error");

        assert_eq!(
            other_dep, None,
            "other thread observed dep before attach finished"
        );
        assert_eq!(
            other_top, None,
            "other thread observed top before attach finished"
        );
        assert_eq!(other_dep_h, 0, "GetModuleHandleW exposed unattached dep");
        assert_eq!(other_top_h, 0, "GetModuleHandleW exposed unattached top");
        assert_eq!(
            other_dep_path, None,
            "image_path exposed unattached dep to other thread"
        );
        assert_eq!(
            other_top_path, None,
            "image_path exposed unattached top to other thread"
        );

        let (dep_base, top_base) = *bases.lock().unwrap();
        assert_eq!(image_named(dep_name), None);
        assert_eq!(image_named(top_name), None);
        assert_eq!(image_path(dep_base), None);
        assert_eq!(image_path(top_base), None);
        assert!(late.mapped.lock().unwrap().is_empty());
        assert_eq!(darner_loader::disable_thread_calls(dep_base), None);
        assert_eq!(darner_loader::disable_thread_calls(top_base), None);
        assert!(
            !is_module_mapped(dep_base),
            "dep must be unmapped after rollback"
        );
        assert!(
            !is_module_mapped(top_base),
            "top must be unmapped after rollback"
        );
    }

    #[test]
    fn late_dll_publishes_to_other_threads_only_after_attach_succeeds() {
        let _serial = MODULE_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        use darner_hle::modules::kernel::GetModuleHandleW;
        use darner_hle::runtime::image_named;

        let title = TempDir::new("ok-title");
        let cache = TempDir::new("ok-cache");
        let dll_name = "late_ok_pub.dll";
        write_unique_dll(title.path(), dll_name, b"late-ok-pub-1");
        let late = late_dlls(title.path(), cache.path());

        let entered = Arc::new(Barrier::new(2));
        let checked = Arc::new(Barrier::new(2));
        let published = Arc::new(Barrier::new(2));

        let o_entered = entered.clone();
        let o_checked = checked.clone();
        let o_published = published.clone();
        let o_late = late.clone();
        let observer = std::thread::spawn(move || {
            o_entered.wait();
            let during_named = image_named(dll_name);
            let during_handle = GetModuleHandleW(wide_nul(dll_name).as_ptr()) as usize;
            o_checked.wait();
            o_published.wait();
            let after_named = image_named(dll_name);
            let after_handle = GetModuleHandleW(wide_nul(dll_name).as_ptr()) as usize;
            let after_load = o_late.load(dll_name, |_, _| {}).unwrap();
            (
                during_named,
                during_handle,
                after_named,
                after_handle,
                after_load,
            )
        });

        let title_dir = title.path().to_owned();
        let cache_dir = cache.path().to_owned();
        let loaded_base = late
            .load_with(
                dll_name,
                |wanted| darner_loader::load_title_dll(dll_name, &title_dir, &cache_dir, wanted),
                |_, dll, resolver| {
                    dll.bind_imports(resolver, late.policy)?;
                    Ok(())
                },
                |_, dll| {
                    // SAFETY: bound above.
                    unsafe { dll.attach() }?;
                    entered.wait();
                    checked.wait();
                    Ok(())
                },
            )
            .unwrap()
            .expect("title DLL loaded");
        published.wait();

        let (during_named, during_handle, after_named, after_handle, after_load) =
            observer.join().unwrap();
        let mapped_count = late.mapped.lock().unwrap().len();
        cleanup_loaded(&late, &[loaded_base]);

        assert_eq!(
            during_named, None,
            "other thread saw DLL before attach finished"
        );
        assert_eq!(
            during_handle, 0,
            "GetModuleHandleW saw DLL before attach finished"
        );
        assert_eq!(after_named, Some(loaded_base));
        assert_eq!(after_handle, loaded_base);
        assert_eq!(after_load, Some(loaded_base));
        assert_eq!(
            mapped_count, 1,
            "re-loading published DLL must not map a duplicate"
        );
        assert!(late.mapped.lock().unwrap().is_empty());
        assert!(!is_module_mapped(loaded_base));
    }

    #[test]
    fn late_dll_bind_failure_unloads_all_mapped_dlls_and_leaves_no_stale_paths() {
        let _serial = MODULE_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        use darner_hle::runtime::{image_named, image_path};

        let title = TempDir::new("bind-title");
        let cache = TempDir::new("bind-cache");
        let dep_name = "late_bind_dep.dll";
        let top_name = "late_bind_top.dll";
        write_unique_dll(title.path(), dep_name, b"late-bind-dep-1");
        write_unique_dll(title.path(), top_name, b"late-bind-top-1");
        let late = late_dlls(title.path(), cache.path());

        let title_dir = title.path().to_owned();
        let cache_dir = cache.path().to_owned();
        let mut bases = (0usize, 0usize);
        let outcome = late.load_with(
            top_name,
            |_| {
                let dep = load_prepared(&title_dir, &cache_dir, dep_name);
                let top = load_prepared(&title_dir, &cache_dir, top_name);
                bases = (dep.base(), top.base());
                Ok(vec![(dep_name.to_owned(), dep), (top_name.to_owned(), top)])
            },
            |name, dll, resolver| {
                if name == top_name {
                    anyhow::bail!("simulated bind failure on {name}");
                }
                dll.bind_imports(resolver, late.policy)?;
                Ok(())
            },
            |_, _| panic!("attach must never run after bind failure"),
        );

        assert!(outcome.is_err(), "bind failure must return Err");
        let (dep_base, top_base) = bases;
        assert_eq!(
            image_named(dep_name),
            None,
            "dep path leaked into IMAGE_PATHS after bind failure"
        );
        assert_eq!(image_named(top_name), None);
        assert_eq!(image_path(dep_base), None);
        assert_eq!(image_path(top_base), None);
        assert!(late.mapped.lock().unwrap().is_empty());
        assert_eq!(
            darner_loader::disable_thread_calls(dep_base),
            None,
            "dep stayed in threads::IMAGES"
        );
        assert_eq!(
            darner_loader::disable_thread_calls(top_base),
            None,
            "top stayed in threads::IMAGES"
        );
        assert!(
            !is_module_mapped(dep_base),
            "dep remained mapped after bind failure"
        );
        assert!(
            !is_module_mapped(top_base),
            "top remained mapped after bind failure"
        );
    }

    #[test]
    fn late_dll_reentrant_load_keeps_outer_hidden_and_inner_published_independently() {
        let _serial = MODULE_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        use darner_hle::runtime::image_named;

        let title = TempDir::new("reent-title");
        let cache = TempDir::new("reent-cache");
        let outer_name = "late_reent_outer.dll";
        let inner_name = "late_reent_inner.dll";
        write_unique_dll(title.path(), outer_name, b"late-reent-outer-1");
        write_unique_dll(title.path(), inner_name, b"late-reent-inner-1");
        let late = late_dlls(title.path(), cache.path());

        let entered = Arc::new(Barrier::new(2));
        let checked = Arc::new(Barrier::new(2));

        let o_entered = entered.clone();
        let o_checked = checked.clone();
        let observer = std::thread::spawn(move || {
            o_entered.wait();
            let during = (image_named(outer_name), image_named(inner_name));
            o_checked.wait();
            during
        });

        let title_dir = title.path().to_owned();
        let cache_dir = cache.path().to_owned();
        let mut outer_base = 0usize;
        let mut inner_base = 0usize;
        let outcome = late.load_with(
            outer_name,
            |wanted| darner_loader::load_title_dll(outer_name, &title_dir, &cache_dir, wanted),
            |_, dll, resolver| {
                dll.bind_imports(resolver, late.policy)?;
                Ok(())
            },
            |_, dll| {
                // SAFETY: bound above.
                unsafe { dll.attach() }?;
                outer_base = dll.base();
                // Re-entrant load of the attaching DLL itself returns the staged base.
                assert_eq!(late.load(outer_name, |_, _| {}).unwrap(), Some(outer_base));
                // Re-entrant load of an independent DLL attaches and publishes it.
                inner_base = late
                    .load(inner_name, |_, _| {})
                    .unwrap()
                    .expect("inner loaded");
                assert_ne!(inner_base, outer_base);
                entered.wait();
                checked.wait();
                anyhow::bail!("outer DllMain returned FALSE");
            },
        );

        let (other_outer, other_inner) = observer.join().unwrap();
        assert!(outcome.is_err());

        let inner_still_visible = image_named(inner_name);
        let outer_after = image_named(outer_name);
        let mapped_bases: Vec<usize> = late
            .mapped
            .lock()
            .unwrap()
            .iter()
            .map(|(_, d)| d.base())
            .collect();
        let outer_still_mapped = is_module_mapped(outer_base);
        let inner_still_mapped = is_module_mapped(inner_base);
        cleanup_loaded(&late, &[inner_base]);

        assert_eq!(
            other_outer, None,
            "other thread saw outer while outer DllMain ran"
        );
        assert_eq!(
            other_inner,
            Some(inner_base),
            "completed inner DLL should be published"
        );
        assert_eq!(outer_after, None, "failed outer DLL must be forgotten");
        assert_eq!(
            inner_still_visible,
            Some(inner_base),
            "inner DLL must stay published after outer rollback"
        );
        assert_eq!(mapped_bases, [inner_base]);
        assert!(
            !outer_still_mapped,
            "outer DLL must be unmapped after rollback"
        );
        assert!(inner_still_mapped, "inner DLL must remain mapped");
    }

    /// An executable the 1440p patch does not know is told what starts without it, the 4K
    /// picture or the Series S profile, and not "DLSS off", which does not help (#1300).
    #[test]
    fn a_changed_executable_is_told_what_starts_without_the_patch() {
        let dir = std::env::temp_dir().join(format!("darner-changed-exe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("game_scarlett_master.exe");
        std::fs::write(&exe, b"not the retail build").unwrap();
        let told = super::changed_copy(&exe);
        assert!(told.contains(&exe.display().to_string()) && told.contains("restore it"), "{told}");
        assert!(told.contains("DARNER_MENU_RES=4k") && told.contains("SERIES S"), "{told}");
        assert!(!told.contains("DLSS off") && !told.contains("1080p class"), "{told}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loader_lock_is_reentrant_and_exclusive() {
        let lock = Arc::new(super::LoaderLock::default());
        assert_eq!(lock.hold(|| lock.hold(|| 7)), 7);
        let order = Arc::new(Mutex::new(Vec::new()));
        let other = lock.hold(|| {
            let (theirs, their_order) = (lock.clone(), order.clone());
            let other = std::thread::spawn(move || {
                theirs.hold(|| their_order.lock().unwrap().push(2));
            });
            std::thread::sleep(std::time::Duration::from_millis(50));
            order.lock().unwrap().push(1);
            other
        });
        other.join().unwrap();
        assert_eq!(*order.lock().unwrap(), [1, 2]);
    }

    /// Without DLSS the title's own `FidelityFX` upscales: never at a Series X
    /// output, and on Series S only from 1280x720 or 1920x1080.
    #[test]
    fn the_titles_own_upscaler_gets_only_sizes_it_takes() {
        use super::upscaler_mode;
        use darner_hle::streamline::Mode;
        let all = [Mode::Dlaa, Mode::Quality, Mode::Balanced, Mode::Performance, Mode::UltraPerformance];
        for mode in all {
            // Nothing needs the path: it is not patched in.
            for (dlss, series_s) in [(false, false), (true, false), (false, true), (true, true)] {
                assert_eq!(upscaler_mode(false, dlss, series_s, mode), (None, None));
            }
            // DLSS takes the upscalings: the scale asked, on both consoles.
            assert_eq!(upscaler_mode(true, true, false, mode), (Some(mode), None));
            assert_eq!(upscaler_mode(true, true, true, mode), (Some(mode), None));
            // Series X without DLSS: left out, and said why.
            let (x, why) = upscaler_mode(true, false, false, mode);
            assert_eq!(x, None);
            assert!(why.is_some_and(|w| w.contains("Series X")), "{why:?}");
            // Series S without DLSS: a scene its tables take.
            let (s, why) = upscaler_mode(true, false, true, mode);
            let s = s.expect("patched in on Series S");
            assert!(matches!(s, Mode::Dlaa | Mode::Quality), "{mode:?} -> {s:?}");
            assert!([[1920, 1080], [1280, 720]].contains(&s.render_size([1920, 1080])), "{s:?}");
            assert_eq!(why.is_some(), s != mode, "{mode:?}");
        }
    }

    #[test]
    fn cpu_feature_check_matches_host() {
        let skip = std::env::var(super::SKIP_CPU_CHECK_ENV).ok();
        #[cfg(target_arch = "x86_64")]
        let expected_ok =
            std::arch::is_x86_feature_detected!("avx2") || skip.as_deref() == Some("1");
        #[cfg(not(target_arch = "x86_64"))]
        let expected_ok = true;
        assert_eq!(super::check_cpu_features().is_ok(), expected_ok);
    }
}

#[cfg(all(test, windows))]
mod startup_archive_tests {
    /// Series 1.0.2.1 is known with its startup archive, which is checked before the title
    /// runs: an RPF9 one passes; another file, one too short and none at all are named.
    #[test]
    fn the_startup_archive_is_checked_before_the_title_runs() {
        let build = darner_game::identify("B99F876B74D4A77F03AF5F878223B27BD647B5C35A79D5DECD9F716504239E93").unwrap();
        assert_eq!((build.label, build.startup_archive), ("Xbox Series master", "appdata0.rpf"));
        let dir = std::env::temp_dir().join(format!("darner-startup-archive-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        assert!(super::check_startup_archive(&file("rpf9.rpf", b"9FPR\0\0\0\0")).is_ok());
        let cases = [
            (file("rpf7.rpf", b"RPF7\0\0\0\0"), "is not an RPF9 archive"),
            (file("short.rpf", b"9F"), "cannot read the startup archive"),
            (dir.join("missing.rpf"), "cannot read the startup archive"),
        ];
        for (path, says) in cases {
            let error = format!("{:#}", super::check_startup_archive(&path).unwrap_err());
            assert!(error.contains(says) && error.contains(&path.display().to_string()), "{error}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every `.rpf` beside the executable and under `pack` must start as RPF9: a zeroed one
    /// (as an upstream report's), a short one and a foreign one are named, in order and
    /// relative to the folder; other files and folders are not looked at.
    #[test]
    fn damaged_archives_of_the_package_are_named() {
        let dir = std::env::temp_dir().join(format!("darner-archives-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["pack/story000_restofworld", "pack/story000/data", "backup"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let file = |name: &str, bytes: &[u8]| std::fs::write(dir.join(name), bytes).unwrap();
        file("appdata0.rpf", b"9FPR\0\0\0\0");
        file("levels.RPF", b"9FPR\0\0\0\0");
        file("audio.rpf", &[0; 64]);
        file("pack/story000/data/maps.rpf", b"9FPR\0\0\0\0");
        file("pack/story000_restofworld/story000_restofworld.rpf", &[0; 64]);
        file("pack/story000/data/short.rpf", b"9F");
        file("pack/story000/data/maps.ttpf", &[0; 64]);
        file("backup/appdata0.rpf", &[0; 64]);
        file("notes.txt", b"not an archive");
        let damaged: Vec<String> = super::damaged_archives(&dir)
            .iter()
            .map(|p| p.strip_prefix(&dir).unwrap().to_string_lossy().replace('\\', "/"))
            .collect();
        assert_eq!(
            damaged,
            ["audio.rpf", "pack/story000/data/short.rpf", "pack/story000_restofworld/story000_restofworld.rpf"]
        );
        let error = format!("{:#}", super::check_archives(&dir, &[]).unwrap_err());
        assert!(error.starts_with("3 of the game's archives") && error.contains("audio.rpf"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
        // a whole package passes
        let whole = std::env::temp_dir().join(format!("darner-archives-whole-{}", std::process::id()));
        std::fs::create_dir_all(whole.join("pack/a")).unwrap();
        std::fs::write(whole.join("common.rpf"), b"9FPR\0\0\0\0").unwrap();
        std::fs::write(whole.join("pack/a/b.rpf"), b"9FPR\0\0\0\0").unwrap();
        assert!(super::check_archives(&whole, &["common.rpf"]).is_ok());
        let _ = std::fs::remove_dir_all(&whole);
    }

    /// An archive of the known build missing beside the executable is named, with a download's
    /// second copy beside it (`appdata0 (1).rpf`, as in #1190) offered as what it may be; the
    /// build's own list names the twelve.
    #[test]
    fn missing_archives_are_named_with_their_look_alikes() {
        let build = darner_game::identify("b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93").unwrap();
        assert_eq!(build.archives.len(), 12);
        assert!(build.archives.contains(&build.startup_archive));
        let dir = std::env::temp_dir().join(format!("darner-archives-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in build.archives.iter().filter(|n| !["appdata0.rpf", "levels.rpf", "data.rpf"].contains(n)) {
            std::fs::write(dir.join(name), b"9FPR\0\0\0\0").unwrap();
        }
        std::fs::write(dir.join("appdata0 (1).rpf"), b"9FPR\0\0\0\0").unwrap();
        std::fs::write(dir.join("levels(2).rpf"), b"9FPR\0\0\0\0").unwrap();
        std::fs::write(dir.join("notes.txt"), b"x").unwrap();
        let missing = super::missing_archives(&dir, build.archives);
        assert_eq!(
            missing,
            [
                ("appdata0.rpf".to_owned(), vec!["appdata0 (1).rpf".to_owned()]),
                ("data.rpf".to_owned(), vec![]),
                ("levels.rpf".to_owned(), vec!["levels(2).rpf".to_owned()]),
            ]
        );
        let error = format!("{:#}", super::check_archives(&dir, build.archives).unwrap_err());
        assert!(error.starts_with("3 of the game's archives are not beside"), "{error}");
        assert!(error.contains("appdata0.rpf (there is appdata0 (1).rpf: rename it"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod cpu_check_tests {
    use super::{SKIP_CPU_CHECK_ENV, check_cpu_features_with};

    #[test]
    fn avx2_present_passes() {
        assert!(check_cpu_features_with(true, None).is_ok());
        assert!(check_cpu_features_with(true, Some("0")).is_ok());
        assert!(check_cpu_features_with(true, Some("1")).is_ok());
    }

    #[test]
    fn avx2_missing_fails_with_clear_error() {
        for skip in [None, Some(""), Some("0"), Some("true")] {
            let err = check_cpu_features_with(false, skip).unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("AVX2"), "unexpected error: {msg}");
            assert!(msg.contains("Xbox Series"), "unexpected error: {msg}");
            assert!(msg.contains(SKIP_CPU_CHECK_ENV), "unexpected error: {msg}");
        }
    }

    #[test]
    fn skip_env_var_bypasses_missing_avx2() {
        assert!(check_cpu_features_with(false, Some("1")).is_ok());
    }
}

// ---- From the port source (`apps/*/src/run.rs`) -------------------------------------------------

/// `DARNER_PORTED_HOOKS=1` (off by default): the port source's start in `run`, on top of Darner's. Its
/// title hooks (`hooks`, `pieces`, `mips`, `copyback`, `heap_events`), its structure builder
/// and upscaler imports (`ported_bvh_builder`, `ported_dlss`), its output size and virtual HUD,
/// its thread placement and settings file, and its settings menu's start options
/// (`menu_choices`). Darner's own counterparts (`DARNER_STREAM_ARENA`, `DARNER_WC_ON_DEMAND`,
/// `DARNER_HEAP_HOOKS`, `DARNER_TABLEFILL`, `DARNER_FIRST_PERSON`, the `FidelityFX` interposer,
/// `native_1440p`) are best left off with it: both sides would hook the same title functions.
#[cfg(windows)]
pub fn ported_hooks_wanted() -> bool {
    std::env::var("DARNER_PORTED_HOOKS").is_ok_and(|v| v.trim() == "1")
}

/// The port source's `--stream-budget` and `--card-budget`, in MB (`main`'s `Run`).
#[cfg(windows)]
static PORTED_BUDGETS: std::sync::OnceLock<(Option<u64>, Option<u64>)> = std::sync::OnceLock::new();

/// Sets the port source's two budgets for [`run`], once, before it.
#[cfg(windows)]
pub fn ported_budgets(stream: Option<u64>, card: Option<u64>) {
    let _ = PORTED_BUDGETS.set((stream, card));
}

#[cfg(windows)]
fn ported_budgets_asked() -> (Option<u64>, Option<u64>) {
    PORTED_BUDGETS.get().copied().unwrap_or((None, None))
}

/// The title's settings file the port source reads its layer values from (`<data>\<id>\settings.ini`).
#[cfg(windows)]
fn ported_settings_file(cfg: &darner_core::Config, exe: &Path) -> std::path::PathBuf {
    let title_dir = exe.parent().unwrap_or(Path::new("."));
    let manifest = std::fs::read_to_string(title_dir.join("MicrosoftGame.config")).unwrap_or_default();
    let title = darner_hle::runtime::Title::from_manifest(&manifest);
    cfg.data_dir.join(format!("{:08X}", title.id)).join("settings.ini")
}

/// The port source's folder for compiled pipelines where one is named: `DARNER_PIPELINE_CACHE_DIR`, else
/// `pipeline_cache_dir` of the title's settings file. A folder asked for that is inside the
/// source tree or cannot be made is said once, and `None` keeps Darner's.
#[cfg(windows)]
fn ported_pipelines_dir(cfg: &darner_core::Config, exe: &Path) -> Option<std::path::PathBuf> {
    use darner_core::config::{PipelinesFrom, cache_dir_at, pipelines_override};
    let settings = ported_settings_file(cfg, exe);
    let setting = darner_hle::settings::layer_value(&settings, "pipeline_cache_dir");
    let env = std::env::var_os("DARNER_PIPELINE_CACHE_DIR");
    let (dir, from) = pipelines_override(env.as_deref(), setting.as_deref())?;
    let by = match from {
        PipelinesFrom::Env => "DARNER_PIPELINE_CACHE_DIR".to_owned(),
        PipelinesFrom::Settings => format!("pipeline_cache_dir in {}", settings.display()),
    };
    match cache_dir_at(&dir) {
        Ok(dir) => {
            let fixed = from == PipelinesFrom::Env && pipelines_override(None, setting.as_deref()).is_some();
            println!(
                "pipelines      kept in {} (from {by}){}",
                dir.display(),
                if fixed { "; fixed by the environment: pipeline_cache_dir (DARNER_PIPELINE_CACHE_DIR)" } else { "" }
            );
            Some(dir)
        }
        Err(e) => {
            println!("pipelines      {} (from {by}) cannot be used ({e:#}); the cache's pipelines folder is used", dir.display());
            None
        }
    }
}

/// The port source's graphics pipeline residency: `DARNER_KEEP_GRAPHICS_PIPELINES`, else the title's
/// settings file's `keep_graphics_pipelines`.
#[cfg(windows)]
fn ported_keep_graphics_pipelines(cfg: &darner_core::Config, exe: &Path) -> bool {
    let settings = ported_settings_file(cfg, exe);
    let keep = darner_hle::settings::layer_value(&settings, "keep_graphics_pipelines");
    keep_graphics_pipelines(std::env::var_os("DARNER_KEEP_GRAPHICS_PIPELINES").as_deref(), keep.as_deref())
}

#[cfg(any(windows, test))]
fn keep_graphics_pipelines(env: Option<&std::ffi::OsStr>, setting: Option<&str>) -> bool {
    env.map_or(setting == Some("on"), |value| value == "1")
}

#[cfg(test)]
mod pipeline_residency_tests {
    use super::keep_graphics_pipelines;
    use std::ffi::OsStr;

    #[test]
    fn residency_is_opt_in_and_environment_overrides_the_settings_file() {
        assert!(!keep_graphics_pipelines(None, None));
        assert!(!keep_graphics_pipelines(None, Some("default")));
        assert!(!keep_graphics_pipelines(None, Some("off")));
        assert!(keep_graphics_pipelines(None, Some("on")));
        assert!(keep_graphics_pipelines(Some(OsStr::new("1")), Some("off")));
        assert!(!keep_graphics_pipelines(Some(OsStr::new("0")), Some("on")));
        assert!(!keep_graphics_pipelines(Some(OsStr::new("invalid")), Some("on")));
    }
}

/// `DARNER_PORTED_CORE_HOOKS` (off by default): only the port source's hooks that tell the renderer core what
/// the title wrote, without the rest of the port source's start (its ray-tracing builder, upscaler
/// and settings). `1` places the heap announcements, the write-combined heap's, the constant alignment and
/// the pipeline wait; a `+`-separated list of `heap`, `wcheap`, `const`, `phases`, `copyback`, `tables`,
/// `bufobj`, `pager`, `pieces` places only those. The last three are in no `1`:
///
/// - `bufobj`: the replacements of the title's buffer creation and lock (`crate::pieces::install`). They
///   are what tells the write-combined heap a buffer's creation and a write lock's opening
///   (`darner_gpu::wcheap` `creating`/`created`/`locked`); `wcheap` alone detours only the ends (unlock,
///   release, ring fill), so with it alone no buffer is ever registered as a buffer object or taken. Places
///   `wcheap` too.
/// - `pager`: the port source's streaming allocator in the title's pager's place (`stream_pager`), the
///   mip streaming replacements it cannot run without (`crate::mips::install`) and the streamed chunks'
///   events (`streamed_final`). Not with `DARNER_STREAM_ARENA=1`, which replaces the same functions.
///   The three can be asked for apart, to find which of them a fault follows:
///   - `spager`: the allocator alone (`stream_pager`). Only with `pmips`: with the arena the title's
///     own pager init never runs, and its mip streaming reads the pool's page table that init builds.
///   - `pmips`: the mip streaming replacements alone (`crate::mips::install`). With `spager`, or with
///     the title's own pager (a pairing neither the port source nor Darner runs: experimental). Not
///     with `DARNER_STREAM_ARENA=1`, which places them itself.
///   - `sfinal`: the streamed chunks' events alone (`streamed_final`): a placed chunk is final, a
///     released one is not, loaded textures' pages are given up at the place, vertex copies' fills go
///     to their pieces. With either allocator: the port source's, Darner's own
///     (`DARNER_STREAM_ARENA=1`), or the title's pager.
/// - `pieces`: `bufobj` and `pager` together: a buffer the title makes over the allocator's arena is a
///   piece of the layer's buffers (`darner_gpu::pieces`), once `DARNER_PORTED_CORE_PIECES=1` opens their
///   range.
#[cfg(windows)]
fn ported_core_hooks(image: &darner_loader::LoadedImage, hash: &str) -> Result<()> {
    let Ok(v) = std::env::var("DARNER_PORTED_CORE_HOOKS") else { return Ok(()) };
    let v = v.trim().to_ascii_lowercase();
    if v.is_empty() || v == "0" {
        return Ok(());
    }
    const OPT_IN: [&str; 8] = ["copyback", "tables", "bufobj", "pager", "pieces", "spager", "pmips", "sfinal"];
    let has = |part: &str| if v == "1" { !OPT_IN.contains(&part) } else { v.split('+').any(|p| p == part) };
    tracing::info!("the port source's core hooks (DARNER_PORTED_CORE_HOOKS={v})");
    let bufobj = has("bufobj") || has("pieces");
    let whole = has("pager") || has("pieces");
    let (spager, pmips, sfinal) = (whole || has("spager"), whole || has("pmips"), whole || has("sfinal"));
    if has("const") {
        crate::hooks::constant_uploads(hash, image.base());
    }
    // (The port source's order: the buffer replacements, the pager, the mip streaming, the streamed chunks.)
    if spager {
        anyhow::ensure!(
            !darner_hle::pager::wanted(),
            "DARNER_PORTED_CORE_HOOKS part pager, spager (or pieces) with DARNER_STREAM_ARENA=1: both replace the title's pager"
        );
        // The pager is not placed unless the mip streaming replacements are: without them the
        // title's mip streaming reads the pool's page table the arena never builds.
        anyhow::ensure!(
            pmips,
            "DARNER_PORTED_CORE_HOOKS part spager without pmips: the title's mip streaming would read the pool's page \
             table the arena never builds"
        );
    }
    if pmips {
        anyhow::ensure!(
            !darner_hle::pager::wanted(),
            "DARNER_PORTED_CORE_HOOKS part pmips with DARNER_STREAM_ARENA=1: the stream arena places the mip streaming \
             replacements itself"
        );
        crate::mips::check(hash, image.base()).map_err(anyhow::Error::msg)?;
    }
    if bufobj {
        crate::pieces::install(hash, image.base()).map_err(anyhow::Error::msg)?;
        tracing::info!("core hooks: the title's buffer creation and lock are replaced (bufobj): their events reach the write-combined heap");
    }
    if spager {
        let stream_budget = ported_budgets_asked().0;
        crate::hooks::stream_pager(hash, image.base(), stream_budget.map(|mb| mb << 20)).map_err(anyhow::Error::msg)?;
    }
    if pmips {
        crate::mips::install(hash, image.base()).map_err(anyhow::Error::msg)?;
    }
    if sfinal {
        crate::hooks::streamed_final(hash, image.base());
    }
    if spager || pmips || sfinal {
        tracing::info!(
            "core hooks: the title's streaming pager {}, its mip streaming {}, the streamed chunks' events {} \
             (pager parts: spager {spager}, pmips {pmips}, sfinal {sfinal})",
            if spager { "replaced" } else if darner_hle::pager::wanted() { "Darner's stream arena" } else { "the title's" },
            if pmips || darner_hle::pager::wanted() { "replaced" } else { "the title's" },
            if sfinal { "heard" } else { "not heard" },
        );
    }
    if has("phases") {
        crate::hooks::render_phases_create(hash, image.base());
    }
    if has("tables") {
        crate::hooks::descriptor_tables(hash, image.base());
    }
    if has("wcheap") || bufobj {
        crate::hooks::wcheap_final(hash, image.base());
    }
    if has("copyback") {
        crate::copyback::install(hash, image.base()).map_err(anyhow::Error::msg)?;
    }
    if has("heap") {
        crate::heap_events::heap_events(hash, image.base());
    }
    Ok(())
}

/// The port source's start (`DARNER_PORTED_HOOKS=1`), in the port source's order, after Darner's own code changes and
/// before the title runs: thread placement, its settings file, its output size and virtual HUD,
/// then its hooks in the title's code. `original` is the executable's bytes.
#[cfg(windows)]
fn ported_title_hooks(
    image: &darner_loader::LoadedImage,
    hash: &str,
    original: Option<&[u8]>,
    console: Console,
) -> Result<()> {
    let series_s = matches!(console, Console::SeriesS);
    // Which processors title threads run on, before anything starts one.
    darner_hle::modules::placement::start();
    // The settings file before the hooks that read it.
    darner_hle::settings::load(darner_hle::runtime::title().settings_file());
    if let Some(res) = darner_hle::settings::requested_resolution() {
        if matches!(res, (3440 | 5120, 1440)) {
            let legacy = if darner_hle::modules::d3d12x::virtual_hud() {
                anyhow::ensure!(!series_s, "experimental virtual HUD requires Series X");
                let size = darner_hle::modules::d3d12x::selected_virtual_size(res)
                    .context("HUD dimensions exceed supported texture limits")?;
                let original = original.context("the executable's bytes for the virtual HUD")?;
                crate::hud_virtual::install(image.base(), hash, original, res)?;
                size
            } else {
                (3840, 2160)
            };
            // SAFETY: the mapped image is live and no title thread has started.
            unsafe { crate::hooks::ultrawide_output(hash, image.base(), series_s, res, legacy)? };
            let _ = darner_core::NATIVE_OUTPUT.set(res);
            println!("resolution     native SDR display mode {}x{}", res.0, res.1);
        } else {
            crate::hooks::ui_pool_for_resolution(hash, image.base(), series_s, res);
        }
    } else if series_s {
        darner_hle::modules::d3d12x::set_default_present_cap(1920, 1080);
    }
    #[cfg(feature = "diagnostics")]
    darner_hle::modules::audio::timing_probe();
    let stream_budget = ported_budgets_asked().0;
    ported_bvh_builder(image, hash)?;
    crate::hooks::constant_uploads(hash, image.base());
    crate::hooks::audio_mix_unlock(hash, image.base());
    crate::hooks::capacities(hash, image.base());
    crate::pieces::install(hash, image.base()).map_err(anyhow::Error::msg)?;
    crate::hooks::stream_pager(hash, image.base(), stream_budget.map(|mb| mb << 20)).map_err(anyhow::Error::msg)?;
    crate::mips::install(hash, image.base()).map_err(anyhow::Error::msg)?;
    crate::hooks::streamed_final(hash, image.base());
    crate::hooks::render_phases(hash, image.base());
    crate::hooks::render_phases_create(hash, image.base());
    crate::hooks::reflex(hash, image.base());
    crate::hooks::global_tables(hash, image.base());
    crate::hooks::descriptor_tables(hash, image.base());
    crate::hooks::wcheap_final(hash, image.base());
    ported_dlss(hash, image)?;
    if darner_hle::modules::d3d12x::virtual_hud()
        && let Some(mode) = darner_game::hooks::hooks(hash).and_then(|hooks| hooks.upscaler_mode)
        && let Some(&output) = darner_core::NATIVE_OUTPUT.get()
        && crate::hooks::frame_reset_for_hud(image.base(), &mode)
    {
        crate::hud_virtual::configure_live(image.base(), image.base() + mode.reset_request, output);
    }
    crate::hooks::view_pool_free(hash, image.base());
    crate::hooks::stream_band_choice(hash, image.base());
    crate::hooks::settings(hash, image.base());
    // (Darner's own first-person view, `DARNER_FIRST_PERSON=1`, hooks the same camera
    // selector: the port source's is placed only without it.)
    if !darner_hle::firstperson::wanted() {
        crate::hooks::first_person(hash, image.base());
    }
    crate::hooks::rain_height_range(hash, image.base());
    crate::copyback::install(hash, image.base()).map_err(anyhow::Error::msg)?;
    #[cfg(feature = "diagnostics")]
    // (the port source's `mip_counts` hook was cut in the merge.)
    #[cfg(feature = "diagnostics")]
    crate::hooks::speech(hash, image.base());
    // (the port source's `video_planes` hook was cut in the merge.)
    crate::heap_events::heap_events(hash, image.base());
    Ok(())
}

/// (From the port source, `DARNER_PORTED_HOOKS=1`.) The title's calls into the console's ray-tracing structure builder
/// (`XboxBvhBuilder.dll`) go to `darner_gpu::bvh`, which answers the prebuild with the host's
/// sizes and the build, rehydrate and copy calls with host structures alone (the prebuild with
/// the DLL's own when the host has no ray tracing), and the title's structure memory is the
/// layer's buffers (`crate::hooks::bvh_memory`). Only if all four imports are there and both
/// memory functions are detoured; else no import is touched (a detour placed runs the function
/// as it was), and nothing builds the title's structures.
#[cfg(windows)]
fn ported_bvh_builder(image: &darner_loader::LoadedImage, hash: &str) -> Result<()> {
    use darner_hle::bvh;
    const DLL: &str = "xboxbvhbuilder";
    const PREBUILD: &str = "?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@";
    let imports = [
        (PREBUILD, bvh::prebuild as *const () as usize),
        ("?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@", bvh::build as *const () as usize),
        ("?RehydrateRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@", bvh::rehydrate as *const () as usize),
        ("?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@", bvh::copy as *const () as usize),
    ];
    // All four first: one missing, or bound to nothing (the prebuild's is called without host
    // ray tracing), leaves every slot as it was.
    let bound = |symbol: &str| image.bound_import(DLL, symbol).is_some_and(|(_, at)| at != 0);
    if let Some((missing, _)) = imports.iter().find(|(symbol, _)| !bound(symbol)) {
        tracing::warn!("hook: none for the ray-tracing structure builder: no bound import {missing}");
        return Ok(());
    }
    if !crate::hooks::bvh_memory(hash, image.base()) {
        tracing::warn!("hook: none for the ray-tracing structure builder: its structure memory's functions are not detoured");
        return Ok(());
    }
    let mut console_prebuild = 0;
    for (symbol, entry) in imports {
        let original = image.hook_import(DLL, symbol, entry)?;
        if symbol == PREBUILD {
            console_prebuild = original.unwrap_or(0);
        }
        tracing::debug!("hook: {symbol} (host ray tracing)");
    }
    bvh::now_hooked(console_prebuild);
    Ok(())
}

/// (From the port source, `DARNER_PORTED_HOOKS=1`.) Unless `DARNER_UPSCALER=off`: the title's `FidelityFX` upscaler is answered
/// by DLSS, FSR or `DittoSR` (`darner_gpu::dlss`, `darner_gpu::fsr`): the four
/// `FidelityFX` imports go to the layer and the title's upscaler pick is
/// detoured to the `FidelityFX` path. Everything is checked first (the build's
/// hooks, the imports, NGX, AMD's runtime and `DittoSR`'s on the host device);
/// each one missing is said, and with none the title is left as it is.
#[cfg(windows)]
fn ported_dlss(hash: &str, image: &darner_loader::LoadedImage) -> Result<()> {
    use darner_hle::dlss;
    const DLL: &str = "amd_fidelityfx_loader_xbox";
    let mode = darner_game::hooks::hooks(hash).and_then(|h| h.upscaler_mode);
    if !dlss::wanted() {
        if let Some(mode) = mode {
            crate::hooks::upscaler_mode_pick_only(image.base(), &mode);
        }
        return Ok(());
    }
    let not_used = |why: &str| {
        println!("dlss           not used: {why}");
        dlss::not_used(why);
        if let Some(mode) = mode {
            crate::hooks::upscaler_mode_pick_only(image.base(), &mode);
        }
    };
    let Some(mode) = mode else {
        println!("dlss           not used: no hooks for this build (the upscaler's pick)");
        dlss::not_used("no hooks for this build (the upscaler's pick)");
        return Ok(());
    };
    let imports = [
        ("ffxCreateContext", dlss::create_context as *const () as usize),
        ("ffxDestroyContext", dlss::destroy_context as *const () as usize),
        ("ffxDispatch", dlss::dispatch as *const () as usize),
        ("ffxQuery", dlss::query as *const () as usize),
    ];
    if let Some((missing, _)) = imports.iter().find(|(symbol, _)| image.bound_import(DLL, symbol).is_none()) {
        not_used(&format!("no import {missing}"));
        return Ok(());
    }
    // Each upscaler readied by itself: one missing leaves the other.
    let mut ready = false;
    let (amd, ditto) = (darner_hle::ffx::Library::Amd, darner_hle::ffx::Library::Ditto);
    for (upscaler, name, prepared) in [
        (dlss::DLSS, "DLSS", dlss::prepare()),
        (dlss::FSR, "FSR", darner_hle::fsr::prepare(amd)),
        (dlss::DITTO, "DittoSR", darner_hle::fsr::prepare(ditto)),
    ] {
        match prepared {
            Ok(line) => {
                println!("dlss           {name}: {line}");
                ready = true;
            }
            Err(why) => {
                println!("dlss           {name} not there: {why}");
                dlss::missing(upscaler, &why);
            }
        }
    }
    if !ready {
        not_used("neither DLSS, FSR nor DittoSR is there");
        return Ok(());
    }
    // The imports first: only the FidelityFX path calls them, and it is not
    // taken until the pick is detoured. The console's FidelityFX code is
    // never called.
    for (symbol, entry) in imports {
        image.hook_import(DLL, symbol, entry)?;
        tracing::debug!("hook: {symbol} (DARNER_UPSCALER)");
    }
    if crate::hooks::upscaler_mode(image.base(), &mode) {
        // Frame generation goes by the upscaler dispatch's inputs.
        crate::hooks::camera_source(hash, image.base());
        // Each generator's answer: NGX's where DLSS's prepare made it
        // ready, AMD's where its runtime loads (`darner_hle::ffx::prepare`).
        for line in darner_hle::dlssfg::prepare() {
            println!("dlss           {line}");
        }
    }
    Ok(())
}

#[cfg(windows)]
/// (From the port source.) The start options chosen in the settings menu (its own file beside the
/// title's settings file, `darner_hle::settings`): each variable the
/// environment does not set is set from it, each budget the command line
/// does not give is taken from it. Also reads NVIDIA's shader heap for the
/// menu. Run before anything reads them (the advisor, the mods, the title).
pub fn menu_choices(exe: &Path, stream: Option<u64>, card: Option<u64>) -> (Option<u64>, Option<u64>) {
    // The port source's settings menu only with the port source's start (`DARNER_PORTED_HOOKS=1`); Darner's F1 menu
    // and `darner play` put their settings into the environment themselves.
    if !ported_hooks_wanted() {
        return (stream, card);
    }
    #[cfg(windows)]
    {
        let own = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "darner.exe".to_owned());
        darner_hle::settings::shader_heap_is(crate::nvprofile::query_heap_mb(&own));
    }
    let Ok(cfg) = darner_core::Config::load() else { return (stream, card) };
    let title_dir = exe.parent().unwrap_or(Path::new("."));
    let manifest = std::fs::read_to_string(title_dir.join("MicrosoftGame.config")).unwrap_or_default();
    let title = darner_hle::runtime::Title::from_manifest(&manifest);
    let Ok(storage) = cfg.data_subdir(&format!("{:08X}/storage", title.id)) else { return (stream, card) };
    let settings = storage.with_file_name("settings.ini");
    let value = |key: &str| darner_hle::settings::menu_value(&settings, key);
    let vars: [(&str, &'static str, fn(&str) -> Option<&'static str>); 14] = [
        ("controls", "DARNER_CONTROLS", |v| match v {
            "mnk" => Some("mnk"),
            "pad" => Some("pad"),
            _ => None,
        }),
        ("prompts", "DARNER_PROMPTS", |v| match v {
            "xbox" => Some("xbox"),
            "playstation" => Some("playstation"),
            "keys" => Some("keys"),
            _ => None,
        }),
        ("ds_triggers", "DARNER_DS_TRIGGERS", |v| (v == "1").then_some("1")),
        ("mfg_unlocker", "DARNER_MFG_UNLOCKER", |v| (v == "1").then_some("1")),
        ("fg_backend", "DARNER_FG_BACKEND", |v| (v == "streamline").then_some("streamline")),
        ("perf_overlay", "DARNER_PERF_OVERLAY", |v| match v {
            "mini" => Some("mini"),
            "1" | "medium" => Some("medium"),
            _ => None,
        }),
        ("advisor", "DARNER_NO_ADVISOR", |v| (v == "0").then_some("1")),
        ("stretch", "DARNER_STRETCH", |v| (v == "1").then_some("1")),
        ("display_mode", "DARNER_DISPLAY_MODE", |v| (v == "borderless").then_some("borderless")),
        ("panel_corner", "DARNER_PANEL_CORNER", |v| match v {
            "top-right" => Some("top-right"),
            "bottom-left" => Some("bottom-left"),
            "bottom-right" => Some("bottom-right"),
            _ => None,
        }),
        ("panel_opacity", "DARNER_PANEL_OPACITY", |v| match v {
            "0" => Some("0"),
            "25" => Some("25"),
            "75" => Some("75"),
            "100" => Some("100"),
            _ => None,
        }),
        ("panel_small_detail", "DARNER_PANEL_SMALL_DETAIL", |v| (v == "0").then_some("0")),
        ("panel_scale", "DARNER_PANEL_SCALE", |v| match v {
            "50" => Some("50"),
            "60" => Some("60"),
            "70" => Some("70"),
            "80" => Some("80"),
            "90" => Some("90"),
            "110" => Some("110"),
            "120" => Some("120"),
            "130" => Some("130"),
            "140" => Some("140"),
            "150" => Some("150"),
            _ => None,
        }),
        ("panel_color", "DARNER_PANEL_COLOR", |v| match v {
            "plum" => Some("plum"),
            "graphite" => Some("graphite"),
            "navy" => Some("navy"),
            "petrol" => Some("petrol"),
            "forest" => Some("forest"),
            "wine" => Some("wine"),
            "violet" => Some("violet"),
            "brown" => Some("brown"),
            "midnight" => Some("midnight"),
            _ => None,
        }),
    ];
    for (key, var, to) in vars {
        if std::env::var_os(var).is_some() {
            continue;
        }
        if let Some(to) = value(key).as_deref().and_then(to) {
            // SAFETY: at the start, before any thread of ours reads the environment.
            unsafe { std::env::set_var(var, to) };
            darner_hle::settings::set_by_menu(var);
            println!("settings       menu: {var}={to}");
        }
    }
    let budget = |key: &str| value(key).and_then(|v| crate::parse_budget_mb(&v).ok());
    (stream.or_else(|| budget("stream_budget")), card.or_else(|| budget("card_budget")))
}

#[cfg(not(windows))]
pub fn run(_: &Path, _: Unimplemented, _: bool, _: bool, _: Console) -> Result<()> {
    anyhow::bail!("running titles requires Windows")
}

/// Bytes as lower-case hex.
#[cfg(windows)]
fn hex_str(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The known build's code patches (`DARNER_TITLE_PATCHES=0`: none; none
/// either unless `own_upscaler`: they make the title keep its own upscaler,
/// and the `FidelityFX` path of DLSS and frame generation needs the title's
/// choice left alone), then
/// any from `DARNER_TITLE_PATCH=<rva>:<old hex>:<new hex>,...` and
/// `DARNER_SKIP_TO_IIS`. The old
/// bytes must be there (another build of the title is refused), and the
/// patched copy has a file name of its own.
#[cfg(windows)]
fn apply_title_patches(
    prepared: &mut darner_loader::PreparedImage,
    build: Option<&darner_game::KnownBuild>,
    own_upscaler: bool,
) -> Result<()> {
    let mut patches = Vec::new();
    let mut names = Vec::new();
    if !own_upscaler && build.is_some_and(|b| !b.patches.is_empty()) {
        println!("title patch    none: the title's FidelityFX path is asked for, its choice of upscaler is left to it");
    } else if std::env::var("DARNER_TITLE_PATCHES").as_deref() != Ok("0") {
        for p in build.map_or(&[][..], |b| b.patches) {
            patches.push((p.rva, p.expect.to_vec(), p.write.to_vec()));
            names.push(p.name.to_owned());
        }
    }
    let spec = std::env::var("DARNER_TITLE_PATCH").unwrap_or_default();
    for one in spec.split(',').filter(|p| !p.trim().is_empty()) {
        let parts: Vec<&str> = one.split(':').collect();
        anyhow::ensure!(
            parts.len() == 3,
            "DARNER_TITLE_PATCH entry is not <rva>:<old>:<new>: {one}"
        );
        let rva = u32::from_str_radix(parts[0].trim().trim_start_matches("0x"), 16)?;
        patches.push((rva, from_hex(parts[1])?, from_hex(parts[2])?));
        names.push("DARNER_TITLE_PATCH".to_owned());
    }
    // `DARNER_SKIP_TO_IIS=1` or `all`: the title's -skipToIIS switch (`darner_loader::scenes`).
    let skip = std::env::var("DARNER_SKIP_TO_IIS").unwrap_or_default();
    for p in darner_loader::scenes::patches(skip.trim()) {
        patches.push(p);
        names.push("DARNER_SKIP_TO_IIS".to_owned());
    }
    if patches.is_empty() {
        return Ok(());
    }
    prepared.patch(&patches)?;
    for ((rva, old, new), name) in patches.iter().zip(names) {
        println!(
            "title patch    +{rva:#x} {name}: {} -> {}",
            hex_str(old),
            hex_str(new)
        );
    }
    Ok(())
}

/// Bytes from hex digits.
#[cfg(windows)]
fn from_hex(s: &str) -> Result<Vec<u8>> {
    let s = s.trim();
    anyhow::ensure!(s.len().is_multiple_of(2), "odd hex length: {s}");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(anyhow::Error::from))
        .collect()
}

/// `DARNER_HOOKS_CHECK`'s line, also kept in `%LOCALAPPDATA%\darner\logs\hooks-check.txt`
/// (a run started without a console loses its standard output).
#[cfg(windows)]
fn hooks_check_note(line: &str) {
    if let Some(dir) = std::env::var_os("LOCALAPPDATA") {
        let path = std::path::Path::new(&dir).join("darner").join("logs").join("hooks-check.txt");
        let _ = std::fs::write(path, format!("hooks check    {line}\n"));
    }
}
