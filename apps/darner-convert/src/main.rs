//! darner-convert: a small window that converts the game's streaming data to GDeflate,
//! for the card to decode (the second of Darner's two streaming modes; the first, decoding
//! on the CPU, needs nothing converted).
//!
//! Started from inside the game's folder it finds the game there and writes beside it to
//! `<game folder>-GDeflate`; otherwise the two folders are picked. The originals are only
//! read. The window (`window.rs`) holds no conversion logic: it drives a `backend::Backend`
//! and shows what `state::next` makes of the backend's reports.
//!
//! `--demo` runs the window against `backend::Fake` (nothing read or written) and starts
//! a simulated conversion by itself; `--demo-short` gives the fake output volume too little
//! room; `--exit-after-ms N` closes the window after N ms (cancelling a running
//! conversion first), for a start-and-exit check.
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod backend;
mod state;
#[cfg(windows)]
mod window;

use std::process::ExitCode;

/// What the command line asked for.
#[derive(Debug, Default, PartialEq, Eq)]
struct Options {
    demo: bool,
    demo_short: bool,
    exit_after_ms: Option<u32>,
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
            other => return Err(format!("unknown argument: {other}\nArguments: --demo, --demo-short, --exit-after-ms N")),
        }
    }
    Ok(o)
}

#[cfg(windows)]
fn main() -> ExitCode {
    let o = match options(std::env::args().skip(1)) {
        Ok(o) => o,
        Err(why) => {
            window::error_box(&why);
            return ExitCode::FAILURE;
        }
    };
    // shortcut: the conversion library is wired here once it exists; until then only the
    // stand-in can be run.
    let backend: std::sync::Arc<dyn backend::Backend> = if o.demo {
        std::sync::Arc::new(backend::Fake::demo(o.demo_short))
    } else {
        window::error_box("The conversion library is not part of this build yet. Start with --demo to see the window.");
        return ExitCode::FAILURE;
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
            Ok(Options { demo: true, demo_short: false, exit_after_ms: Some(1500) })
        );
        assert!(args(&["--exit-after-ms"]).is_err());
        assert!(args(&["--frobnicate"]).is_err());
    }
}
