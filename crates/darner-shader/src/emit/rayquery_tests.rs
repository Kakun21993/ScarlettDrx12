//! Hardware ray tracing (`DARNER_HW_RT=1`, `lower/rayquery.rs`): the
//! lifting of the console's traversal loops to DXR 1.1 `RayQuery`.
//!
//! - A node test that is not a traversal loop (the synthetic program of
//!   `intersect_tests.rs`) is not lifted: the program keeps its software walk,
//!   unchanged, and says why.
//! - A `RayQuery` program as `rayquery.rs` emits it (handle in the entry, the
//!   structure at [`SLOT_TLAS_BASE`], `Proceed` loop, committed getters)
//!   passes `dxil.dll` and makes a compute pipeline on WARP with the root
//!   signature the host builds for it.
//! - Offline, by hand (`--ignored`): the title's ray-tracing programs of a
//!   local `known-shaders.bin` (`DARNER_KNOWN_SHADERS`, never in the
//!   repository), how many of their loops are lifted, and that every lifted
//!   one validates. It prints counts and the programs' short hashes only.
//!
//! Written for this tree; the lifting is ported from a contributor's fork.

use super::bitcode::{Attr, Bin, Cast, Term, pred};
use super::lower::rayquery;
use super::intersect_tests::{WHOLE, native, program};
use super::shader::{SLOT_HIT_ARRAYS, SLOT_HIT_POOL, SLOT_TLAS_BASE, Shader, rq_op};
use super::{HostShader, TEST_HW_RT, lower, validator};
use crate::native::HwStage;
use crate::{io, ir, resource, structure};

/// `TEST_HW_RT` set for the scope (and the host's 32-lane waves, as NVIDIA's).
struct HwRt(Option<bool>, Option<u32>);

impl HwRt {
    fn on(on: bool) -> Self {
        Self(TEST_HW_RT.replace(Some(on)), lower::TEST_HOST_WAVE.replace(Some(32)))
    }
}

impl Drop for HwRt {
    fn drop(&mut self) {
        TEST_HW_RT.set(self.0);
        lower::TEST_HOST_WAVE.set(self.1);
    }
}

fn lowered(words: &[u32]) -> (Vec<u8>, super::RayQueries) {
    let native = native(words);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resources");
    let io = io::raise(&p, &native).expect("io::raise");
    let l = lower::lower(&lower::Parts {
        native: &native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    })
    .expect("lowered");
    assert!(l.tlas_srvs.is_empty() || l.ray_queries.lifted() > 0);
    (l.dxil, l.ray_queries)
}

#[test]
fn a_node_test_outside_a_traversal_loop_keeps_the_software_walk_and_says_why() {
    let words = program(true, WHOLE);
    let (off, none) = {
        let _g = HwRt::on(false);
        lowered(&words)
    };
    assert_eq!(none, super::RayQueries::default(), "nothing is counted with the switch off");
    let (on, rq) = {
        let _g = HwRt::on(true);
        lowered(&words)
    };
    assert_eq!(rq.found, [1, 0], "the one bvh64 site is found");
    assert_eq!(rq.lifted, [0, 0], "and not lifted");
    assert!(rq.tlas_srvs.is_empty());
    assert_eq!(
        rq.loops,
        [super::WalkLoop { bvh32: false, refused: Some(super::WalkRefusal::LoopShape) }],
        "the loop is recorded with its reason"
    );
    assert_eq!(rq.refusals(), [(super::WalkRefusal::LoopShape, 1)]);
    let why = rq.why.expect("a reason");
    assert!(why.contains("not inside a natural loop"), "{why}");
    let missed = {
        let _g = HwRt::on(false);
        let _m = Miss::on();
        lowered(&words).0
    };
    assert_ne!(missed, off, "the miss form is not the walk");
    assert_eq!(on, missed, "the program falls back to the software walk's miss form");
}

/// `DARNER_HW_RT_LIFT=0` (#3706 diagnostic): with hardware ray tracing on,
/// no loop is lifted and the program is the software walk's forced-miss
/// form, both node-test forms.
#[test]
fn with_hw_rt_lift_0_the_program_is_the_fallback_miss_form() {
    for wide in [true, false] {
        let words = program(wide, WHOLE);
        let missed = {
            let _g = HwRt::on(false);
            let _m = Miss::on();
            lowered(&words).0
        };
        let (unlifted, rq) = {
            let _g = HwRt::on(true);
            let old = super::TEST_HW_RT_LIFT.replace(Some(false));
            let out = lowered(&words);
            super::TEST_HW_RT_LIFT.set(old);
            out
        };
        assert_eq!(rq.lifted, [0, 0], "wide={wide}: nothing lifted");
        assert!(rq.tlas_srvs.is_empty(), "wide={wide}: no structure bound");
        assert_eq!(unlifted, missed, "wide={wide}: the fallback-miss form");
    }
}

/// `TEST_MISS` set for the scope (as `DARNER_BVH_MISS=1`).
struct Miss(bool);

impl Miss {
    fn on() -> Self {
        Self(super::lower::intersect::TEST_MISS.replace(true))
    }
}

impl Drop for Miss {
    fn drop(&mut self) {
        super::lower::intersect::TEST_MISS.set(self.0);
    }
}

/// With `DARNER_HW_RT=1` the title's builder never runs, so the console
/// structures are never written: a loop left on the software walk misses
/// every node even with `DARNER_BVH_MISS=0` (here: `TEST_MISS` off, the
/// switch unset), or it would walk memory nobody filled (#3706: a device
/// removal after about 100 s). Both node-test forms.
#[test]
fn with_hardware_ray_tracing_the_fallback_misses_even_with_bvh_miss_0() {
    for wide in [true, false] {
        let words = program(wide, WHOLE);
        assert!(!super::lower::intersect::TEST_MISS.get());
        let walk = {
            let _g = HwRt::on(false);
            lowered(&words).0
        };
        let missed = {
            let _g = HwRt::on(false);
            let _m = Miss::on();
            lowered(&words).0
        };
        let _g = HwRt::on(true);
        assert!(super::bvh_miss(), "wide={wide}: hardware path, the fallback misses");
        let (fallback, rq) = lowered(&words);
        assert_eq!(rq.lifted, [0, 0], "wide={wide}: not lifted, so the fallback");
        assert_ne!(fallback, walk, "wide={wide}: not the walk");
        assert_eq!(fallback, missed, "wide={wide}: the miss form");
    }
}

