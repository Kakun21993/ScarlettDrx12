//! darner.exe exports `D3D12SDKVersion` and `D3D12SDKPath` (main.rs): Windows'
//! Direct3D 12 reads them from the process's executable to load Microsoft's
//! newer runtime from `D3D12\` beside it. An executable exports nothing by
//! itself, so the linker is told to.
//!
//! Direct3D 12 reads `D3D12SDKVersion` when `d3d12.dll` is loaded. Imported the
//! usual way, it is loaded before `main` runs, so the version `main` sets from
//! the `D3D12` folder (or Windows' own, without one) came too late and every
//! start asked for 614. Loaded on its first use instead, it reads that version.
//!
//! `/EXPORT:` and `/DELAYLOAD:` are MSVC's. A GNU linker takes the same two
//! names from a module definition file, and exporting them there also keeps
//! them from `--gc-sections`; without it the executable's export directory is
//! empty, Windows never sees a version, and every start asks its own Direct3D
//! 12 for shader model 6.6 — which Windows 10's stops at 6.5, so the game is
//! refused before a frame is drawn. `d3d12.dll` is imported the usual way
//! there: loaded before `main`, it reads the 614 the static starts with, which
//! is the version the `D3D12` folder holds.
//!
//! The program's icon (`darner.ico` beside this file, when there is one) goes in as a compiled
//! resource file written here, so no resource compiler is needed. It is the icon of the file
//! in Explorer and on the taskbar; a launcher that starts darner.exe shows its own.
//!
//! From the port source: the build also compiles the replacement shaders.
//! The replacement shaders (`shaders/replace/`, its `README.md`) are loaded
//! by the layer from `target/shader-replace/`, compiled. They are compiled
//! here so that no build of the program leaves them out or behind their
//! sources: each `<16 hex>.<stage>.hlsl` into `<16 hex>.<stage>.dxil` when
//! that is missing or older than the source or than any include (`*.hlsli`,
//! `*.h` under `shaders/`); and a `.views` or `.interface` file beside a
//! source is copied beside the output. A file that fails, or is misnamed,
//! fails the build.
//!
//! The compiler is dxc: the one `DXC` names, else on a Windows host the
//! newest of the Windows Kits, else `dxc` on the path. Flags: `-O3` (dxc's
//! default, stated); validation on, which also writes the container's hash
//! (native D3D12 refuses a container without one outside developer mode);
//! `-Qstrip_reflect` drops the reflection part, which no runtime reads.
//!
//! The script runs again when anything under `shaders/` changes, and when
//! the output folder does: a compiled file taken out of it (to see a fault
//! go with a replacement) is put back by the next build. A build that
//! wrote into that folder is therefore followed by one more run of the
//! script, which writes nothing.
//!
//! Without a dxc that starts, the build says so in a warning and compiles none
//! (the program still builds; `DARNER_SHADER_REPLACE` then finds no `.dxil`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    stamp();
    if let Ok("msvc") = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() {
        icon();
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKVersion,DATA");
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKPath,DATA");
        // The hybrid-laptop hints (main.rs): NVIDIA's and AMD's drivers look them up in the
        // executable's export directory to give the process the discrete card.
        println!("cargo:rustc-link-arg-bins=/EXPORT:NvOptimusEnablement,DATA");
        println!("cargo:rustc-link-arg-bins=/EXPORT:AmdPowerXpressRequestHighPerformance,DATA");
        // From the port source, only in a build made with `DARNER_PORTED_DELAYLOAD_WINMM=1`: a
        // `winmm.dll` proxy beside the program is then loaded by `mods::load_winmm`
        // (`DARNER_PORTED_MODS=1`), not while Windows starts the process, so mods
        // that read the host's name see `DARNER_HOST_NAME` (`src/host_name.rs`).
        // Off by default: Darner's MFG Unlocker proxy (`winmm.dll` beside
        // darner.exe) is loaded by Windows at the start, before the device.
        println!("cargo:rerun-if-env-changed=DARNER_PORTED_DELAYLOAD_WINMM");
        if std::env::var("DARNER_PORTED_DELAYLOAD_WINMM").is_ok_and(|v| v.trim() == "1") {
            println!("cargo:rustc-link-arg-bins=/DELAYLOAD:winmm.dll");
        }
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:d3d12.dll");
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
    } else {
        let out = std::env::var("OUT_DIR").expect("cargo sets OUT_DIR");
        let def = std::path::Path::new(&out).join("darner-exports.def");
        std::fs::write(
            &def,
            "EXPORTS\nD3D12SDKVersion DATA\nD3D12SDKPath DATA\nNvOptimusEnablement DATA\nAmdPowerXpressRequestHighPerformance DATA\n",
        )
            .expect("the .def is written into OUT_DIR");
        println!("cargo:rustc-link-arg-bins={}", def.display());
    }
    replacements();
}
/// The date of this build and what moves with the code, for the window title's build number
/// (`src/build_stamp.rs` puts them together). Run on every build of this crate (a file that
/// is never there counts as changed), so the date is the day the program was made; only this
/// crate depends on it. Without git (a source archive) only the date is stamped. Empty values
/// mean "not known".
fn stamp() {
    println!("cargo:rerun-if-changed=build-stamp-never-exists");
    let git = |args: &[&str], env: &[(&str, &str)]| {
        std::process::Command::new("git")
            .args(args)
            .envs(env.iter().copied())
            .current_dir(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    // The local date: the clock plus the zone's offset, which git states in "<seconds> +0100"
    // (given names, so it answers where no identity is set); UTC without git.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let offset = git(&["var", "GIT_COMMITTER_DATE"], &[("GIT_COMMITTER_NAME", "x"), ("GIT_COMMITTER_EMAIL", "x@x")])
        .and_then(|s| {
            let zone = s.split_whitespace().nth(1)?.to_owned();
            let (sign, digits) = zone.split_at(1);
            let (h, m) = (digits.get(..2)?.parse::<i64>().ok()?, digits.get(2..4)?.parse::<i64>().ok()?);
            Some((h * 3600 + m * 60) * if sign == "-" { -1 } else { 1 })
        })
        .unwrap_or(0);
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = (now + offset).div_euclid(86400) + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let date = format!("{year:04}-{month:02}-{day:02}");
    // Commits made on that date, and since the last release tag (as the build name counts them).
    let today = git(&["rev-list", "--count", &format!("--since={date} 00:00:00"), "HEAD"], &[]);
    let since = match git(&["describe", "--tags", "--match", "v20*", "--long", "HEAD"], &[]) {
        Some(d) => d.rsplit('-').nth(1).map(str::to_owned),
        None => git(&["rev-list", "--count", "HEAD"], &[]),
    };
    // A hand-made release (HEAD exactly on a release tag) keeps the tag's name in the title.
    let tag = git(&["describe", "--tags", "--match", "v20*", "--exact-match", "HEAD"], &[]);
    // A build named by hand (`DARNER_BUILD_NAME`) keeps that name in the title.
    let named = std::env::var("DARNER_BUILD_NAME").is_ok_and(|v| !v.trim().is_empty());
    println!("cargo:rustc-env=DARNER_STAMP_DATE={date}");
    println!("cargo:rustc-env=DARNER_STAMP_TODAY={}", today.unwrap_or_default());
    println!("cargo:rustc-env=DARNER_STAMP_SINCE={}", since.unwrap_or_default());
    println!("cargo:rustc-env=DARNER_STAMP_TAG={}", tag.unwrap_or_default());
    println!("cargo:rustc-env=DARNER_STAMP_NAMED={}", if named { "1" } else { "" });
}

/// Writes `darner.ico` as a `.res` (an empty first entry, each picture as `RT_ICON`, then the
/// `RT_GROUP_ICON` that lists them) and hands it to the linker.
fn icon() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
    let file = std::path::Path::new(&dir).join("darner.ico");
    println!("cargo:rerun-if-changed={}", file.display());
    let Ok(ico) = std::fs::read(&file) else { return };
    let word = |at: usize| u16::from_le_bytes([ico[at], ico[at + 1]]) as usize;
    let long = |at: usize| u32::from_le_bytes([ico[at], ico[at + 1], ico[at + 2], ico[at + 3]]) as usize;
    if ico.len() < 6 || word(0) != 0 || word(2) != 1 || ico.len() < 6 + 16 * word(4) {
        println!("cargo:warning=darner.ico is not an icon file: no icon");
        return;
    }
    fn entry(out: &mut Vec<u8>, kind: u16, id: u16, data: &[u8]) {
        out.extend((data.len() as u32).to_le_bytes());
        out.extend(32u32.to_le_bytes());
        for n in [0xFFFF, kind, 0xFFFF, id] {
            out.extend(n.to_le_bytes());
        }
        out.extend(0u32.to_le_bytes()); // data version
        out.extend(0x1030u16.to_le_bytes()); // moveable, pure, discardable
        out.extend(0x0409u16.to_le_bytes()); // language
        out.extend([0u8; 8]); // version, characteristics
        out.extend(data);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
    }
    let mut res = Vec::new();
    entry(&mut res, 0, 0, &[]);
    let count = word(4);
    let mut group = ico[..6].to_vec();
    for i in 0..count {
        let at = 6 + 16 * i;
        let (size, offset) = (long(at + 8), long(at + 12));
        let Some(picture) = ico.get(offset..offset + size) else {
            println!("cargo:warning=darner.ico is cut short: no icon");
            return;
        };
        entry(&mut res, 3, i as u16 + 1, picture);
        group.extend(&ico[at..at + 12]);
        group.extend((i as u16 + 1).to_le_bytes());
    }
    entry(&mut res, 14, 1, &group);
    let out = std::path::Path::new(&std::env::var("OUT_DIR").expect("cargo sets OUT_DIR")).join("darner-icon.res");
    std::fs::write(&out, res).expect("the .res is written into OUT_DIR");
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

/// A replacement's stage names and dxc's target profiles.
const STAGES: [(&str, &str); 4] = [("compute", "cs_6_6"), ("pixel", "ps_6_6"), ("vertex", "vs_6_6"), ("mesh", "ms_6_6")];

/// The target profile of a file named `<16 hex>.<stage>` (without its
/// extension); `None` for any other name.
fn profile(name: &str) -> Option<&'static str> {
    let (hash, stage) = name.split_once('.')?;
    if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    STAGES.iter().find(|(s, _)| *s == stage).map(|(_, p)| *p)
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// The newest include under `dir`, by modification time.
fn newest_include(dir: &Path, newest: &mut Option<SystemTime>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            newest_include(&path, newest);
        } else if matches!(path.extension().and_then(|e| e.to_str()), Some("hlsli" | "h")) {
            *newest = (*newest).max(modified(&path));
        }
    }
}

