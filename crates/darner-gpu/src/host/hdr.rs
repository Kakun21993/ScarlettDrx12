//! HDR presentation (`DARNER_HDR=1`): the display's luminance for the
//! title's `XDisplayTryEnableHdrMode`, and the swap chain's colour space
//! from the colour space of the scene plane the title presents.
//!
//! With HDR on, the title passes its interface as an SDR plane (colour space
//! 0) and the scene as an HDR10 plane (colour space 12); the queue shows the
//! scene under the interface, and the composer blends them in PQ.

use std::sync::atomic::Ordering;

use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

use super::host;

/// Whether HDR presentation is opted in (`DARNER_HDR=1`).
pub(crate) fn hdr_enabled() -> bool {
    crate::asked_for!("DARNER_HDR")
}

/// The swap chain shows an HDR colour space (PQ or scRGB).
static HDR_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn hdr_active() -> bool {
    HDR_ACTIVE.load(Ordering::Relaxed)
}

/// The colour space of the title's last PresentX plane (`u32::MAX`: none
/// given). Frame generation's own presents show the same.
static PLANE_COLOR_SPACE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);

pub(crate) fn set_plane_color_space(color_space: Option<u32>) {
    PLANE_COLOR_SPACE.store(color_space.unwrap_or(u32::MAX), Ordering::Relaxed);
}

/// How bright SDR content (the game's interface, our F1/F3 text) is shown
/// on an HDR output, in nits (`DARNER_HDR_PAPER_WHITE`, 80 to 500, default 150).
pub(crate) fn paper_white() -> f32 {
    static NITS: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *NITS.get_or_init(|| {
        std::env::var("DARNER_HDR_PAPER_WHITE")
            .ok()
            .and_then(|s| s.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite())
            .unwrap_or(150.0)
            .clamp(80.0, 500.0)
    })
}

/// SMPTE ST 2084's constants, written as the standard writes them.
const PQ_M1: f64 = 2610.0 / 16384.0;
const PQ_M2: f64 = 2523.0 / 4096.0 * 128.0;
const PQ_C1: f64 = 3424.0 / 4096.0;
const PQ_C2: f64 = 2413.0 / 4096.0 * 32.0;
const PQ_C3: f64 = 2392.0 / 4096.0 * 32.0;

/// Linear BT.709 to linear BT.2020, rows applied to a column (r, g, b); the
/// compose shader carries the same seven digits.
pub(crate) const P709_TO_P2020: [[f64; 3]; 3] = [
    [0.6274039, 0.3292830, 0.0433131],
    [0.0690973, 0.9195404, 0.0113623],
    [0.0163914, 0.0880133, 0.8955953],
];

/// SMPTE ST 2084 inverse EOTF: nits (0 to 10000) to the 0 to 1 PQ signal.
pub(crate) fn pq_encode(nits: f64) -> f64 {
    let y = if nits.is_finite() { nits.clamp(0.0, 10000.0) / 10000.0 } else { 0.0 };
    let p = y.powf(PQ_M1);
    ((PQ_C1 + PQ_C2 * p) / (1.0 + PQ_C3 * p)).powf(PQ_M2)
}

/// An SDR colour (8-bit, gamma 2.2, BT.709) as an R10G10B10A2 word on an
/// HDR10 output: BT.2020 in PQ, its white at `white` nits.
pub(crate) fn pq_word([r, g, b]: [u8; 3], white: f32) -> u32 {
    let lin = [r, g, b].map(|c| (f64::from(c) / 255.0).powf(2.2));
    let code = |row: &[f64; 3]| {
        let l = row[0] * lin[0] + row[1] * lin[1] + row[2] * lin[2];
        (pq_encode(l * f64::from(white)) * 1023.0).round() as u32
    };
    let [cr, cg, cb] = P709_TO_P2020.each_ref().map(code);
    cr | cg << 10 | cb << 20 | 3 << 30
}

