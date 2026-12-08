//! darner-convert: a small window that converts the game's streaming data to GDeflate,
//! for the card to decode (the second of Darner's two streaming modes; the first, decoding
//! on the CPU, needs nothing converted). This tool is the only place a conversion happens:
//! the game never converts while it runs.
//!
//! Started from inside the game's folder it finds the game there and writes beside it to
//! `<game folder>-GDeflate`; otherwise the two folders are picked. The originals are only
//! read. The window (`window.rs`) holds no conversion logic: it drives a `backend::Backend`
//! (`repack::Repack`, over `darner-repack`) and shows what `state::next` makes of the
//! backend's reports.
//!
//! `--runtime <folder>` names the folder of the GDeflate codec (`dstorage.dll`,
//! `dstoragecore.dll`; else `DARNER_DSTORAGE_RUNTIME`, else this program's folder).
//! `--demo` runs the window against `backend::Fake` (nothing read or written) and starts
//! a simulated conversion by itself; `--demo-short` gives the fake output volume too little
//! room; `--exit-after-ms N` closes the window after N ms (cancelling a running
//! conversion first), for a start-and-exit check.
//!
//! `rpf-list <archive> [--game <exe>] [--verify] [--names]` opens no window:
//! it lists what an `.rpf` archive holds (`rpf_list.rs`).
//! `rpf-census <folder-or-archive>... --game <exe> [--nested]` neither: what
//! the game's archives hold by kind and size, and their textures
//! (`rpf_census.rs`).
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod backend;
#[cfg(windows)]
mod repack;
#[cfg(windows)]
mod rpf_census;
#[cfg(windows)]
mod rpf_list;
mod state;
#[cfg(windows)]
mod window;

use std::path::PathBuf;
use std::process::ExitCode;

/// What the command line asked for.
#[derive(Debug, Default, PartialEq, Eq)]
struct Options {
    demo: bool,
    demo_short: bool,
    exit_after_ms: Option<u32>,
    runtime: Option<PathBuf>,
}

fn options(args: impl IntoIterator<Item = String>) -> Result<Options, String> {
    let mut o = Options::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--demo" => o.demo = true,
            "--demo-short" => {
                o.demo = true;
                o.demo_short = true;
            }
            "--exit-after-ms" => {
                let n = args.next().ok_or("--exit-after-ms needs a number")?;
                o.exit_after_ms = Some(n.parse().map_err(|_| format!("--exit-after-ms: not a number: {n}"))?);
            }
            "--runtime" => o.runtime = Some(PathBuf::from(args.next().ok_or("--runtime needs a folder")?)),
            other => {
                return Err(format!(
                    "unknown argument: {other}\nArguments: --runtime <folder>, --demo, --demo-short, --exit-after-ms N"
                ));
            }
        }
    }
    Ok(o)
}

#[cfg(windows)]
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "rpf-list") {
        return rpf_list::main(&args[1..]);
    }
    if args.first().is_some_and(|a| a == "rpf-census") {
        return rpf_census::main(&args[1..]);
    }
    let o = match options(args) {
        Ok(o) => o,
        Err(why) => {
            window::error_box(&why);
            return ExitCode::FAILURE;
        }
    };
    let backend: std::sync::Arc<dyn backend::Backend> = if o.demo {
        std::sync::Arc::new(backend::Fake::demo(o.demo_short))
    } else {
        std::sync::Arc::new(repack::Repack { runtime: o.runtime })
    };
    match window::run(backend, window::Run { auto_start: o.demo, exit_after_ms: o.exit_after_ms }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            window::error_box(&why);
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn main() -> ExitCode {
    let _ = options(std::env::args().skip(1));
    eprintln!("darner-convert is a Windows program.");
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Result<Options, String> {
        options(list.iter().map(|s| s.to_string()))
    }

    #[test]
    fn reads_demo_and_exit_after() {
        assert_eq!(
            args(&["--demo", "--exit-after-ms", "1500"]),
            Ok(Options { demo: true, demo_short: false, exit_after_ms: Some(1500), runtime: None })
        );
        assert!(args(&["--exit-after-ms"]).is_err());
        assert!(args(&["--frobnicate"]).is_err());
    }

    #[test]
    fn reads_the_runtime_folder() {
        assert_eq!(args(&["--runtime", r"D:\Runtime"]).unwrap().runtime, Some(PathBuf::from(r"D:\Runtime")));
        assert!(args(&["--runtime"]).is_err());
    }
}
