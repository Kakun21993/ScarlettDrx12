//! Indirect executions run where the title's record is, in its host copy,
//! with no clamp pass (`DARNER_INDIRECT_DIRECT`, off by default). Ported
//! from the port source's crates/*-gpu/src/indirect.rs (its `bounded` and `OVER`).
//!
//! With the switch every indirect draw, mesh dispatch and dispatch is
//! recorded as one `ExecuteIndirect` that reads the title's argument (and
//! count) buffer's host copy: no compute pass of ours, no scratch buffer,
//! no state change, and no binding of our pipeline that the title's has to
//! be bound again after. By the title's ordering a record holds what its
//! writer put there when it is executed (its barrier before the execution,
//! which a barrier on a buffer turns into a wait for every shader write,
//! `crate::list`); the port source measured that a clamp pass per such record changed
//! the counts of none.
//!
//! Kept clamped (the batches, windows and single clamps as before): the
//! dispatches of the programs in [`OVER`], whose writer's arithmetic lets a
//! record ask for more than 65,535 groups in x at a render size the title
//! is given (the clamp runs those up to 2^20 on AMD and NVIDIA cards,
//! `crate::indirect`'s `widest`, and cuts them to 65,535 on others), and
//! records or counts that are not 4-byte aligned (the host refuses those).
//! The hashes are the first 16 hex digits of the container's BLAKE3, which
//! `crate::pipeline`'s `Shader::hash` makes as the port source does.
//!
//! Modes:
//! - `1`: as the port source: no wait of ours.
//! - `2`: as 1, and before each direct execution the wait the clamp had
//!   (unordered access barriers on the argument and count copies) when
//!   something was written since the last full wait
//!   (`crate::draw::State::wait_needed`): for a title that orders a record's
//!   writer before its execution some way Darner does not turn into a wait.
//! - `3`: as 1, but mesh dispatches are still clamped (the clamp runs a mesh
//!   record as `x, 1, 1` and empties one of more than 65,535 groups; direct,
//!   the host reads the record's y and z words as the title left them).
//!
//! shortcut: nothing bounds a direct record. A record its writer did not
//! fill (a pass of the title's that is dropped or translated wrongly) is run
//! as it is: a draw of billions of vertices, or a dispatch past the host's
//! limits, can run until the display driver is reset. The clamp's list
//! budget does not apply to direct records.

/// How indirect executions are run ([`crate::indirect::direct`]): 0 clamped
/// (the switch off), 1 direct, 2 direct after the clamp's wait, 3 direct but
/// mesh dispatches clamped.
pub(crate) fn mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = parse(std::env::var("DARNER_INDIRECT_DIRECT").ok().as_deref());
        if mode != 0 {
            tracing::info!(
                mode,
                "indirect executions read their records where the title wrote them, with no clamp pass \
                 (DARNER_INDIRECT_DIRECT); {} programs' dispatches stay clamped",
                OVER.len()
            );
        }
        mode
    })
}

/// Set once a dispatch of a compute program the host refused was dropped ([`guard`]).
static GUARDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A dispatch of a compute program the host refused (`shaders`, as named) was dropped:
/// what it would have written (indirect arguments and counts among them) holds another
/// frame's values or whatever the memory held, and the title's later indirect executions
/// read it as made. From now on no execution is direct: every record is clamped before the
/// GPU reads it (`crate::draw` takes [`mode`] as 0), so a record nothing wrote cannot run the
/// card until the display driver resets. With the switch off (the default) every record is
/// clamped already. Ported from CNF-Larp 2026-12-06e (`indirect.rs`, `guard`).
pub(crate) fn guard(shaders: &str) {
    if !GUARDED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::error!(
            shaders,
            direct = mode(),
            "indirect execution: a dispatch of a program the host refused was dropped; every indirect \
             execution's records are clamped from now on (DARNER_INDIRECT_DIRECT no longer applies)"
        );
    }
}

/// Whether [`guard`] has been called.
pub(crate) fn guarded() -> bool {
    GUARDED.load(std::sync::atomic::Ordering::Relaxed)
}

/// [`mode`] from the switch's value.
fn parse(value: Option<&str>) -> u8 {
    match value.map(str::trim) {
        Some("1") => 1,
        Some("2") => 2,
        Some("3") => 3,
        _ => 0,
    }
}