/// Host display HDR luminance `[min, max, max_full_frame]` in nits when
/// `DARNER_HDR=1` and the display is in HDR (`IDXGIOutput6::GetDesc1`), with
/// fallbacks and an optional `DARNER_HDR_MAX_NITS` override.
pub fn hdr_display_info() -> Option<[f32; 3]> {
    static INFO: std::sync::OnceLock<Option<[f32; 3]>> = std::sync::OnceLock::new();
    *INFO.get_or_init(|| {
        if !hdr_enabled() {
            return None;
        }
        let Some(d) = output_desc() else {
            tracing::warn!("HDR: the display could not be asked about HDR; the game renders SDR");
            return None;
        };
        tracing::info!(
            color_space = d.ColorSpace.0,
            min_nits = d.MinLuminance,
            max_nits = d.MaxLuminance,
            max_full_nits = d.MaxFullFrameLuminance,
            "HDR display output queried via DXGI"
        );
        if d.ColorSpace != DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
            tracing::warn!(
                color_space = d.ColorSpace.0,
                "HDR: the display is not in HDR (turn on HDR in Windows for it); the game renders SDR"
            );
            return None;
        }
        let override_max = std::env::var("DARNER_HDR_MAX_NITS")
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .map(|n| n.clamp(200.0, 10_000.0));
        let min = if d.MinLuminance > 0.0 && d.MinLuminance.is_finite() { d.MinLuminance } else { 0.001 };
        let mut max = if d.MaxLuminance > 100.0 && d.MaxLuminance.is_finite() { d.MaxLuminance } else { 1000.0 };
        let mut max_full = if d.MaxFullFrameLuminance > 100.0 && d.MaxFullFrameLuminance.is_finite() {
            d.MaxFullFrameLuminance
        } else {
            max
        };
        if let Some(n) = override_max {
            max = n;
            max_full = max_full.min(n);
        }
        Some([min, max, max_full])
    })
}

/// The first output's DXGI description: of the card we run on, or before
/// there is one, of the first card. A card with no display of its own (the
/// monitor on the CPU's graphics while the card draws, or a laptop's hybrid
/// graphics) left HDR off with "could not be asked" (#129, an RTX 3070 Ti
/// beside a Ryzen 7950X's graphics): the displays of every card are asked
/// then, one in HDR first ([`pick_output`]).
fn output_desc() -> Option<DXGI_OUTPUT_DESC1> {
    // SAFETY: DXGI calls on interfaces we own.
    unsafe {
        let own = host().and_then(|h| h.adapter.as_ref()).map(|adapter| adapter.EnumOutputs(0));
        if let Some(Ok(output)) = &own
            && let Some(d) = desc1(output)
        {
            return Some(d);
        }
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut all = Vec::new();
        for a in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(a) else { break };
            for o in 0.. {
                let Ok(output) = adapter.EnumOutputs(o) else { break };
                all.extend(desc1(&output));
            }
        }
        let picked = pick_output(&all, |d| d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)?;
        if own.is_some() {
            tracing::info!(displays = all.len(), "HDR: the card we draw on has no display of its own; asked the displays of every card");
        }
        Some(all[picked])
    }
}

/// `IDXGIOutput6::GetDesc1` of an output.
fn desc1(output: &IDXGIOutput) -> Option<DXGI_OUTPUT_DESC1> {
    // SAFETY: a live output.
    unsafe { output.cast::<IDXGIOutput6>().ok()?.GetDesc1().ok() }
}

/// Which of the displays to go by: the first in HDR, else the first.
fn pick_output<T>(all: &[T], hdr: impl Fn(&T) -> bool) -> Option<usize> {
    all.iter().position(hdr).or((!all.is_empty()).then_some(0))
}

/// What the display can do and does about HDR, for the F1 menu.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum DisplayHdr {
    /// Windows HDR is on for it; its peak in nits.
    On(u32),
    /// It can do HDR, but HDR is off in Windows.
    Off,
    /// It cannot do HDR.
    Unable,
    /// Windows did not say.
    Unknown,
}