fn dxc() -> PathBuf {
    if let Some(named) = std::env::var_os("DXC").filter(|d| !d.is_empty()) {
        return named.into();
    }
    #[cfg(windows)]
    {
        let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
        let mut found: Vec<PathBuf> = std::fs::read_dir(kits)
            .into_iter()
            .flatten()
            .flatten()
            .map(|version| version.path().join("x64").join("dxc.exe"))
            .filter(|exe| exe.is_file())
            .collect();
        found.sort();
        if let Some(newest) = found.pop() {
            return newest;
        }
    }
    "dxc".into()
}

/// One file compiled; written beside the output and renamed, so a reader
/// never sees half a file, and on failure the old output stays.
fn compile(
    dxc: &Path,
    from: &Path,
    to: &Path,
    profile: &str,
    heap_size: Option<u32>,
    opt_flag: &str,
) -> Result<(), String> {
    let part = to.with_extension("dxil.part");
    let mut command = Command::new(dxc);
    command.args(["-nologo", "-T", profile, "-E", "main", "-HV", "2021", opt_flag, "-Qstrip_reflect"]);
    if let Some(size) = heap_size {
        // No -validator-version pin: dxc 1.8 (the current Windows SDK) rejects
        // 1.9, and the DXIL it emits is what every existing replacement uses.
        command.arg(format!("-DDARNER_VIEW_HEAP_SIZE={size}u"));
    }
    let run = command
        .arg(from)
        .arg("-Fo")
        .arg(&part)
        .output()
        .map_err(|e| format!("dxc ({}) did not start: {e}; name the compiler in DXC", dxc.display()))?;
    if !run.status.success() {
        return Err(format!("{}:\n{}", from.display(), String::from_utf8_lossy(&run.stderr)));
    }
    std::fs::rename(&part, to).map_err(|e| format!("{}: {e}", to.display()))
}