#[test]
fn a_node_test_of_the_32_bit_form_alone_is_not_lifted_either() {
    let words = program(false, WHOLE);
    let _g = HwRt::on(true);
    let (_, rq) = lowered(&words);
    assert_eq!(rq.found, [0, 1]);
    assert_eq!(rq.lifted, [0, 0]);
    assert!(rq.why.is_some());
    assert_eq!(rq.loops, [super::WalkLoop { bvh32: true, refused: Some(super::WalkRefusal::Unpaired) }]);
}

/// Every refusal keeps its number (the shader cache stores it) and its code.
#[test]
fn walk_refusals_keep_their_numbers_and_codes() {
    use super::WalkRefusal as R;
    let mut codes = std::collections::HashSet::new();
    for (i, r) in R::ALL.into_iter().enumerate() {
        assert_eq!(r as u8, i as u8 + 1, "{r:?}");
        assert_eq!(R::from_u8(r as u8), Some(r));
        assert!(codes.insert(r.code()), "{} twice", r.code());
        assert!(!r.text().is_empty());
    }
    assert_eq!(R::from_u8(0), None);
    assert_eq!(R::from_u8(R::ALL.len() as u8 + 1), None);
    // The counts, the most frequent first.
    let l = |refused| super::WalkLoop { bvh32: false, refused };
    let rq = super::RayQueries {
        loops: vec![l(Some(R::LiveOut)), l(None), l(Some(R::Callback)), l(Some(R::LiveOut))],
        ..Default::default()
    };
    assert_eq!(rq.refusals(), [(R::LiveOut, 2), (R::Callback, 1)]);
}

/// A compute program as `emit_ray_query` builds one: the handle allocated in
/// the entry block, `TraceRayInline` on the structure at [`SLOT_TLAS_BASE`],
/// a `Proceed` loop committing non-opaque triangles, the committed getters,
/// stored to the root UAV `u0`.
fn ray_query_program() -> HostShader {
    ray_query_program_with(None)
}

/// [`ray_query_program`], with `cap` (`DARNER_HW_RT_CAP=1`): the loop counts
/// its steps from a pass counter that came in as `cap.0` (here a constant),
/// ends at `cap.1`, and stores the count and the overflow flag of the
/// title's test `65534 < x` beside the rest.
fn ray_query_program_with(cap: Option<(u32, u32)>) -> HostShader {
    let mut s = Shader::new(false);
    s.threads = Some([32, 1, 1]);
    let entry = s.entry;
    let tlas = s.root_tlas_handle(SLOT_TLAS_BASE);
    let uav = s.root_uav_handle(0);
    let rq = s.allocate_ray_query(entry, 0);
    let zero = s.m.i32(0);
    let mask = s.m.i32(0xFF);
    let f = |s: &mut Shader, x: f32| s.m.f32(x.to_bits());
    let (ox, oy, oz) = (f(&mut s, 0.25), f(&mut s, 0.25), f(&mut s, -2.0));
    let (dx, dy, dz) = (f(&mut s, 0.0), f(&mut s, 0.0), f(&mut s, 1.0));
    let (tmin, tmax) = (f(&mut s, 0.001), f(&mut s, 100.0));
    s.ray_query_trace_inline(entry, rq, tlas, zero, mask, [ox, oy, oz], tmin, [dx, dy, dz], tmax);
    let (head, body, commit, latch, done) =
        (s.m.new_block(), s.m.new_block(), s.m.new_block(), s.m.new_block(), s.m.new_block());
    s.m.terminate(entry, Term::Br(head));
    let steps = cap.map(|(init, limit)| {
        let init = s.m.i32(init);
        (init, rayquery::bounded_proceed(&mut s, head, done, Some((init, limit))))
    });
    let go = steps.map_or(head, |(_, st)| st.go);
    let more = s.ray_query_proceed(go, rq);
    s.m.terminate(go, Term::CondBr(more, body, done));
    let kind = s.ray_query_state_i32(body, rq, rq_op::CANDIDATE_TYPE);
    let triangle = s.m.cmp(body, pred::EQ, kind, zero);
    s.m.terminate(body, Term::CondBr(triangle, commit, latch));
    s.ray_query_commit_non_opaque(commit, rq);
    s.m.terminate(commit, Term::Br(latch));
    s.m.terminate(latch, Term::Br(head));
    // The count and flag where the program reads them after the loop.
    let (count, flag) = match steps {
        Some((init, st)) => {
            st.close(&mut s, entry, latch);
            let count = s.m.bin(done, Bin::Add, init, st.steps);
            let test = rayquery::PassTest { k: 65534, less: true, const_first: true };
            (count, rayquery::pass_flag(&mut s, done, count, test))
        }
        None => (zero, zero),
    };
    let i32t = s.t.i32;
    let void = s.t.void;
    let status = s.ray_query_state_i32(done, rq, rq_op::COMMITTED_STATUS);
    let t = s.ray_query_state_f32(done, rq, rq_op::COMMITTED_RAY_T);
    let t = s.m.cast(done, Cast::Bitcast, t, i32t);
    let u = s.ray_query_state_vec_f32(done, rq, rq_op::COMMITTED_TRIANGLE_BARYCENTRICS, 0);
    let u = s.m.cast(done, Cast::Bitcast, u, i32t);
    let front = s.ray_query_state_i1(done, rq, rq_op::COMMITTED_TRIANGLE_FRONT_FACE);
    let front = s.m.cast(done, Cast::ZExt, front, i32t);
    let instance = s.ray_query_state_i32(done, rq, rq_op::COMMITTED_INSTANCE_ID);
    let row = s.ray_query_state_matrix_f32(done, rq, rq_op::COMMITTED_OBJ_TO_WORLD_3X4, 0, 3);
    let row = s.m.cast(done, Cast::Bitcast, row, i32t);
    let undef = s.m.undef(i32t);
    let (mask4, align) = (s.m.i8(15), s.m.i32(4));
    let (at0, at16) = (s.m.i32(0), s.m.i32(16));
    s.op(done, "rawBufferStore.i32", Attr::NoUnwind, void, 140, &[uav, at0, undef, status, t, u, front, mask4, align]);
    s.op(done, "rawBufferStore.i32", Attr::NoUnwind, void, 140, &[uav, at16, undef, instance, row, count, flag, mask4, align]);
    s.m.terminate(done, Term::Ret);
    HostShader {
        stage: HwStage::Cs,
        dxil: s.finish(),
        user_data: Vec::new(),
        samplers: Vec::new(),
        static_samplers: Vec::new(),
        root_cbvs: Vec::new(),
        root_srvs: vec![SLOT_TLAS_BASE],
        root_uavs: vec![0],
        root_indexed_views: Vec::new(),
        ray_queries: super::RayQueries {
            tlas_srvs: vec![(SLOT_TLAS_BASE, 1, 0)],
            found: [1, 0],
            lifted: [1, 0],
            why: None,
            loops: vec![super::WalkLoop { bvh32: false, refused: None }],
            loops_more: 0,
        },
        half_views: Vec::new(),
        half_accesses: 0,
        lds_meetings: [0; 2],
        constant_reads: Vec::new(),
        slot_views: Vec::new(),
        table_cbvs: Vec::new(),
        table_reads: Vec::new(),
    }
}