/// What the first output's display can do and does about HDR: Windows'
/// advanced colour state of the display (`DisplayConfigGetDeviceInfo`, live,
/// where DXGI's colour space keeps what it was when it was first asked), and
/// its peak from DXGI. Asked again at most every 2 seconds, so a change in
/// Windows shows while the menu is open.
pub(crate) fn display_hdr() -> DisplayHdr {
    static LAST: std::sync::Mutex<Option<(std::time::Instant, DisplayHdr)>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, state)) = *last
        && at.elapsed() < std::time::Duration::from_secs(2)
    {
        return state;
    }
    let state = ask_display_hdr();
    *last = Some((std::time::Instant::now(), state));
    state
}

fn ask_display_hdr() -> DisplayHdr {
    use windows::Win32::Devices::Display::*;
    let Some(desc) = output_desc() else { return DisplayHdr::Unknown };
    let name = |n: &[u16]| n[..n.iter().position(|&c| c == 0).unwrap_or(n.len())].to_vec();
    let wanted = name(&desc.DeviceName);
    let (mut paths, mut modes) = (0u32, 0u32);
    // SAFETY: counts into our own integers.
    if unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut paths, &mut modes) }.is_err() {
        return DisplayHdr::Unknown;
    }
    let mut path = vec![DISPLAYCONFIG_PATH_INFO::default(); paths as usize];
    let mut mode = vec![DISPLAYCONFIG_MODE_INFO::default(); modes as usize];
    // SAFETY: arrays of the sizes asked for, and their lengths.
    if unsafe { QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut paths, path.as_mut_ptr(), &mut modes, mode.as_mut_ptr(), None) }.is_err() {
        return DisplayHdr::Unknown;
    }
    for p in &path[..paths as usize] {
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        source.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        source.header.adapterId = p.sourceInfo.adapterId;
        source.header.id = p.sourceInfo.id;
        // SAFETY: a request of its own size.
        if unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } != 0 || name(&source.viewGdiDeviceName) != wanted {
            continue;
        }
        let mut colour = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO::default();
        colour.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO;
        colour.header.size = size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32;
        colour.header.adapterId = p.targetInfo.adapterId;
        colour.header.id = p.targetInfo.id;
        // SAFETY: as above.
        if unsafe { DisplayConfigGetDeviceInfo(&mut colour.header) } != 0 {
            return DisplayHdr::Unknown;
        }
        // SAFETY: the union's only member.
        let bits = unsafe { colour.Anonymous.Anonymous._bitfield };
        // bit 0: advanced colour supported; 1: enabled; 2: wide colour
        // enforced (Windows' colour management on an SDR display, not HDR).
        let (supported, enabled, wide_only) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0);
        return match (supported, enabled && !wide_only) {
            (_, true) => DisplayHdr::On(desc.MaxLuminance.max(0.0).round() as u32),
            (true, false) => DisplayHdr::Off,
            (false, false) => DisplayHdr::Unable,
        };
    }
    DisplayHdr::Unknown
}

/// The colour space for a swap chain of `format` showing a plane in
/// `plane_color_space`: HDR10 (PQ, BT.2020) or scRGB only with `DARNER_HDR=1`
/// on a display in HDR.
fn target_color_space(format: DXGI_FORMAT, plane_color_space: Option<u32>) -> DXGI_COLOR_SPACE_TYPE {
    if hdr_display_info().is_none() {
        return DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
    }
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
    let key = ((format.0 as u64) << 32) | u64::from(plane_color_space.unwrap_or(u32::MAX));
    if LAST.swap(key, Ordering::Relaxed) != key {
        tracing::info!(format = format.0, plane_color_space = ?plane_color_space, "HDR present color space observation");
    }
    if plane_color_space == Some(DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020.0 as u32)
        || (format == DXGI_FORMAT_R10G10B10A2_UNORM && plane_color_space != Some(0))
    {
        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
    } else if plane_color_space == Some(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709.0 as u32)
        || (format == DXGI_FORMAT_R16G16B16A16_FLOAT && plane_color_space != Some(0))
    {
        DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709
    } else {
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
    }
}

/// Drops the HDR state of a swap chain whose format changed.
pub(super) fn reset(color_space: &mut DXGI_COLOR_SPACE_TYPE) {
    *color_space = new_swap_chain();
}

