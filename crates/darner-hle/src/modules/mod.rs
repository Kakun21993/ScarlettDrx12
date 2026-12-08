//! Implementations, one module per area of the console API.
//!
//! Adding an API: write an `extern "system"` function named exactly like
//! the import, then list it with `hle_export!` in the module's `module()`.
//! Run `darner census` over your titles to see what is still missing.
//!
//! Planned areas (driven by census results, not by completeness):
//! `file` (package paths), `thread` (TLS callbacks for title threads),
//! `xaudio2`, `xstore` stubs.

#[cfg(windows)]
pub mod apu;
pub mod audio;
pub mod bink;
pub mod d3d12x;
pub mod display;
pub mod dsp;
#[cfg(windows)]
pub mod dstorage;
#[cfg(windows)]
pub mod fidelityfx;
#[cfg(windows)]
pub mod files;
pub mod gameinput;
#[cfg(windows)]
pub mod icon;
pub mod kernel;
#[cfg(windows)]
pub mod lifecycle;
#[cfg(windows)]
pub mod media;
#[cfg(windows)]
pub mod net;
#[cfg(windows)]
pub mod placement;
pub mod rpcrt4;
pub mod speech;
pub mod storage;
#[cfg(windows)]
pub mod theme;
#[cfg(windows)]
pub mod waits;
pub mod xasync;
#[cfg(windows)]
pub mod xboxbvh;
pub mod xg;
#[cfg(windows)]
pub mod xaudio2;
pub mod xcurl;
pub mod xgame;
pub mod xgameruntime;
pub mod xgamesave;
pub mod xgameui;
#[cfg(windows)]
pub mod xmem;
pub mod xnetworking;
pub mod xpackage;
pub mod xstore;
pub mod xsystem;
pub mod xuser;

use crate::HleModule;

pub(crate) fn all() -> Vec<HleModule> {
    let mut all = vec![
        kernel::module(),
        xgameruntime::module(),
        gameinput::module(),
        d3d12x::module(),
        audio::module(),
        dsp::module(),
        xg::module(),
    ];
    #[cfg(windows)]
    all.push(apu::module());
    #[cfg(windows)]
    all.push(media::module());
    #[cfg(windows)]
    all.push(media::readers());
    #[cfg(windows)]
    all.push(xaudio2::module());
    all.push(xcurl::module());
    #[cfg(windows)]
    all.push(dstorage::module());
    #[cfg(windows)]
    all.push(files::module());
    #[cfg(windows)]
    all.push(lifecycle::module());
    #[cfg(windows)]
    all.push(net::module());
    all.push(rpcrt4::module());
    #[cfg(windows)]
    all.push(xmem::module());
    #[cfg(windows)]
    all.push(xsystem::module());
    // `DARNER_CORES`, `DARNER_TITLE_THREADS_LOG=1` or `DARNER_DENORMALS=flush`
    // (all unset: none): the title's `CreateThread` and `SetThreadAffinityMask` are ours.
    #[cfg(windows)]
    all.extend(placement::module());
    // The title's `Sleep`, with its caller noted for the frame's waits
    // (`DARNER_CARD_TIMES`; a plain `Sleep` otherwise). From the port source, behind
    // `DARNER_PORTED_FRAMEWAITS=1`: Darner passes the title's `Sleep` to the host.
    #[cfg(windows)]
    if std::env::var_os("DARNER_PORTED_FRAMEWAITS").is_some_and(|v| v == "1") {
        all.push(waits::module());
    }
    // Hardware ray tracing (`DARNER_HW_RT=1`): the title's `XboxBvhBuilder.dll` is ours.
    #[cfg(windows)]
    if darner_gpu::hwrt::requested() {
        all.push(xboxbvh::module());
    }
    all
}

/// `DARNER_TRAINER=1` (off by default): a trainer runs inside the title (a mod menu).
/// Its controller page is mapped (`gameinput::menu_share`), so its menu opens from the pad.
pub(crate) fn trainer() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| trainer_said(std::env::var_os("DARNER_TRAINER").as_deref()))
}

/// Whether a value of `DARNER_TRAINER` turns it on (surrounding whitespace ignored).
fn trainer_said(value: Option<&std::ffi::OsStr>) -> bool {
    value
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|v| v.trim() == "1")
}

#[cfg(test)]
#[test]
fn the_trainer_switch_ignores_surrounding_whitespace() {
    use std::ffi::OsStr;
    // cmd keeps the space in `set DARNER_TRAINER=1 && darner ...`.
    for on in ["1", "1 ", " 1", "1\r\n"] {
        assert!(trainer_said(Some(OsStr::new(on))), "{on:?} turns it on");
    }
    for off in ["0", "", " ", "10", "on"] {
        assert!(
            !trainer_said(Some(OsStr::new(off))),
            "{off:?} leaves it off"
        );
    }
    assert!(!trainer_said(None));
}