#[test]
fn a_ray_query_program_declares_inline_ray_tracing() {
    let cs = ray_query_program();
    let c = crate::dxbc::Container::parse(&cs.dxil).expect("a container");
    let sfi0 = c.part(crate::dxbc::FourCC(*b"SFI0")).expect("SFI0");
    let features = u64::from_le_bytes(sfi0.data[..8].try_into().expect("8 bytes"));
    assert_ne!(features & 0x10_0000, 0, "SFI0 declares Raytracing_Tier_1_1");
}

#[test]
fn a_ray_query_program_validates_and_makes_a_pipeline_on_warp() {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_FEATURE_D3D12_OPTIONS5, D3D12_FEATURE_DATA_D3D12_OPTIONS5, D3D12_RAYTRACING_TIER_1_1,
    };
    // Without the pass cap, and with it (`DARNER_HW_RT_CAP=1`): the title's
    // bound, and a counter that came in past its bound.
    let mut programs: Vec<HostShader> =
        [None, Some((0, 65535)), Some((7, 3))].into_iter().map(ray_query_program_with).collect();
    assert_ne!(programs[0].dxil, programs[1].dxil, "the cap is in the program");
    match validator::Validator::load(validator::Validator::default_path().as_deref()) {
        Ok(mut v) => {
            for cs in &mut programs {
                v.validate(&mut cs.dxil).expect("dxil.dll accepts the RayQuery program");
            }
        }
        Err(e) => eprintln!("no dxil.dll ({e}): not validated"),
    }
    if super::host::on_wine() {
        eprintln!("skipping: Wine has no WARP adapter");
        return;
    }
    let host = super::host::Host::new(true).expect("WARP");
    let mut o5 = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
    // SAFETY: the query writes the structure of the given size.
    let tier = unsafe {
        host.device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS5,
            (&raw mut o5).cast(),
            size_of_val(&o5) as u32,
        )
    }
    .is_ok()
        && o5.RaytracingTier.0 >= D3D12_RAYTRACING_TIER_1_1.0;
    if !tier {
        eprintln!("WARP without DXR 1.1 here: pipeline not made");
        return;
    }
    for cs in &programs {
        host.compute_pipeline(cs).expect("a compute pipeline with the structure as root SRV t230");
    }
}

/// `DARNER_HW_RT_CAP`: the title's tests of its walk's pass counter, and the
/// count at which each ends the walk: a "go on" test `x < 65535` ends it at
/// 65535, an "overflow" test `x > 65534` at 65535 too.
#[test]
fn a_pass_test_ends_the_walk_where_the_title_does() {
    let t = |k, less, const_first| rayquery::PassTest { k, less, const_first };
    // v_cmp_gt_u32 65535, x (x < 65535: go on)
    let go_on = t(65535, false, true);
    assert!(go_on.holds(0) && go_on.holds(65534) && !go_on.holds(65535));
    assert_eq!(go_on.limit(), Some(65535));
    // v_cmp_lt_u32 65534, x (x > 65534: overflow)
    let over = t(65534, true, true);
    assert!(!over.holds(65534) && over.holds(65535));
    assert_eq!(over.limit(), Some(65535));
    // s_cmpk_gt_u32 x, 65534 and s_cmpk_lt_u32 x, 65535
    assert_eq!(t(65534, false, false).limit(), Some(65535));
    assert_eq!(t(65535, true, false).limit(), Some(65535));
    // Tests that never change their answer bound nothing.
    assert_eq!(t(0, false, true).limit(), None, "0 > x never holds");
    assert_eq!(t(u32::MAX, false, false).limit(), None, "x > MAX never holds");
    assert_eq!(t(0, true, false).limit(), None, "x < 0 never holds");
}

/// A walk-shaped loop: a pass counter `v1` (one more a pass) and a value
/// `v2` that is none (two more), a flag `v_cndmask_b32 0, -1` of a test of
/// each against a constant (`v3`, `v4`), the walk's node `s0` (four more a
/// pass, to 64) copied to `v5`, and another scalar `s1` copied to `v6`.
fn walk_shaped_loop() -> ir::Program {
    use crate::fold::{Asm, int, sgpr, vgpr};
    let mut a = Asm::default();
    a.sop1("s_mov_b32", 0, int(0));
    a.sop1("s_mov_b32", 1, int(5));
    a.vop1("v_mov_b32", 1, int(0));
    a.vop1("v_mov_b32", 2, int(0));
    let top = a.words.len();
    a.vop3("v_add_nc_u32", 1, 0, &[int(1), vgpr(1)]);
    a.vop3("v_add_nc_u32", 2, 0, &[int(2), vgpr(2)]);
    a.vop3("v_cmp_lt_u32", 10, 0, &[int(60), vgpr(1)]);
    a.vop3("v_cndmask_b32", 3, 0, &[int(0), int(-1), sgpr(10)]);
    a.vop3("v_cmp_lt_u32", 12, 0, &[int(7), vgpr(2)]);
    a.vop3("v_cndmask_b32", 4, 0, &[int(0), int(-1), sgpr(12)]);
    a.vop1("v_mov_b32", 5, sgpr(0));
    a.vop1("v_mov_b32", 6, sgpr(1));
    a.sop2("s_add_u32", 0, sgpr(0), int(4));
    a.sop2("s_add_i32", 1, sgpr(1), int(3));
    a.sopc("s_cmp_lt_u32", sgpr(0), int(64));
    let back = top as i32 - (a.words.len() as i32 + 1);
    a.sopp("s_cbranch_scc1", back as i16 as u16);
    a.sopp("s_endpgm", 0);
    let code: Vec<u8> = a.words.iter().flat_map(|w| w.to_le_bytes()).collect();
    ir::build(&code, false, 8).expect("ir::build")
}

