//! (the port source, `DARNER_PORTED_SHADERS=1`) the port source's ray-tracing replacement shaders, made at run time
//! from the title's own programs.
//!
//! The port source replaces 64 of the title's ray-tracing compute programs by hand. What every one of
//! them changes is the same thing: each inlined walk of the console's ray-tracing structure
//! (the `image_bvh64_intersect_ray` loop of Template A, the wave-shared `image_bvh_intersect_ray`
//! pair of Template B) becomes a host DXR 1.1 ray query; a non-opaque candidate body runs per
//! candidate; the committed hit's loads by address become the query's committed getters; and
//! the title memory read by address only for the walk is no longer read. That is what Darner's
//! own lift does (`lower::rayquery`, `DARNER_HW_RT=1`) for any program whose walk it can prove.
//! With this switch the lift is on for the programs the port source replaces ([`RT`]), without
//! `DARNER_HW_RT`; every other program, and a walk the lift cannot prove (its reason in the
//! `DARNER_HW_RT_WHY=1` log), is translated as before.
//!
//! Not lifted, with a reason logged (`PORTED-RT`):
//! - with `DARNER_HW_RT=1`: every program is lifted already, nothing to add;
//! - with `DARNER_BVH_BUILDER=1` (the title's own structure builder runs, its walks read real
//!   structures; a host query would see only the host's structures);
//! - when the host said it has no inline ray queries ([`set_host_ray_queries`]).
//!
//! A query whose structure comes from a view of the descriptor heap (and not from a buffer
//! address in a root table, bound at `t230..t241` by `tlas_srvs`) is lifted only once the host
//! says it makes such views host structures under this switch ([`set_host_structure_views`]):
//! until then the walk stays (`lower::rayquery` refuses it), as a view that is no structure
//! must never reach a query.
//!
//! Only hashes are kept here: no title bytes.

use std::cell::Cell;
use std::sync::atomic::{AtomicU8, Ordering};

use crate::dxbc::Container;

use super::by_hash;