fn parallel_jobs() -> usize {
    if let Ok(val) = std::env::var("DARNER_DXC_JOBS")
        && let Ok(n) = val.trim().parse::<usize>()
    {
        return n.clamp(1, 16);
    }
    std::thread::available_parallelism().map_or(2, |n| n.get().min(4))
}

fn replacements() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
    let shaders = repo.join("shaders");
    let sources = shaders.join("replace");
    let out = repo.join("target").join("shader-replace");
    println!("cargo:rerun-if-changed={}", shaders.display());
    println!("cargo:rerun-if-changed={}", out.display());
    println!("cargo:rerun-if-env-changed=DXC");
    println!("cargo:rerun-if-env-changed=DARNER_DXC_JOBS");
    let Ok(entries) = std::fs::read_dir(&sources) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    files.sort();
    std::fs::create_dir_all(&out).unwrap_or_else(|e| panic!("{}: {e}", out.display()));
    let mut include = None;
    newest_include(&shaders, &mut include);
    let mut failed: Vec<String> = Vec::new();
    let mut jobs: Vec<(&Path, PathBuf, &'static str, Option<u32>, &'static str)> = Vec::new();
    for path in &files {
        let (Some(name), Some(kind)) =
            (path.file_stem().and_then(|s| s.to_str()), path.extension().and_then(|e| e.to_str()))
        else {
            continue;
        };
        if !matches!(kind, "hlsl" | "views" | "interface") {
            continue;
        }
        let Some(profile) = profile(name) else {
            failed.push(format!("{}: not named <16 hex digits>.<compute|pixel|vertex|mesh>.{kind}", path.display()));
            continue;
        };
        let from = modified(path);
        if kind != "hlsl" {
            let to = out.join(format!("{name}.{kind}"));
            if modified(&to) < from
                && let Err(e) = std::fs::copy(path, &to)
            {
                failed.push(format!("{}: {e}", to.display()));
            }
            continue;
        }
        let source = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let uses_layout = source.lines().any(|line| line.trim() == "#include \"view_heap_layout.hlsli\"");
        let needs_nvidia_od = name == "191ecaed66eea3b1.compute";
        let variants: Vec<(PathBuf, Option<u32>, &str)> = [
            (out.clone(), uses_layout.then_some(1_000_000), "-O3"),
        ]
        .into_iter()
        .chain(uses_layout.then(|| (out.join("heap-2097152"), Some(2_097_152), "-O3")))
        .chain(needs_nvidia_od.then(|| (out.join("nvidia-od"), uses_layout.then_some(1_000_000), "-Od")))
        .chain((needs_nvidia_od && uses_layout).then(|| {
            (out.join("nvidia-od").join("heap-2097152"), Some(2_097_152), "-Od")
        }))
        .collect();
        for (dir, heap_size, opt_flag) in variants {
            std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
            let to = dir.join(format!("{name}.dxil"));
            if modified(&to).is_some_and(|made| Some(made) >= from && Some(made) >= include) {
                continue;
            }
            jobs.push((path.as_path(), to, profile, heap_size, opt_flag));
        }
    }
    if !jobs.is_empty() {
        let compiler = dxc();
        if Command::new(&compiler).arg("--version").output().is_err() {
            println!(
                "cargo:warning=replacement shaders: dxc ({}) did not start; none compiled (name the compiler in DXC)",
                compiler.display()
            );
            assert!(failed.is_empty(), "replacement shaders:
{}", failed.join("
"));
            return;
        }
        // Keep large compute shaders (e.g. >150 KiB such as 191ecaed66eea3b1)
        // serialized so peak compiler RAM never stacks across parallel workers (#249).
        const HEAVY_SHADER_BYTES: u64 = 150 * 1024;
        let (serial_jobs, parallel_jobs_list): (Vec<_>, Vec<_>) = jobs
            .into_iter()
            .partition(|(from, _, _, _, _)| std::fs::metadata(from).is_ok_and(|m| m.len() > HEAVY_SHADER_BYTES));
        for (from, to, profile, heap_size, opt_flag) in serial_jobs {
            if let Err(e) = compile(&compiler, from, &to, profile, heap_size, opt_flag) {
                failed.push(e);
            }
        }
        if !parallel_jobs_list.is_empty() {
            let workers = parallel_jobs().min(parallel_jobs_list.len());
            let next = AtomicUsize::new(0);
            let compile_failed = Mutex::new(Vec::new());
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(|| {
                        loop {
                            let index = next.fetch_add(1, Ordering::Relaxed);
                            let Some(&(from, ref to, profile, heap_size, opt_flag)) = parallel_jobs_list.get(index) else {
                                break;
                            };
                            if let Err(e) = compile(&compiler, from, to, profile, heap_size, opt_flag) {
                                compile_failed.lock().unwrap().push((index, e));
                            }
                        }
                    });
                }
            });
            let mut compile_failed = compile_failed.into_inner().unwrap();
            compile_failed.sort_by_key(|(index, _)| *index);
            failed.extend(compile_failed.into_iter().map(|(_, e)| e));
        }
    }
    assert!(failed.is_empty(), "replacement shaders:\n{}", failed.join("\n"));
}