/// A `v_cndmask_b32 0, -1` after the walk is its overflow flag (the host
/// query has none: 0) only when it is a test of the walk's pass counter;
/// one of another value is classified as any other live-out.
#[test]
fn only_a_flag_of_the_pass_counter_is_taken_for_the_overflow_flag() {
    let p = walk_shaped_loop();
    let iter = rayquery::test_iter_vals(&p);
    let of = |name: &str| -> Vec<bool> { iter.iter().filter(|(n, _)| n == name).map(|&(_, k)| k).collect() };
    assert_eq!(of("v_add_nc_u32"), [true, false], "the counter, not the value that grows by two: {iter:?}");
    assert_eq!(of("v_cndmask_b32"), [true, false], "the counter's flag, not the other value's: {iter:?}");
    assert_eq!(of("v_mov_b32"), [false, false], "{iter:?}");
}

/// A register the walk uses as scratch and in which its hit block parks the
/// walk's node (the pair form's `s_node`) reads after the walk as its value
/// at the loop's entry (`LiveOutKind::EntryValue`); a copy of
/// any other scalar there is no scratch and is still refused.
#[test]
fn a_copy_of_the_walks_node_in_the_hit_block_is_scratch_and_nothing_else_is() {
    let p = walk_shaped_loop();
    assert!(rayquery::test_node_copy_scratch(&p, ir::Reg::S(0), ir::Reg::V(5)), "the node's copy");
    assert!(!rayquery::test_node_copy_scratch(&p, ir::Reg::S(0), ir::Reg::V(6)), "another scalar's copy");
    assert!(!rayquery::test_node_copy_scratch(&p, ir::Reg::S(1), ir::Reg::V(5)), "with another node");
}

/// The copies of a hit's pointer (which ties a load after the walk to the
/// walk's query) follow a `v_mov_b32` of it and a guarded one that keeps it
/// for the lanes its guard leaves out, never an unguarded one that takes its
/// register over for another value (the next query's hit in the same
/// register: its loads were taken for this query's, which refused it).
#[test]
fn a_register_taken_over_for_another_value_is_no_copy_of_the_hit() {
    use crate::fold::{Asm, int, sgpr, vgpr};
    let mut a = Asm::default();
    a.vop1("v_mov_b32", 1, vgpr(0)); // the hit's pointer
    a.vop1("v_mov_b32", 2, vgpr(1)); // a copy
    a.vop1("v_mov_b32", 1, vgpr(4)); // v1 taken over, every lane
    a.vop3("v_cmp_gt_u32", 10, 0, &[int(5), vgpr(0)]);
    a.sop1("s_and_saveexec_b32", 12, sgpr(10));
    a.vop1("v_mov_b32", 2, vgpr(4)); // v2 kept where the guard is false
    a.sopp("s_endpgm", 0);
    let code: Vec<u8> = a.words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let p = ir::build(&code, false, 8).expect("ir::build");
    assert_eq!(rayquery::test_ptr_copies(&p), [true, true, false, true]);
}

/// `DARNER_HW_RT_OWN_LANE`: a first-lane read inside a lifted query's callback is the lane's own,
/// and so is a scalar load at an address made from it (through scalar instructions); a
/// first-lane read outside the callback and a load made from that keep the first lane's.
#[test]
fn rayquery_callback_first_lane_reads_are_the_lanes_own() {
    use crate::fold::{Asm, int, sgpr, vgpr};
    use crate::gfx10::{Encoding, NULL};
    // GFX10 SMEM: `s_load_dwordx8 s[sdata:+7], s[0:1], s<soffset>`.
    let s_load_x8 = |a: &mut Asm, sdata: u32, soffset: u32| {
        let op = u32::from(crate::gfx10::opcode(Encoding::Smem, "s_load_dwordx8").expect("s_load_dwordx8"));
        a.words.push(0b11_1101 << 26 | op << 18 | sdata << 6);
        a.words.push(soffset << 25);
    };
    let mut a = Asm::default();
    a.vop1("v_readfirstlane_b32", 4, vgpr(0)); // the callback's: the material index
    a.sop2("s_lshl_b32", 5, sgpr(4), int(5));
    s_load_x8(&mut a, 8, 5); // the texture's descriptor at that index
    a.vop1("v_readfirstlane_b32", 6, vgpr(1)); // outside the callback
    s_load_x8(&mut a, 16, 6);
    s_load_x8(&mut a, 24, u32::from(NULL)); // at a fixed place
    a.sopp("s_endpgm", 0);
    let code: Vec<u8> = a.words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let p = ir::build(&code, false, 8).expect("ir::build");
    let site = |name: &str, n: usize| -> (usize, usize) {
        p.blocks
            .iter()
            .enumerate()
            .flat_map(|(b, blk)| blk.insts.iter().enumerate().map(move |(i, inst)| ((b, i), inst.name())))
            .filter(|(_, x)| *x == name)
            .nth(n)
            .unwrap_or_else(|| panic!("{name} #{n}"))
            .0
    };
    let (first, second) = (site("v_readfirstlane_b32", 0), site("v_readfirstlane_b32", 1));
    let shift = site("s_lshl_b32", 0);
    let loads = [site("s_load_dwordx8", 0), site("s_load_dwordx8", 1), site("s_load_dwordx8", 2)];
    let callback: std::collections::HashSet<_> = [first, shift, loads[0]].into_iter().collect();
    let (reads, own_loads) = rayquery::test_own_lane(&p, &callback);
    assert_eq!(reads, [first], "only the callback's first-lane read");
    assert_eq!(own_loads, [loads[0]], "only the load made from it");
    assert!(!own_loads.contains(&site("s_load_dwordx8", 1)) && reads.iter().all(|&r| r != second));
    // No callback, nothing of its own.
    let (reads, own_loads) = rayquery::test_own_lane(&p, &std::collections::HashSet::new());
    assert!(reads.is_empty() && own_loads.is_empty());
}