/// The title programs the port source replaces with host ray queries (its `replace/<hash>.compute.hlsl`
/// files that trace, the five `trace_shadow_rays.hlsli` programs among them).
pub(super) const RT: &[u64] = &[
    0x002e_93a6_cc2a_a355, // CS_TraceShadowRays_Half
    0x0273_7aba_304c_298a, // ComputeClosestDepth
    0x07c9_3bfb_77fe_cebb, // CS_TraceShadowRays_Full
    0x0873_f80d_d84a_3c5c, // (sites table)
    0x08e5_0a38_1bf0_a55d, // RaytraceVBuffer_RayBinning_ShaderBinning_Shared
    0x0e64_f14f_ae06_0d04, // CS_TraceShadowRays_Quarter
    0x0f93_82de_7390_1605, // ScreenProbes_TraceRays_BVH_Shared_ShaderBinning
    0x0fa0_a1fc_b90a_8d21, // RaytraceVBuffer_ShaderBinning
    0x1250_dc06_56b3_c091, // RTShadowTrace32TemporalHQ_Tiled
    0x1782_9ac7_1aab_4e8d, // CS_RTDistantShadowTraceTemporalUpsample4X32_Tiled
    0x2219_25bf_9ed4_e06e, // RTShadowTrace32TemporalHQ_OneOver8RPP_TiledFarOnly
    0x22f3_f0f7_4693_bff9, // RTShadowTrace32TemporalHQ_OneOver4RPP_TiledFarOnly
    0x306e_8053_bb5c_7b83, // ScreenProbes_TraceRays_RayBinning_BVH_Shared_ShaderBinning_WithFar
    0x32ed_072b_9f84_5048, // LaserLightShadowRaytracing
    0x3592_426e_3e91_42d8, // Primary_GatherVBuffer_WithFar
    0x36f0_4a4e_d0ad_1d9b, // GatherAlphaVBuffer_WithFar
    0x381e_f164_94cc_782d, // RaytraceVBuffer_ShaderBinning_WithFar
    0x3adb_6fc8_6da1_1a5b, // ScreenProbes_TraceRays_RayBinning_BVH_Shared_ShaderBinning
    0x3d12_1c93_c7f9_a057, // GatherAlphaVBuffer
    0x41d9_4341_5588_0e8a, // RaytraceVBuffer_RayBinning_ShaderBinning_Mixed
    0x43ce_3255_529b_200a, // RTShadowTrace32TemporalHQ
    0x47c4_6db3_87f3_0d7e, // DeferredGather_Shared_Wave32
    0x4e81_6e1e_f600_ddcf, // TraceShadowRays_Fullres
    0x51ad_a146_938b_49a2, // RaytraceShadows_Shared
    0x534b_3645_dd34_4ab2, // RTShadowTrace32HQ_TiledFarOnly
    0x559d_9f01_84e1_5fe3, // CS_TraceShadowRays_Checkerboard
    0x5f13_c955_0dc4_ab39, // IrradianceCache_ShadowTrace
    0x645f_9200_02a6_a43f, // DeferredGather_Mixed_Wave32
    0x693d_1d78_7d4a_22eb, // RTShadowTrace32TemporalHQ_OneOver4RPP_Tiled
    0x6d7f_e774_5ab9_c6d8, // RaytraceVBuffer_RayBinning_ShaderBinning_Mixed_WithFar
    0x7ec1_22fc_9eed_f367, // RTShadowTrace32TemporalHQ_OneOver8RPP_Tiled
    0x8137_8347_8ebb_80e6, // RTShadowTrace32TemporalHQ_TiledFarOnly
    0x8816_46f6_29ed_5b13, // RTShadowTrace32HQFarOnly
    0x8e5d_070d_8d47_93ea, // RaytraceVBuffer_RayBinning_ShaderBinning_Shared_WithFar
    0x96cc_b14e_f981_fd85, // CS_TraceShadowRays_Eighth
    0x9701_445d_b7a7_e2f9, // RTShadowTrace32TemporalHQ_OneOver4RPPFarOnly
    0x9ac4_b1d1_24bf_5473, // ScreenProbes_TraceRays_RayBinning_BVH_Mixed_ShaderBinning
    0x9ad3_5778_22ed_8af2, // RTShadowTrace32TemporalHQ_OneOver4RPP
    0xa1b2_0bc4_7e3c_9597, // CS_RTDistantShadowTrace32_Tiled
    0xa41f_0b55_3a07_e79d, // RTShadowTrace32TemporalHQ_OneOver2RPP_TiledFarOnly
    0xa74a_0746_279f_960d, // IrradianceCache_GatherVBuffer
    0xa96b_b7e1_9625_fc8d, // RTShadowTrace32TemporalHQ_OneOver2RPPFarOnly
    0xaeb9_3e08_8825_0bd3, // Primary_GatherVBuffer
    0xafee_a48b_bb99_13ad, // CS_RTDistantShadowTraceLeakPlugTemporalUpsample4X32_Tiled
    0xb0f7_1128_0e29_8008, // RTDistantLODLightShadow
    0xb1e1_f8b5_8b12_a8bb, // RTShadowTrace32TemporalHQFarOnly
    0xb58e_b3ca_6ee4_6427, // IrradianceCache_GatherVBuffer_WithFar
    0xbe1e_7049_f0bd_75d0, // DeferredGather_Shared
    0xbe59_cd59_3738_e557, // PPR_Raytrace
    0xc2d3_fdef_fa83_9418, // RTShadowTrace32TemporalHQ_OneOver2RPP
    0xc446_97c4_f620_d86e, // DeferredGather_Mixed
    0xca91_c139_2fd0_98a4, // ScreenProbes_TraceRays_BVH_Shared_ShaderBinning_WithFar
    0xcaf9_6a32_2914_5fa6, // CollisionRaytraced
    0xd50c_03da_6d93_5d87, // RTShadowTrace32TemporalHQ_OneOver8RPP
    0xd5f6_125b_5272_3fc9, // ScreenProbes_TraceRays_BVH_Mixed_ShaderBinning_WithFar
    0xdbdb_f362_9872_7135, // TraceShadowRays_FullAdaptive
    0xe8c9_6235_8d86_2e3f, // CS_RTDistantShadowTraceLeakPlug32_Tiled
    0xe9c3_9e7e_fe3c_508d, // RTShadowTrace32HQ
    0xf22a_76fc_b967_ee59, // ScreenProbes_TraceRays_RayBinning_BVH_Mixed_ShaderBinning_WithFar
    0xf607_780a_a8e5_02d0, // IrradianceCache_ShadowTrace_WithFar
    0xf656_e96a_62bb_116b, // RTShadowTrace32TemporalHQ_OneOver8RPPFarOnly
    0xf76a_be01_1ea6_78b3, // ScreenProbes_TraceRays_BVH_Mixed_ShaderBinning
    0xfb51_5ca9_5d69_4c18, // RTShadowTrace32HQ_Tiled
    0xffd9_788b_a9fe_c033, // RTShadowTrace32TemporalHQ_OneOver2RPP_Tiled
];

/// Whether `hash` is one of [`RT`].
pub(super) fn listed(hash: u64) -> bool {
    RT.contains(&hash)
}

/// 0: not said (taken as yes), 1: yes, 2: no.
static HOST_RAY_QUERIES: AtomicU8 = AtomicU8::new(0);
/// 0/2: no, 1: yes.
static HOST_STRUCTURE_VIEWS: AtomicU8 = AtomicU8::new(0);