/// The programs whose indirect dispatches stay clamped: by their writer's
/// arithmetic the record can ask for more than 65,535 groups in x at a
/// render size the title is given (the port source's `OVER`, the names its census gave).
/// By hash, in order.
const OVER: &[&str] = &[
    "0ea6fac38d096770", // DenoiseShadowMaskLDSPacked: by content
    "1f1fbd86759b3da2", // ProjDecalReduceClassification_Scalarized: 129,600 at 2160p
    "2dc364df5d3278b8", // FinalGather_0_1_1_0: 115,200 at 1440p
    "34992f2b65a789a5", // TemporalResolve1_Alpha: 129,600 at 2160p
    "559d9f0184e15fe3", // TraceShadowRays_Checkerboard: by content
    "71883e40620a567a", // TemporalResolve2_Opaque_FrameStatistics: 129,600 at 2160p
    "940c2635dc1312f4", // FinalGather_1_1_1_0: 115,200 at 1440p
    "b96880482a17f632", // ProjDecalReduceClassification_Vectorized
    "c4183d3cbee28e8e", // ProjDecalResolve_Vectorized
    "cad2edef5ecea3ba", // Transmission: 129,600 at 2160p
    "e4a9f58e3acfcf7b", // ProjDecalResolve_Scalarized
];

/// PC numbering of indirect argument kinds.
const DISPATCH: u32 = 2;
const MESH: u32 = 10;

/// Whether an execution of `kind` (PC numbering) by the program `hash` (a
/// dispatch's compute program) reads its record where it is, in `mode`,
/// with the record at `offset` and the count at `count_offset` of their
/// copies.
pub(crate) fn runs_direct(mode: u8, kind: u32, hash: Option<&str>, offset: u64, count_offset: Option<u64>) -> bool {
    if mode == 0 || !offset.is_multiple_of(4) || count_offset.is_some_and(|at| !at.is_multiple_of(4)) {
        return false;
    }
    match kind {
        DISPATCH => hash.is_some_and(|h| OVER.binary_search(&h).is_err()),
        MESH => mode != 3,
        _ => true,
    }
}

/// Whether mode `mode` waits before a direct execution as the clamp did.
pub(crate) fn waits(mode: u8) -> bool {
    mode == 2
}

/// Records, in `list`, the wait the clamp recorded before it read a record
/// (`crate::indirect`'s `pre_clamp_barriers`): unordered access barriers on
/// the argument copy and the count copy.
#[cfg(windows)]
pub(crate) fn wait(
    list: &crate::host::HostList,
    args: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    count: Option<&windows::Win32::Graphics::Direct3D12::ID3D12Resource>,
) {
    use windows::core::Interface;
    let mut barriers = vec![super::uav_barrier_for(args)];
    if let Some(count) = count.filter(|c| c.as_raw() != args.as_raw()) {
        barriers.push(super::uav_barrier_for(count));
    }
    // SAFETY: an open list; live buffers, kept alive by the list (their
    // refresh), borrowed by the barriers, which release nothing.
    unsafe { crate::barstat::rb(&list.list, &barriers) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_over_list_is_sorted_hashes() {
        assert!(OVER.windows(2).all(|w| w[0] < w[1]));
        assert!(OVER.iter().all(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())));
    }

    #[test]
    fn the_switch_reads_its_modes() {
        assert_eq!(parse(None), 0);
        assert_eq!(parse(Some("0")), 0);
        assert_eq!(parse(Some("1")), 1);
        assert_eq!(parse(Some("2")), 2);
        assert_eq!(parse(Some("3")), 3);
        assert_eq!(parse(Some("yes")), 0);
    }

    #[test]
    fn off_clamps_everything() {
        for kind in [0, 1, DISPATCH, MESH] {
            assert!(!runs_direct(0, kind, Some("0123456789abcdef"), 0, None));
        }
    }

    #[test]
    fn over_programs_stay_clamped() {
        assert!(!runs_direct(1, DISPATCH, Some("2dc364df5d3278b8"), 0, None));
        assert!(!runs_direct(1, DISPATCH, Some("e4a9f58e3acfcf7b"), 0, None));
        assert!(runs_direct(1, DISPATCH, Some("3b471c122be79b3e"), 0, None));
        // A dispatch whose program is not known is clamped.
        assert!(!runs_direct(1, DISPATCH, None, 0, None));
        // The list names dispatch programs only.
        assert!(runs_direct(1, 0, Some("2dc364df5d3278b8"), 0, None));
    }

    #[test]
    fn draws_and_mesh_run_direct_by_mode() {
        for mode in [1, 2, 3] {
            assert!(runs_direct(mode, 0, None, 16, None));
            assert!(runs_direct(mode, 1, None, 16, Some(4)));
        }
        assert!(runs_direct(1, MESH, None, 32, None));
        assert!(runs_direct(2, MESH, None, 32, None));
        assert!(!runs_direct(3, MESH, None, 32, None));
    }

    #[test]
    fn unaligned_records_stay_clamped() {
        assert!(!runs_direct(1, 0, None, 2, None));
        assert!(!runs_direct(1, 0, None, 0, Some(6)));
    }

    #[test]
    fn only_mode_two_waits() {
        assert!(!waits(1) && waits(2) && !waits(3));
    }
}