/// The distant ray-traced shadow programs (in the folders of [`ported_rt_dirs`]): with
/// `DARNER_HW_RT=1` their callbacks' first-lane reads and the loads made from them (byte
/// offsets), and that the program with `DARNER_HW_RT_OWN_LANE` differs from the one without and
/// validates. Prints hashes, offsets and counts only.
#[test]
#[ignore = "reads the title's programs (DARNER_PORTED_RT_SHADERS)"]
fn rayquery_own_lane_on_the_distant_shadow_programs() {
    struct OwnLane(Option<bool>);
    impl Drop for OwnLane {
        fn drop(&mut self) {
            super::TEST_HW_RT_OWN_LANE.set(self.0);
        }
    }
    let dirs = ported_rt_dirs();
    let mut validator = validator::Validator::load(validator::Validator::default_path().as_deref()).ok();
    let mut seen = 0;
    for hash in ["a1b20bc47e3c9597", "e8c962358d862e3f", "17829ac71aab4e8d", "afeea48bbb9913ad"] {
        let name = format!("{hash}.compute.cdxil");
        let Some(bytes) = dirs.iter().find_map(|d| std::fs::read(d.join(&name)).ok()) else {
            eprintln!("OWN-LANE {hash}: not found");
            continue;
        };
        seen += 1;
        let _hw = HwRt::on(true);
        let translate = |on: bool| {
            let _g = OwnLane(super::TEST_HW_RT_OWN_LANE.replace(Some(on)));
            rayquery::TEST_LAST_OWN_LANE.with(|l| l.borrow_mut().clear());
            super::shader::HEAP_HANDLES.with(|h| h.borrow_mut().clear());
            let r = super::translate(&bytes);
            let nonuniform = super::shader::HEAP_HANDLES.with(|h| h.borrow().iter().filter(|x| x.1).count());
            (r, rayquery::TEST_LAST_OWN_LANE.with(|l| l.borrow().clone()), nonuniform)
        };
        let (off, _, nu_off) = translate(false);
        let (on, found, nu_on) = translate(true);
        eprintln!("OWN-LANE {hash}: non-uniform heap handles made {nu_off} -> {nu_on} (all lowerings tried)");
        let fmt = |v: &[usize]| v.iter().map(|o| format!("{o:#x}")).collect::<Vec<_>>().join(",");
        for (reads, loads) in &found {
            eprintln!("OWN-LANE {hash}: reads [{}] loads [{}]", fmt(reads), fmt(loads));
        }
        let (Ok(off), Ok(mut on)) = (off, on) else {
            panic!("{hash}: a translation failed");
        };
        eprintln!(
            "OWN-LANE {hash}: lifted {}/{}; program changed: {}",
            on.ray_queries.lifted(),
            on.ray_queries.found(),
            on.dxil != off.dxil
        );
        if let Some(v) = validator.as_mut() {
            v.validate(&mut on.dxil).unwrap_or_else(|e| panic!("{hash}: {e}"));
        }
    }
    eprintln!("OWN-LANE: {seen} of 4 programs found in {dirs:?}");
}

/// `cargo test -p darner-shader --features host rayquery_tests -- --ignored --nocapture`
/// with `DARNER_KNOWN_SHADERS` the path of a local `known-shaders.bin`
/// (`DARNER_KNOWN_SHADERS_ONLY=<hash>,...`: only the programs of those hashes).
#[test]
#[ignore = "reads a local shader cache of the title (DARNER_KNOWN_SHADERS)"]
fn the_local_shader_cache_lifts_its_ray_queries() {
    let Some(path) = std::env::var_os("DARNER_KNOWN_SHADERS") else {
        eprintln!("DARNER_KNOWN_SHADERS not set: skipped");
        return;
    };
    let bytes = std::fs::read(&path).expect("the shader cache");
    let _g = HwRt::on(true);
    let mut v = validator::Validator::load(validator::Validator::default_path().as_deref()).ok();
    let (mut programs, mut whole, mut partly, mut none, mut failed, mut invalid) = (0, 0, 0, 0, 0, 0);
    let (mut found, mut lifted) = ([0u32; 2], [0u32; 2]);
    let mut reasons: std::collections::BTreeMap<String, u32> = Default::default();
    let mut codes: std::collections::BTreeMap<&str, u32> = Default::default();
    let mut caps: std::collections::BTreeMap<Option<u32>, u32> = Default::default();
    let mut pass_outs = [0usize; 3];
    // (Hit-triangle vertex loads, those on root structures, and programs that
    // read the pool with `DARNER_HW_RT_POSITIONS=1`.)
    let (mut vertex_programs, mut vertex_loads, mut rooted_loads, mut pool_programs) = (0, 0, 0, 0);
    let mut pos = 0;
    while pos + 37 <= bytes.len() {
        let hash = &bytes[pos + 1..pos + 9];
        let len = u32::from_le_bytes(bytes[pos + 33..pos + 37].try_into().expect("4")) as usize;
        pos += 37;
        let Some(container) = bytes.get(pos..pos + len) else { break };
        pos += len;
        let Ok(c) = crate::dxbc::Container::parse(container) else { continue };
        let Some(part) = c.part(crate::dxbc::FourCC::DXIL).or(c.part(crate::dxbc::FourCC::ACCC)) else {
            continue;
        };
        let Ok(natives) = crate::native_programs(part.data) else { continue };
        let walks = natives.iter().filter(|n| n.stage == HwStage::Cs).any(|n| {
            crate::gfx10::decode(&n.code).is_ok_and(|insts| {
                insts.iter().any(|i| i.name().is_some_and(|n| n.starts_with("image_bvh")))
            })
        });
        if !walks {
            continue;
        }
        let short: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        // (`DARNER_KNOWN_SHADERS_ONLY=<hash>,...`: only those programs)
        if let Ok(only) = std::env::var("DARNER_KNOWN_SHADERS_ONLY")
            && !only.split(',').any(|h| !h.trim().is_empty() && short.starts_with(h.trim()))
        {
            continue;
        }
        programs += 1;
        rayquery::TEST_TRI_VERTICES.set((0, 0));
        match super::translate(container) {
            Ok(mut hs) => {
                let (loads, rooted) = rayquery::TEST_TRI_VERTICES.get();
                if loads > 0 {
                    vertex_programs += 1;
                    vertex_loads += loads;
                    rooted_loads += rooted;
                    eprintln!("{short} hit-triangle vertex loads {loads}, on root structures {rooted}");
                }
                pool_programs += usize::from(hs.root_uavs.contains(&SLOT_HIT_POOL));
                let rq = &hs.ray_queries;
                for k in 0..2 {
                    found[k] += u32::from(rq.found[k]);
                    lifted[k] += u32::from(rq.lifted[k]);
                }
                if let Some(why) = &rq.why {
                    *reasons.entry(why.clone()).or_default() += 1;
                }
                for (r, n) in rq.refusals() {
                    *codes.entry(r.code()).or_default() += n;
                }
                // (`DARNER_HW_RT_CAP=1`: what the lifted queries carry of the walk's cap.)
                if super::hw_rt_cap() {
                    for (limit, counts, flags, zeros) in rayquery::TEST_PASS_CAP.with_borrow(Clone::clone) {
                        *caps.entry(limit).or_default() += 1;
                        pass_outs[0] += counts;
                        pass_outs[1] += flags;
                        pass_outs[2] += zeros;
                    }
                }
                let (n, m) = (rq.lifted(), rq.found());
                match (n, m) {
                    (0, _) => none += 1,
                    (n, m) if n == m => whole += 1,
                    _ => partly += 1,
                }
                eprintln!("{short} lifted {n} of {m} (bvh64 {}/{}, bvh32 {}/{}) {:?}", rq.lifted[0], rq.found[0], rq.lifted[1], rq.found[1], rq.why);
                if n > 0
                    && let Some(v) = v.as_mut()
                    && let Err(e) = v.validate(&mut hs.dxil)
                {
                    invalid += 1;
                    eprintln!("  {short} does not validate: {e}");
                }
            }
            Err(e) => {
                failed += 1;
                eprintln!("{short} not translated: {e}");
            }
        }
    }
    eprintln!(
        "ray-tracing programs {programs}: all lifted {whole}, partly {partly}, none {none}, not translated {failed}, lifted not validating {invalid}{}; loops bvh64 {}/{}, bvh32 {}/{}",
        if v.is_some() { "" } else { " (no validator: dxil.dll not found)" },
        lifted[0], found[0], lifted[1], found[1]
    );
    for (why, n) in &reasons {
        eprintln!("  {n:5} {why}");
    }
    eprintln!("refused loops by reason (the first 16 of each program):");
    for (code, n) in &codes {
        eprintln!("  {n:5} {code}");
    }
    if super::hw_rt_cap() {
        eprintln!(
            "pass cap (DARNER_HW_RT_CAP=1): lifted queries by bound {caps:?}; read after the loop: counts {}, flags {}, still 0 {}",
            pass_outs[0], pass_outs[1], pass_outs[2]
        );
    }
    eprintln!(
        "hit-triangle vertices: programs {vertex_programs}, loads {vertex_loads}, on root structures {rooted_loads}; programs reading the pool (DARNER_HW_RT_POSITIONS=1) {pool_programs}"
    );
    assert_eq!(invalid, 0, "every lifted program validates");
}