/// The host says whether its device runs inline ray queries (DXR tier 1.1). Said once at
/// device creation, before the first translation; not said, the lift is tried (a host without
/// them refuses the pipeline, and the program is dropped as any that does not compile).
pub fn set_host_ray_queries(on: bool) {
    HOST_RAY_QUERIES.store(if on { 1 } else { 2 }, Ordering::Relaxed);
}

/// The host says that, under `DARNER_PORTED_SHADERS=1` without `DARNER_HW_RT=1`, it makes a
/// console structure view of the descriptor heap (an SRV of dimension 11 whose dwords 4 and 5
/// hold the console structure's address) a host top-level structure's view (an empty one
/// until built), as `hwrt::tlas_for_descriptor` does under `DARNER_HW_RT=1`. Until it says so,
/// a walk whose structure comes from such a view is not lifted.
pub fn set_host_structure_views(on: bool) {
    HOST_STRUCTURE_VIEWS.store(u8::from(on), Ordering::Relaxed);
}

#[cfg(test)]
thread_local! {
    /// A test's choice for [`on`] (the switch), for its thread only.
    pub(crate) static TEST_ON: Cell<Option<bool>> = const { Cell::new(None) };
    /// A test's choice for [`heap_views`], for its thread only.
    pub(crate) static TEST_HEAP_VIEWS: Cell<Option<bool>> = const { Cell::new(None) };
}

fn on() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_ON.get() {
        return on;
    }
    super::ported_shaders()
}

thread_local! {
    /// Whether the program being translated on this thread is lifted by this rule ([`enter`]).
    static HERE: Cell<bool> = const { Cell::new(false) };
}

/// Restores what held before [`enter`] when dropped (here, and in the structure's EXEC
/// joins, [`crate::structure::set_exec_edge_joins`]).
pub(super) struct Entered(bool, bool);

impl Drop for Entered {
    fn drop(&mut self) {
        HERE.set(self.0);
        crate::structure::set_exec_edge_joins(self.1);
    }
}

fn entered(here: bool) -> Entered {
    Entered(HERE.replace(here), crate::structure::set_exec_edge_joins(here))
}
/// Why the rule does not lift a listed program on this host, if it does not.
fn refused() -> Option<&'static str> {
    if super::hw_rt() {
        return Some("DARNER_HW_RT=1 lifts every program already");
    }
    if std::env::var_os("DARNER_BVH_BUILDER").is_some_and(|v| v == "1") {
        return Some("DARNER_BVH_BUILDER=1: the title's builder runs, its walks read real structures");
    }
    if HOST_RAY_QUERIES.load(Ordering::Relaxed) == 2 {
        return Some("the host has no inline ray queries");
    }
    None
}

/// Marks the program in `c` as lifted by this rule (with the switch, for a program of [`RT`],
/// on a host that takes it) until the result is dropped. Without the switch nothing is
/// computed, and nothing changes.
pub(super) fn enter(c: &Container) -> Entered {
    let mut here = false;
    if on() {
        let hash = by_hash::hash(c);
        if listed(hash) {
            match refused() {
                None => here = true,
                Some(why) => note(hash, why),
            }
        }
    }
    entered(here)
}

/// For a test: the program being lowered on this thread lifted by this rule (as [`enter`]
/// marks a listed one), until the result is dropped.
#[cfg(test)]
pub(crate) fn test_here(on: bool) -> Entered {
    entered(on)
}

/// Whether the program being translated on this thread has its walks lifted by this rule
/// (`lower::rayquery::analyze` lifts with it as with `DARNER_HW_RT=1`).
pub(in crate::emit) fn lift_here() -> bool {
    HERE.get()
}

/// Whether a walk whose structure comes from a view of the descriptor heap may be lifted by
/// this rule ([`set_host_structure_views`]).
pub(in crate::emit) fn heap_views() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_HEAP_VIEWS.get() {
        return on;
    }
    HOST_STRUCTURE_VIEWS.load(Ordering::Relaxed) == 1
}

/// Logs once per program and reason.
pub(in crate::emit) fn note(hash: u64, why: &str) {
    static SAID: std::sync::Mutex<Vec<(u64, String)>> = std::sync::Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.len() < 4096 && !said.iter().any(|(h, w)| *h == hash && w == why) {
        said.push((hash, why.to_owned()));
        eprintln!("PORTED-RT {hash:016x}: {why}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_has_64_distinct_programs() {
        let mut v = RT.to_vec();
        v.sort_unstable();
        v.dedup();
        assert_eq!(v.len(), 64);
        assert_eq!(v.len(), RT.len());
    }

    #[test]
    fn without_the_switch_no_program_is_lifted() {
        let old = TEST_ON.replace(Some(false));
        let c = Container { digest: [0; 16], version: (0, 0), size: 0, parts: Vec::new(), raw: &[] };
        {
            let _e = enter(&c);
            assert!(!lift_here());
        }
        TEST_ON.set(old);
    }
}
