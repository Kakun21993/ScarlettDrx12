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
fn main() {
    stamp();
    match std::env::var("CARGO_CFG_TARGET_ENV").as_deref() {
        Ok("msvc") => {
            icon();
            println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKVersion,DATA");
            println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKPath,DATA");
            println!("cargo:rustc-link-arg-bins=/DELAYLOAD:d3d12.dll");
            println!("cargo:rustc-link-arg-bins=delayimp.lib");
        }
        _ => {
            let out = std::env::var("OUT_DIR").expect("cargo sets OUT_DIR");
            let def = std::path::Path::new(&out).join("darner-exports.def");
            std::fs::write(&def, "EXPORTS\nD3D12SDKVersion DATA\nD3D12SDKPath DATA\n")
                .expect("the .def is written into OUT_DIR");
            println!("cargo:rustc-link-arg-bins={}", def.display());
        }
    }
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
        Some(d) => d.rsplitn(3, '-').nth(1).map(str::to_owned),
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

/// Writes `darner.ico` as a `.res` (an empty first entry, each picture as RT_ICON, then the
/// RT_GROUP_ICON that lists them) and hands it to the linker.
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