/// `cargo test -p darner-shader --features host rayquery_tests -- --ignored`
/// with `DARNER_HWRT_SHADER` the path of a local copy of the title's compute
/// program `f22a76fcb967ee59` (never in the repository). Its two interior
/// tests (structure 232) commit the nearest back face and keep the nearest
/// front face in a running minimum; with DXR's order a front face behind the
/// committed back face could be in it, and the program compares it with
/// tolerances from its constants (interiors flicker). Those minima, and the
/// `v_min_f32` one its second and third queries carry, are kept only below
/// `CommittedRayT`; the program still validates.
#[test]
#[ignore = "reads a local program of the title (DARNER_HWRT_SHADER)"]
fn a_running_minimum_of_hit_distances_keeps_only_those_before_the_hit() {
    let Some(path) = std::env::var_os("DARNER_HWRT_SHADER") else {
        eprintln!("DARNER_HWRT_SHADER not set: skipped");
        return;
    };
    let bytes = std::fs::read(&path).expect("the program");
    let _g = HwRt::on(true);
    let mut hs = super::translate(&bytes).expect("translated");
    assert_eq!((hs.ray_queries.lifted, hs.ray_queries.found), ([5, 0], [5, 0]));
    let min_t = lower::rayquery::TEST_MIN_T.with_borrow(Clone::clone);
    let flagged: Vec<usize> = min_t.iter().map(|q| q.iter().filter(|&&m| m).count()).collect();
    // Q1 and Q2: the `v_min_f32` of one material class; Q3 and Q4: the
    // nearest front face (their only accumulator).
    assert_eq!(flagged, [0, 1, 1, 1, 1]);
    assert_eq!(min_t[3], [true]);
    assert_eq!(min_t[4], [true]);
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        v.validate(&mut hs.dxil).expect("the lifted program validates");
    }
}

/// The folders holding the title's console programs (`<hash>.compute.cdxil`, never in the
/// repository): `DARNER_PORTED_RT_SHADERS` (a `;`-separated list), else
/// `DARNER_EXACT64_SHADERS`, else the repository's `target/bench/shaders`.
fn ported_rt_dirs() -> Vec<std::path::PathBuf> {
    if let Some(list) = std::env::var_os("DARNER_PORTED_RT_SHADERS") {
        return std::env::split_paths(&list).collect();
    }
    vec![
        std::env::var_os("DARNER_EXACT64_SHADERS")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/bench/shaders"))),
    ]
}

