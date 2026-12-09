//! The output's size, apart from the sizes of the planes shown in it (the port source's
//! `reference/port-source/crates/*-gpu/src/output_mode.rs`, GPL-3.0-or-later).
//!
//! On Darner `Main` the swap chain takes the scene plane's size, and a second plane (the
//! interface, Series S) is drawn into it at that size. The title sizes its interface by
//! the display mode it is told (`dxgi::display_size`, 3840x2160 unless
//! `DARNER_DISPLAY_MODE` says otherwise), so an interface plane larger than the scene is
//! drawn down to the scene's size (the port source: "a 1080p scene can carry a 4K UI plane").
//!
//! `DARNER_OUTPUT_MODE=1` (off by default): the swap chain takes the output's size, and
//! the planes are drawn over all of it, each stretched as it has to be (the composer
//! samples them by fractions of the screen already). The output's size is the one the
//! title was given at launch: `DARNER_NATIVE_OUTPUT` when the runner set one (native
//! 1440p), else the display mode the title was told, so a menu, a movie or a plane that
//! comes and goes does not resize the swap chain. (the port source's fallback, the largest of the
//! planes when no output is known, is kept in [`resolve`]; with the display mode there
//! is always one.)
//!
//! While frame generation is asked for, the scene's size is kept as on `Main`: DLSS
//! Frame Generation and FSR 3 take the scene plane as their interface-free picture, and
//! a back buffer of another size than that picture was not tried.

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

type Size = (u32, u32);

/// Whether `DARNER_OUTPUT_MODE=1` asks for the output's size (read once).
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("DARNER_OUTPUT_MODE").is_some_and(|v| v == "1");
        if on {
            tracing::info!(output = ?selected(), "DARNER_OUTPUT_MODE: the swap chain takes the output's size, not the scene plane's");
        }
        on
    })
}

/// Set when the composer could not be made: the present's fallback shows the scene
/// alone by a copy, which cannot stretch it, so the scene's size is kept from then on
/// (and the fallback does not ask for the composer again).
static GIVEN_UP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The composer could not be made: the scene's size from now on.
pub(crate) fn give_up() {
    if on() && !GIVEN_UP.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::warn!("DARNER_OUTPUT_MODE: no composer, so the swap chain keeps the scene plane's size");
    }
}

/// The swap chain's size for a present whose scene plane is `scene` and whose
/// interface plane, if any, is `overlay`. With the switch off this returns `scene`
/// and reads nothing else: no plane description, no lock, no frame-generation query.
pub(crate) fn size(scene: Size, overlay: Option<&ID3D12Resource>) -> Size {
    if !on() || GIVEN_UP.load(std::sync::atomic::Ordering::Relaxed) {
        return scene;
    }
    // SAFETY: a live overlay resource.
    let overlay = overlay.map(|over| unsafe { over.GetDesc() }).map(|d| (d.Width as u32, d.Height));
    planes_seen(scene, overlay);
    if crate::streamline::framegen_asked() || crate::streamline::fsr::live_swap_chain() {
        return scene;
    }
    resolve(selected(), scene, overlay)
}

/// Logs the planes' sizes (the scene's, the interface's if there is one) each time
/// they change, with the switch on: which presents it changes anything for.
fn planes_seen(scene: Size, overlay: Option<Size>) {
    static LAST: std::sync::Mutex<Option<(Size, Option<Size>)>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if *last != Some((scene, overlay)) {
        *last = Some((scene, overlay));
        drop(last);
        tracing::info!(?scene, ?overlay, "DARNER_OUTPUT_MODE: the planes' sizes (scene, interface)");
    }
}

/// The output the title was given at launch, if known.
fn selected() -> Option<Size> {
    static SIZE: std::sync::OnceLock<Option<Size>> = std::sync::OnceLock::new();
    *SIZE.get_or_init(|| {
        parse(std::env::var("DARNER_NATIVE_OUTPUT").ok().as_deref())
            .or_else(|| Some(crate::dxgi::display_size()))
    })
}

/// `<width>x<height>` with both above 0.
fn parse(value: Option<&str>) -> Option<Size> {
    let (w, h) = value?.trim().split_once(['x', 'X'])?;
    let (w, h) = (w.trim().parse::<u32>().ok()?, h.trim().parse::<u32>().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

fn resolve(selected: Option<Size>, scene: Size, overlay: Option<Size>) -> Size {
    selected.unwrap_or_else(|| overlay.into_iter().fold(scene, |(w, h), (x, y)| (w.max(x), h.max(y))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menus_gameplay_and_interface_planes_do_not_resize_a_known_output() {
        let hd = (1920, 1080);
        let uhd = (3840, 2160);
        for output in [hd, (2560, 1440), uhd] {
            for (scene, overlay) in [(uhd, None), (hd, Some(uhd)), (hd, None)] {
                assert_eq!(resolve(Some(output), scene, overlay), output);
            }
        }
    }

    #[test]
    fn without_a_known_output_the_largest_plane_sizes_it() {
        assert_eq!(resolve(None, (1280, 720), None), (1280, 720));
        assert_eq!(resolve(None, (1920, 1080), Some((3840, 2160))), (3840, 2160));
        assert_eq!(resolve(None, (1920, 1200), Some((2560, 1080))), (2560, 1200));
    }

    #[test]
    fn an_output_is_read_from_its_text() {
        assert_eq!(parse(Some("3440x1440")), Some((3440, 1440)));
        assert_eq!(parse(Some(" 2560X1440 ")), Some((2560, 1440)));
        for bad in [None, Some(""), Some("1440"), Some("0x1440"), Some("x"), Some("wide")] {
            assert_eq!(parse(bad), None, "{bad:?}");
        }
    }
}