/// The colour space a new swap chain is in (SDR), and no HDR shown until one
/// is set on it.
pub(super) fn new_swap_chain() -> DXGI_COLOR_SPACE_TYPE {
    HDR_ACTIVE.store(false, Ordering::Relaxed);
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
}

/// Sets the colour space of `swap_chain` (of `format`, now in `color_space`)
/// for the scene plane last presented, when it differs.
pub(super) fn show_color_space(swap_chain: &IDXGISwapChain3, color_space: &mut DXGI_COLOR_SPACE_TYPE, format: DXGI_FORMAT, frame: u64) {
    let plane_color_space = Some(PLANE_COLOR_SPACE.load(Ordering::Relaxed)).filter(|&c| c != u32::MAX);
    let want = target_color_space(format, plane_color_space);
    if *color_space == want {
        return;
    }
    // SAFETY: our live swap chain.
    let support = unsafe { swap_chain.CheckColorSpaceSupport(want) }.unwrap_or(0);
    // SAFETY: as above.
    match unsafe { swap_chain.SetColorSpace1(want) } {
        Ok(()) => {
            HDR_ACTIVE.store(
                want == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 || want == DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
                Ordering::Relaxed,
            );
            tracing::info!(color_space = want.0, format = format.0, support, frame, "swap chain color space set");
        }
        Err(e) => {
            static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    error = %e,
                    color_space = want.0,
                    format = format.0,
                    support,
                    frame,
                    "swap chain color space not set (asked again each present, said once)"
                );
            }
            return;
        }
    }
    *color_space = want;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pq_ends_and_order() {
        assert!(pq_encode(0.0) < 1e-5);
        assert!((pq_encode(10000.0) - 1.0).abs() < 1e-9);
        let mut last = -1.0;
        for n in [0.0, 0.1, 1.0, 80.0, 203.0, 1000.0, 4000.0, 10000.0] {
            let v = pq_encode(n);
            assert!(v > last);
            last = v;
        }
        assert_eq!(pq_encode(f64::NAN), pq_encode(0.0));
        assert_eq!(pq_encode(20000.0), pq_encode(10000.0));
    }

    /// SMPTE ST 2084, table values: nits and the 10-bit full range code.
    #[test]
    fn pq_matches_st_2084() {
        for (nits, code) in [(80.0, 497), (100.0, 520), (203.0, 594), (400.0, 668), (1000.0, 769), (10000.0, 1023)] {
            assert_eq!((pq_encode(nits) * 1023.0).round() as u32, code, "{nits} nits");
        }
        assert!((pq_encode(100.0) - 0.508078).abs() < 2e-6);
        assert!((pq_encode(1000.0) - 0.751827).abs() < 2e-6);
    }

    #[test]
    fn text_white_is_paper_white_and_black_is_black() {
        let white = pq_word([255, 255, 255], 203.0);
        assert_eq!(white >> 30, 3);
        for channel in [white & 1023, (white >> 10) & 1023, (white >> 20) & 1023] {
            assert_eq!(channel, 594);
        }
        assert_eq!(pq_word([0, 0, 0], 203.0), 3 << 30);
    }

    /// CIE xy of the primaries (red, green, blue) as BT.709 and BT.2020 give
    /// them, and of D65.
    const XY_709: [[f64; 2]; 3] = [[0.64, 0.33], [0.30, 0.60], [0.15, 0.06]];
    const XY_2020: [[f64; 2]; 3] = [[0.708, 0.292], [0.170, 0.797], [0.131, 0.046]];
    const XY_D65: [f64; 2] = [0.3127, 0.3290];

    type M3 = [[f64; 3]; 3];

    fn mul(a: &M3, b: &M3) -> M3 {
        std::array::from_fn(|r| std::array::from_fn(|c| (0..3).map(|k| a[r][k] * b[k][c]).sum()))
    }

    fn inverse(m: &M3) -> M3 {
        let [[a, b, c], [d, e, f], [g, h, i]] = *m;
        let det = a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g);
        [
            [(e * i - f * h) / det, (c * h - b * i) / det, (b * f - c * e) / det],
            [(f * g - d * i) / det, (a * i - c * g) / det, (c * d - a * f) / det],
            [(d * h - e * g) / det, (b * g - a * h) / det, (a * e - b * d) / det],
        ]
    }

    /// Linear RGB of the given primaries to CIE XYZ, white at D65 with Y = 1.
    fn to_xyz(primaries: &[[f64; 2]; 3]) -> M3 {
        let xyz = |[x, y]: [f64; 2]| [x / y, 1.0, (1.0 - x - y) / y];
        let columns = primaries.map(xyz);
        let unscaled: M3 = std::array::from_fn(|r| std::array::from_fn(|c| columns[c][r]));
        let white = xyz(XY_D65);
        let inv = inverse(&unscaled);
        let scale: [f64; 3] = std::array::from_fn(|r| (0..3).map(|c| inv[r][c] * white[c]).sum());
        std::array::from_fn(|r| std::array::from_fn(|c| unscaled[r][c] * scale[c]))
    }

    #[test]
    fn the_gamut_matrix_follows_from_the_primaries() {
        let up = mul(&inverse(&to_xyz(&XY_2020)), &to_xyz(&XY_709));
        for r in 0..3 {
            for c in 0..3 {
                assert!((up[r][c] - P709_TO_P2020[r][c]).abs() < 5e-7, "[{r}][{c}]");
            }
            assert!((P709_TO_P2020[r].iter().sum::<f64>() - 1.0).abs() < 1e-6, "white stays white");
        }
    }

    /// The composer's PQ exposure step (decode, scale, encode, clamp) in f64: an EV offset
    /// scales nits by 2^EV, and the round trip with no offset gives the signal back.
    #[test]
    fn pq_exposure_round_trip() {
        let decode = |n: f64| {
            let p = n.powf(1.0 / PQ_M2);
            ((p - PQ_C1).max(0.0) / (PQ_C2 - PQ_C3 * p)).powf(1.0 / PQ_M1) * 10000.0
        };
        for nits in [0.5, 10.0, 100.0, 203.0, 1000.0] {
            let signal = pq_encode(nits);
            assert!((decode(signal) - nits).abs() / nits < 1e-6, "{nits}");
            for ev in [-1.0f32, -0.5, 0.0, 0.5, 1.0] {
                let scaled = pq_encode(decode(signal) * f64::from(crate::compose::exposure_scale(ev)));
                assert!((scaled - pq_encode(nits * 2f64.powf(f64::from(ev)))).abs() < 1e-5, "{nits} {ev}");
                assert_eq!(ev > 0.0, scaled > signal + 1e-9, "{nits} {ev}");
            }
        }
        // Scaled past the top of the range it clamps to the PQ maximum.
        assert!((pq_encode(10000.0 * 2.0) - 1.0).abs() < 1e-9);
    }

    /// The shaders carry the matrix's seven digits and the curve's constants.
    #[test]
    fn the_shaders_carry_the_same_numbers() {
        let rows = P709_TO_P2020.map(|row| row.map(|v| format!("{v:.7}")).join(", "));
        for (name, source) in [("compose", crate::compose::SOURCE), ("overlay", super::super::overlay::SOURCE)] {
            for row in &rows {
                assert!(source.contains(row.as_str()), "{name} lost the matrix row {row}");
            }
            for (constant, value) in [("PQ_M1", PQ_M1), ("PQ_M2", PQ_M2), ("PQ_C1", PQ_C1), ("PQ_C2", PQ_C2), ("PQ_C3", PQ_C3)] {
                assert!(source.contains(&format!("{constant} = {value}")), "{name} lost {constant} = {value}");
            }
        }
    }
}

#[cfg(test)]
mod output_pick_tests {
    use super::pick_output;

    #[test]
    fn a_display_in_hdr_is_picked_before_the_first() {
        assert_eq!(pick_output(&[false, true, true], |&h| h), Some(1));
        assert_eq!(pick_output(&[false, false], |&h| h), Some(0));
        assert_eq!(pick_output::<bool>(&[], |&h| h), None);
    }
}