/// `ported_rt`'s switch, heap-view answer and `TEST_HW_RT` for the scope.
struct PortedRt(Option<bool>, Option<bool>, #[allow(dead_code)] HwRt);

impl PortedRt {
    fn on(on: bool, heap_views: bool) -> Self {
        Self(
            super::ported_rt::TEST_ON.replace(Some(on)),
            super::ported_rt::TEST_HEAP_VIEWS.replace(Some(heap_views)),
            HwRt::on(false),
        )
    }
}

impl Drop for PortedRt {
    fn drop(&mut self) {
        super::ported_rt::TEST_ON.set(self.0);
        super::ported_rt::TEST_HEAP_VIEWS.set(self.1);
    }
}

/// (the port source, `DARNER_PORTED_SHADERS=1`) Each of the port source's ray-tracing programs found in the folders
/// ([`ported_rt_dirs`]): how many of its walks the switch lifts (with and without the host's
/// heap structure views), against `DARNER_HW_RT=1`'s count; a program with nothing lifted is
/// its translation without the switch, byte for byte; a lifted one validates. Prints one line
/// a program (hashes and counts only).
#[test]
#[ignore = "reads the title's programs (DARNER_PORTED_RT_SHADERS)"]
fn ported_rt_programs_lift_their_walks() {
    let dirs = ported_rt_dirs();
    let mut validator = validator::Validator::load(validator::Validator::default_path().as_deref()).ok();
    let (mut seen, mut validated, mut same_as_hw) = (0, 0, 0);
    let mut bad: Vec<String> = Vec::new();
    // `DARNER_PORTED_RT_ONLY`: a comma-separated list of hash prefixes to look at.
    let only: Option<Vec<String>> = std::env::var("DARNER_PORTED_RT_ONLY").ok().map(|v| v.split(',').map(str::to_owned).collect());
    for &hash in super::ported_rt::RT {
        let name = format!("{hash:016x}.compute.cdxil");
        if only.as_ref().is_some_and(|o| !o.iter().any(|p| name.starts_with(p.as_str()))) {
            continue;
        }
        let Some(bytes) = dirs.iter().find_map(|d| std::fs::read(d.join(&name)).ok()) else {
            continue;
        };
        seen += 1;
        let plain = {
            let _g = PortedRt::on(false, false);
            super::translate(&bytes)
        };
        let ported = {
            let _g = PortedRt::on(true, false);
            super::translate(&bytes)
        };
        // (with the host's heap structure views: only where a walk was kept)
        let heap_kept = ported.as_ref().is_ok_and(|h| h.ray_queries.lifted() < h.ray_queries.found());
        let ported_heap = if heap_kept {
            let _g = PortedRt::on(true, true);
            super::translate(&bytes)
        } else {
            Err(crate::ShaderError::Malformed("(not tried)"))
        };
        let hw = {
            let _g = HwRt::on(true);
            super::translate(&bytes)
        };
        let count = |r: &Result<HostShader, _>| match r {
            Ok(h) => format!("{}/{} [{}+{}] {}", h.ray_queries.lifted(), h.ray_queries.found(), h.ray_queries.lifted[0], h.ray_queries.lifted[1], h.ray_queries.why.as_deref().unwrap_or("-")),
            Err(e) => format!("error: {e}"),
        };
        eprintln!(
            "PORTED-RT {hash:016x}: ported {} | ported+heap {} | hw_rt {}",
            count(&ported),
            count(&ported_heap),
            count(&hw)
        );
        // The program with the host's heap structure views: `DARNER_HW_RT=1`'s where both lift
        // every walk, and it validates too.
        if let Ok(mut h) = ported_heap
            && h.ray_queries.lifted() > 0
        {
            if let Ok(hw) = &hw
                && h.ray_queries.lifted() == h.ray_queries.found()
                && hw.ray_queries.lifted() == hw.ray_queries.found()
                && (h.dxil != hw.dxil || h.ray_queries.tlas_srvs != hw.ray_queries.tlas_srvs)
            {
                bad.push(format!("{hash:016x}: with heap views, not DARNER_HW_RT's program"));
            }
            if let Some(v) = validator.as_mut() {
                match v.validate(&mut h.dxil) {
                    Ok(_) => validated += 1,
                    Err(e) => bad.push(format!("{hash:016x}: the lifted program with heap views: {e}")),
                }
            }
        }
        let (Ok(plain), Ok(mut ported)) = (plain, ported) else { continue };
        // Every walk lifted both ways: the program `DARNER_HW_RT=1` makes, byte for byte (its
        // forced miss reaches only walks left unlifted).
        if let Ok(hw) = &hw
            && ported.ray_queries.lifted() == ported.ray_queries.found()
            && hw.ray_queries.lifted() == hw.ray_queries.found()
        {
            if ported.dxil == hw.dxil && ported.ray_queries.tlas_srvs == hw.ray_queries.tlas_srvs {
                same_as_hw += 1;
            } else {
                bad.push(format!("{hash:016x}: not DARNER_HW_RT's program"));
            }
        }
        if ported.ray_queries.lifted() == 0 {
            if plain.dxil != ported.dxil {
                bad.push(format!("{hash:016x}: nothing lifted, yet changed"));
            }
        } else if let Some(v) = validator.as_mut() {
            match v.validate(&mut ported.dxil) {
                Ok(_) => validated += 1,
                Err(e) => bad.push(format!("{hash:016x}: the lifted program: {e}")),
            }
        }
    }
    eprintln!(
        "PORTED-RT: {seen} of {} programs found in {dirs:?}; {same_as_hw} the program DARNER_HW_RT=1 makes; {validated} lifted ones validated",
        super::ported_rt::RT.len()
    );
    assert!(bad.is_empty(), "{bad:#?}");
}

/// (ported) A program `ported_rt` marks is analysed as with `DARNER_HW_RT=1` (its node test
/// found and counted, and not lifted when it is no traversal loop), but a walk left unlifted is
/// the program's own, not the forced miss of `DARNER_HW_RT=1`; unmarked, nothing is counted
/// and the program is as without the switch.
#[test]
fn a_program_ported_rt_marks_is_analysed_and_keeps_its_own_walk() {
    for wide in [true, false] {
        let words = program(wide, WHOLE);
        let (plain, none) = {
            let _g = PortedRt::on(false, false);
            lowered(&words)
        };
        assert_eq!(none, super::RayQueries::default(), "wide={wide}");
        let (marked, rq) = {
            let _g = PortedRt::on(true, false);
            let _h = super::ported_rt::test_here(true);
            lowered(&words)
        };
        assert_eq!(rq.found(), 1, "wide={wide}: the node test is found");
        assert_eq!(rq.lifted(), 0, "wide={wide}: and not lifted");
        assert!(rq.why.is_some(), "wide={wide}: with a reason");
        assert_eq!(marked, plain, "wide={wide}: the walk as without the switch");
        let (unmarked, rq) = {
            let _g = PortedRt::on(true, true);
            lowered(&words)
        };
        assert_eq!(rq, super::RayQueries::default(), "wide={wide}");
        assert_eq!(unmarked, plain, "wide={wide}");
    }
}

/// Ray queries skip procedural primitives only where the host says its
/// structures hold triangles alone (`DARNER_HW_RT_HOST=inplace`), never beside
/// `RAY_FLAG_SKIP_TRIANGLES`, and the host's word for it is in the shader
/// cache's key ([`super::host_settings`]). (Ported from the port source,
/// commit 7e0a7f0.)
#[test]
fn ray_queries_skip_procedural_primitives_only_on_a_triangles_only_host() {
    let was = super::TEST_TRIANGLES_ONLY.replace(Some(false));
    assert_eq!(rayquery::query_flags(0x04), 0x04);
    assert_eq!(super::host_settings()[5], 0);
    super::TEST_TRIANGLES_ONLY.set(Some(true));
    assert_eq!(rayquery::query_flags(0x04), 0x204);
    assert_eq!(rayquery::query_flags(0x100), 0x100, "not beside RAY_FLAG_SKIP_TRIANGLES");
    assert_eq!(super::host_settings()[5], 1);
    super::TEST_TRIANGLES_ONLY.set(was);
}

/// A program that reads vertex `role` of a hit triangle from the pool
/// ([`rayquery::pool_vertex`], `DARNER_HW_RT_POSITIONS=1`) as a lifted query
/// does, with the hit's indices and the pool's size taken from dwords 0-3 of
/// the root UAV `u0` (size, instance, geometry, primitive) instead of a query
/// and the user data, and the made-up vertex `MADE`; it stores the three
/// words at dword 4 of `u0`.
fn pool_vertex_program(role: u8) -> HostShader {
    let mut s = Shader::new(false);
    s.threads = Some([1, 1, 1]);
    let entry = s.entry;
    let io = s.root_uav_handle(0);
    let (i32t, res, void) = (s.t.i32, s.t.res_ret, s.t.void);
    let (undef, mask4, align, at0) = (s.m.undef(i32t), s.m.i8(15), s.m.i32(4), s.m.i32(0));
    let r = s.op(entry, "rawBufferLoad.f32", Attr::ReadOnly, res, 139, &[io, at0, undef, mask4, align]);
    let [size, instance, geometry, primitive] = std::array::from_fn(|k| {
        let f = s.m.extract(entry, r, k as u32);
        s.m.cast(entry, Cast::Bitcast, f, i32t)
    });
    let made = MADE.map(|w| s.m.i32(w));
    let (end, words) =
        rayquery::pool_vertex(&mut s, entry, size, SLOT_HIT_ARRAYS, [instance, geometry, primitive], role, made);
    let (mask3, at16) = (s.m.i8(7), s.m.i32(16));
    s.op(end, "rawBufferStore.i32", Attr::NoUnwind, void, 140, &[io, at16, undef, words[0], words[1], words[2], undef, mask3, align]);
    s.m.terminate(end, Term::Ret);
    HostShader {
        stage: HwStage::Cs,
        dxil: s.finish(),
        user_data: Vec::new(),
        samplers: Vec::new(),
        static_samplers: Vec::new(),
        root_cbvs: Vec::new(),
        root_srvs: Vec::new(),
        root_uavs: vec![0, SLOT_HIT_ARRAYS, SLOT_HIT_POOL],
        root_indexed_views: Vec::new(),
        ray_queries: super::RayQueries::default(),
        table_cbvs: Vec::new(),
        table_reads: Vec::new(),
        half_views: Vec::new(),
        half_accesses: 0,
        lds_meetings: [0; 2],
        constant_reads: Vec::new(),
        slot_views: Vec::new(),
    }
}

/// [`pool_vertex_program`]'s made-up vertex.
const MADE: [u32; 3] = [0x7777_0001, 0x7777_0002, 0x7777_0003];

/// The pool of [`a_hit_vertex_is_read_from_the_pool_where_there_is_a_copy`]:
/// a copy at byte 16 of two geometries, the first of 2 triangles, the second
/// of 1; component `c` of vertex `v` of triangle `n` is `n * 100 + v * 10 +
/// c`. Past it, a header whose triangles would end outside the pool.
fn pool_of_positions() -> Vec<u32> {
    let mut pool = vec![0u32; 48];
    pool[4..8].copy_from_slice(&[2, 0, 2, 3]);
    for n in 0..3 {
        for v in 0..3 {
            for c in 0..3 {
                pool[8 + 9 * n + 3 * v + c] = (n * 100 + v * 10 + c) as u32;
            }
        }
    }
    // At byte 160: one geometry whose first triangle is far past the pool.
    pool[40..43].copy_from_slice(&[1, 1000, 1001]);
    pool
}

/// `DARNER_HW_RT_POSITIONS=1`: the hit triangle's vertex is read from the
/// pool where the instance array names a copy and the hit's geometry and
/// triangle are inside it; else (no copy, an offset or triangle outside the
/// pool, a geometry or triangle past the copy's counts, no pool at all) the
/// made-up vertex stays. Validated by `dxil.dll` and run on WARP.
#[test]
fn a_hit_vertex_is_read_from_the_pool_where_there_is_a_copy() {
    use super::host::{Dispatch, Host, Root};
    let mut programs = [pool_vertex_program(0), pool_vertex_program(1), pool_vertex_program(2)];
    let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) else {
        eprintln!("no dxil.dll: not validated, not run");
        return;
    };
    for cs in &mut programs {
        v.validate(&mut cs.dxil).expect("dxil.dll accepts the pool read");
    }
    if super::host::on_wine() {
        eprintln!("skipping: Wine has no WARP adapter");
        return;
    }
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let host = Host::new(true).expect("WARP");
    let pool = pool_of_positions();
    let size = (pool.len() * 4) as u32;
    // Instance 0: no copy; 1: the copy at 16; 2: an offset past the pool; 3:
    // the copy at 160.
    let array = vec![u32::MAX, 16, 0xFFFF_0000, 160];
    let vertex = |n: u32, v: u32| [0, 1, 2].map(|c| n * 100 + v * 10 + c);
    // (role, size, instance, geometry, primitive, bound) -> expected
    let cases: &[((u8, u32, u32, u32, u32, bool), [u32; 3])] = &[
        ((1, size, 1, 0, 1, true), vertex(1, 1)),
        ((2, size, 1, 1, 0, true), vertex(2, 2)),
        ((0, size, 1, 0, 0, true), vertex(0, 0)),
        ((1, size, 0, 0, 0, true), MADE),
        ((1, size, 2, 0, 0, true), MADE),
        ((1, size, 1, 2, 0, true), MADE),
        ((1, size, 1, 1, 1, true), MADE),
        ((1, size, 3, 0, 0, true), MADE),
        // No pool: nothing bound, nothing read.
        ((1, 0, 1, 0, 1, false), MADE),
    ];
    for &((role, size, instance, geometry, primitive, bound), want) in cases {
        let cs = &programs[usize::from(role)];
        let (root, pso) = host.compute_pipeline(cs).expect("a compute pipeline");
        let mut roots = vec![(0, Root::Constants(vec![0])), (1, Root::Uav(vec![size, instance, geometry, primitive, 0, 0, 0, 0]))];
        if bound {
            roots.push((2, Root::Uav(array.clone())));
            roots.push((3, Root::Uav(pool.clone())));
        }
        let out = host
            .dispatch(&root, &pso, &Dispatch { roots, views: &[], samplers: &[], groups: [1, 1, 1] })
            .expect("dispatched");
        assert_eq!(
            out[0][4..7],
            want,
            "role {role}, size {size}, instance {instance}, geometry {geometry}, primitive {primitive}"
        );
    }
}
