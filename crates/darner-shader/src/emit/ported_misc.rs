//! (the port source, `DARNER_PORTED_SHADERS=1`) the port source's hand-made replacements of the projected-decal and
//! tile programs, made at run time from the title's own programs. A child module of the
//! lowering (`lower.rs`), so that its rule shares the emitter's state.
//!
//! The programs (`ALL`), and what the port source's replacement changes that Darner's translation does
//! not already give:
//!
//! - The four projected-decal programs (`CS_ProjDecalReduceClassification_Scalarized` /
//!   `_Vectorized`, `CS_ProjDecalResolve_Scalarized` / `_Vectorized`) and the two tile
//!   programs `CS_SortRayTiles` and `CS_WriteRasterClassificationResults`: each is one console
//!   wave of 64 whose lanes share values (sums and counts over the wave, the first lane's
//!   records, the decal loop's "whole tile on one decal" test). The port source writes them for host waves
//!   of any width, from the console wave's values. Darner has the forms for that, the port source's rules
//!   by hash ([`super::super::by_hash`]: `ConsoleBranches` for the two resolves, the
//!   stripped-gone waves for the others), but only under `DARNER_PORTED_BY_HASH=1`; without it the
//!   resolves take an approximate form (each host wave on its own: the upper half-wave's first
//!   lane is lane 32, another pixel with other records). With `DARNER_PORTED_SHADERS=1` those
//!   rules hold for these programs ([`by_hash_here`]).
//! - The two resolves sample the decal's textures with `image_sample` (the hardware's
//!   derivatives over each 2 x 2 quad of lanes) when the whole tile is on one decal. Darner
//!   samples level 0 in every compute program (it has no compute derivatives); the port source samples
//!   with gradients made from the quad lanes' coordinates. [`Lower::ported_quad_grads`] does that
//!   for these two programs ([`quad_grads`]).
//! - `CS_WriteRasterClassificationResults`: thread 0's 800 LDS clears each a meeting of the two
//!   host waves in the translation (417 group barriers); the port source's file has the console's barrier
//!   after them only. [`lds_batch_here`] turns on Darner's `DARNER_LDS_BATCH` for it (18).
//! - `CS_Gather_Classified_4` (a wave of 32, no wave operation): the port source's file is the
//!   translation with its march's dispatch-wide reads made once and the translator's guard on
//!   the march taken out: no change to what it computes; nothing here.

use super::{Attr, Bin, Lower, V};
use crate::dxbc::Container;

/// The programs, by the hash a program is known by (`by_hash::hash`).
const ALL: [u64; 7] = [
    0x1f1f_bd86_759b_3da2, // CS_ProjDecalReduceClassification_Scalarized
    0xb968_8048_2a17_f632, // CS_ProjDecalReduceClassification_Vectorized
    0xe4a9_f58e_3acf_cf7b, // CS_ProjDecalResolve_Scalarized
    0xc418_3d3c_bee2_8e8e, // CS_ProjDecalResolve_Vectorized
    0xa1bf_269d_5b19_f025, // CS_SortRayTiles
    0xb8f3_f797_9d6b_bc50, // CS_WriteRasterClassificationResults
    0x7c14_19b5_888b_6d38, // CS_Gather_Classified_4
];

/// The programs whose compute samples with implicit derivatives take them from the quad
/// ([`Lower::ported_quad_grads`]): the two resolves, each a group of 64 threads in one
/// dimension, an 8 x 8 tile whose lanes 4k..4k+3 are a 2 x 2 quad (lane 4k + 1 right of 4k,
/// 4k + 2 below it).
const QUAD_GRADS: [u64; 2] = [0xe4a9_f58e_3acf_cf7b, 0xc418_3d3c_bee2_8e8e];

thread_local! {
    /// The program being emitted on this thread, when the switch is on and it is one of
    /// [`ALL`]; 0 otherwise.
    static PROGRAM: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Restores the program that held before [`enter`] when dropped.
pub(in crate::emit) struct Entered(u64);

impl Drop for Entered {
    fn drop(&mut self) {
        PROGRAM.set(self.0);
    }
}

/// Makes the program in `c` the current one on this thread (for [`by_hash_here`] and
/// [`quad_grads`]) until the result is dropped: with `DARNER_PORTED_SHADERS=1` only, and only
/// for the programs of [`ALL`].
pub(in crate::emit) fn enter(c: &Container) -> Entered {
    let h = if crate::emit::ported_shaders() { crate::emit::by_hash::hash(c) } else { 0 };
    let h = if ALL.contains(&h) { h } else { 0 };
    Entered(PROGRAM.replace(h))
}

/// Whether the port source's rules by hash (`DARNER_PORTED_BY_HASH`) hold for the program being emitted:
/// one of [`ALL`], with `DARNER_PORTED_SHADERS=1`.
pub(in crate::emit) fn by_hash_here() -> bool {
    PROGRAM.get() != 0
}

/// Whether runs of one-half LDS accesses share a meeting (`lower::lds_batch`, otherwise
/// `DARNER_LDS_BATCH=1`) in the program being emitted: `CS_WriteRasterClassificationResults`,
/// whose thread 0 clears 800 dwords of LDS before the group's first barrier, each clear a
/// meeting of console wave 0's two host waves in the translation; the port source's file clears them
/// with no meeting but the console's barrier after them (by thread t the dword t, which no
/// other lane reads or writes before that barrier). `keep_old_tests::one_half_lds_runs_hold`
/// checks the runs against the lane-exact model.
pub(super) fn lds_batch_here() -> bool {
    PROGRAM.get() == 0xb8f3_f797_9d6b_bc50
}

/// Whether the program being emitted takes its compute derivatives from the quad
/// ([`QUAD_GRADS`]), in a form that keeps the console's lanes in the host's quads (not
/// two console lanes to a host thread).
pub(super) fn quad_grads() -> bool {
    #[cfg(test)]
    if TEST_QUAD_GRADS.get() {
        return !super::LANE_PAIRS.get();
    }
    QUAD_GRADS.contains(&PROGRAM.get()) && !super::LANE_PAIRS.get()
}

#[cfg(test)]
thread_local! {
    /// A test's [`quad_grads`] for any program, on its thread only.
    static TEST_QUAD_GRADS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl Lower<'_> {
    /// The gradients of a compute program's `image_sample` (`cs`, its coordinates as sampled,
    /// at block `c`): x then y, three each (undefined past the coordinates), as
    /// `sampleGrad` takes them. The console's sampler makes coarse derivatives over the quad
    /// (lane 1 - lane 0, lane 2 - lane 0) from what each quad lane holds in the sample's
    /// address registers. Here the quad lanes' coordinates are read at the sample; a quad lane
    /// is taken only where it runs the sample (in EXEC: `guard`): the port source computes a lane outside
    /// EXEC there at its own position (a lane that failed the decal's box test), and uses the
    /// reading lane's own value for one that has no position (outside the target). Here a
    /// missing lane 1 or 2 gives way to the quad's other row or column (lane 3 - lane 2, lane
    /// 3 - lane 1), the same difference for a coordinate projected linearly from the
    /// positions of a plane; with neither the derivative is 0 (level 0 on that axis, Darner's
    /// sample without the rule).
    pub(super) fn ported_quad_grads(&mut self, c: usize, cs: &[V], guard: Option<V>) -> [V; 6] {
        self.s.flags |= super::flags::WAVE_OPS;
        let (i32t, f32t) = (self.s.t.i32, self.s.t.f32);
        let fu = self.s.m.undef(f32t);
        let lane = self.s.op(c, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
        let not3 = self.s.m.i32(!3);
        let first = self.s.m.bin(c, Bin::And, lane, not3);
        let four = self.s.m.named_struct("dx.types.fouri32", vec![i32t; 4]);
        let on = guard.unwrap_or_else(|| self.s.m.bool(true));
        let ballot = self.s.op(c, "waveActiveBallot", Attr::NoUnwind, four, 116, &[on]);
        let (lo, hi) = (self.s.m.extract(c, ballot, 0), self.s.m.extract(c, ballot, 1));
        let mut src = [first; 4];
        let mut ok = [on; 4];
        for q in 0..4 {
            if q > 0 {
                let k = self.s.m.i32(q as u32);
                src[q] = self.s.m.bin(c, Bin::Or, first, k);
            }
            ok[q] = self.lane_bit_of(c, src[q], lo, hi);
        }
        let and = |l: &mut Self, a: usize, b: usize| l.s.m.bin(c, Bin::And, ok[a], ok[b]);
        let (x01, x23, y02, y13) = (and(self, 0, 1), and(self, 2, 3), and(self, 0, 2), and(self, 1, 3));
        let zero = self.s.m.f32(0);
        let mut g = [fu; 6];
        for (k, &x) in cs.iter().enumerate().take(3) {
            let xi = self.s.m.cast(c, super::Cast::Bitcast, x, i32t);
            let mut v = [x; 4];
            for q in 0..4 {
                let r = self.s.op(c, "waveReadLaneAt.i32", Attr::NoUnwind, i32t, 117, &[xi, src[q]]);
                v[q] = self.s.m.cast(c, super::Cast::Bitcast, r, f32t);
            }
            let d = |l: &mut Self, a: usize, b: usize| l.s.m.bin(c, Bin::Sub, v[b], v[a]);
            let (dx01, dx23, dy02, dy13) = (d(self, 0, 1), d(self, 2, 3), d(self, 0, 2), d(self, 1, 3));
            let dx = self.s.m.select(c, x23, dx23, zero);
            g[k] = self.s.m.select(c, x01, dx01, dx);
            let dy = self.s.m.select(c, y13, dy13, zero);
            g[3 + k] = self.s.m.select(c, y02, dy02, dy);
        }
        g
    }
}

#[cfg(all(test, windows))]
mod tests {
    use crate::dxbc::{Container, FourCC};
    use crate::emit::lower;

    /// (hash, stage) of the programs.
    pub(super) const ALL: [(&str, &str); 7] = [
        ("1f1fbd86759b3da2", "compute"),
        ("b96880482a17f632", "compute"),
        ("e4a9f58e3acfcf7b", "compute"),
        ("c4183d3cbee28e8e", "compute"),
        ("a1bf269d5b19f025", "compute"),
        ("b8f3f7979d6bbc50", "compute"),
        ("7c1419b5888b6d38", "compute"),
    ];

    fn dirs() -> Vec<std::path::PathBuf> {
        let mut d: Vec<std::path::PathBuf> = std::env::var_os("DARNER_EXACT64_SHADERS").map(Into::into).into_iter().collect();
        d.push(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/bench/shaders").into());
        d
    }

    fn read(hash: &str, stage: &str) -> Option<Vec<u8>> {
        dirs().iter().find_map(|d| std::fs::read(d.join(format!("{hash}.{stage}.cdxil"))).ok())
    }

    fn census(dxil: &[u8]) -> Vec<(&'static str, u32)> {
        crate::emit::bitcode::census::take(dxil)
            .map(|c| crate::emit::bitcode::census::KINDS.iter().copied().zip(c.counts).filter(|k| k.1 != 0).collect())
            .unwrap_or_default()
    }

    #[test]
    #[ignore]
    fn explore() {
        let was = lower::TEST_HOST_WAVE.replace(Some(32));
        for (hash, stage) in ALL {
            let Some(bytes) = read(hash, stage) else {
                eprintln!("{hash}: absent");
                continue;
            };
            let c = Container::parse(&bytes).expect("container");
            let part = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC)).expect("part");
            for p in crate::native_programs(part.data).expect("programs") {
                eprintln!("{hash}: {:?} wave64 {} vgprs {} code {} bytes", p.stage, p.wave64, p.vgprs, p.code.len());
            }
            match crate::emit::bitcode::census::counting(|| crate::emit::translate(&bytes)) {
                Ok(h) => eprintln!(
                    "{hash}: translated, {} bytes, meetings {:?}, {:?}",
                    h.dxil.len(),
                    h.lds_meetings,
                    census(&h.dxil)
                ),
                Err(e) => eprintln!("{hash}: refused: {e}"),
            }
        }
        lower::TEST_HOST_WAVE.set(was);
    }

    /// The two resolves translate with the rule (`DARNER_PORTED_SHADERS=1` in the environment of
    /// the run, else skipped), their samples with derivatives as `sampleGrad`, and the DXIL
    /// validates. From `DARNER_EXACT64_SHADERS` or the bench folder.
    #[test]
    fn resolves_sample_with_quad_gradients() {
        if !crate::emit::ported_shaders() {
            eprintln!("DARNER_PORTED_SHADERS is not 1; skipped");
            return;
        }
        let was = lower::TEST_HOST_WAVE.replace(Some(32));
        let mut v = crate::emit::validator::Validator::load(crate::emit::validator::Validator::default_path().as_deref()).ok();
        for hash in ["e4a9f58e3acfcf7b", "c4183d3cbee28e8e"] {
            let Some(bytes) = read(hash, "compute") else {
                eprintln!("{hash}: absent; skipped");
                continue;
            };
            let h = crate::emit::bitcode::census::counting(|| crate::emit::translate(&bytes))
                .unwrap_or_else(|e| panic!("{hash}: {e}"));
            let calls = crate::emit::bitcode::census::take(&h.dxil).map(|c| c.calls).unwrap_or_default();
            let grads = calls.iter().find(|c| c.0.starts_with("sampleGrad")).map_or(0, |c| c.1);
            let level = calls.iter().find(|c| c.0.starts_with("sampleLevel")).map_or(0, |c| c.1);
            eprintln!("{hash}: {} bytes, sampleGrad {grads}, sampleLevel {level}", h.dxil.len());
            assert!(grads > 0, "{hash}: no sample from the quad");
            if let Some(v) = v.as_mut() {
                let mut copy = h.dxil.clone();
                v.validate(&mut copy).unwrap_or_else(|e| panic!("{hash}: {e}"));
            }
        }
        lower::TEST_HOST_WAVE.set(was);
    }

    /// [`super::Lower::ported_quad_grads`] on WARP and the hardware: 32 threads whose quads
    /// sample a cube (each level's texels hold the level) at face coordinates 1.5 plus
    /// `d` times the lane's x and y in its quad, `d` a footprint of 16 texels: level 4. Then
    /// with lanes 4k + 1 out of EXEC from before their coordinates are made (their registers
    /// never written): the others still level 4, from the quad's other row. Without the rule
    /// the sample is at level 0.
    #[test]
    fn quad_gradients_pick_the_footprints_level() {
        use crate::emit::host::{Dispatch, Host, Root, View};
        use crate::native::{ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource};
        use windows::Win32::Graphics::Direct3D12::*;
        const SIZE: u32 = 64;
        const MIPS: u16 = 7;
        let d = 16.0f32 / SIZE as f32;
        let program = |narrow: bool| {
            let mut w = vec![
                0xBE81_0380, 0xBE83_0380, // s1, s3 = 0
                0xF40C_0400, 0xFA00_0000, // cube SRV to s[16:23] from s[0:1]
                0xF408_0300, 0xFA00_0020, // raw UAV to s[12:15] from s[0:1] + 32
                0xF408_0601, 0xFA00_0000, // sampler to s[24:27] from s[2:3]
                0x7E1E_0280, // v15 = 0
                (26 << 25) | (15 << 17) | 130, // v_lshlrev_b32 v15, 2, v0
            ];
            if narrow {
                w.extend([0xBEFE_03FF, 0xDDDD_DDDD]); // s_mov_b32 exec_lo: lanes 4k + 1 out
            }
            w.extend([
                (27 << 25) | (1 << 17) | 129,           // v_and_b32 v1, 1, v0
                (22 << 25) | (2 << 17) | 129,           // v_lshrrev_b32 v2, 1, v0
                (27 << 25) | (2 << 17) | (2 << 9) | 129, // v_and_b32 v2, 1, v2
                (0x3F << 25) | (1 << 17) | (6 << 9) | 257, // v_cvt_f32_u32 v1, v1
                (0x3F << 25) | (2 << 17) | (6 << 9) | 258, // v_cvt_f32_u32 v2, v2
                (8 << 25) | (1 << 17) | (1 << 9) | 255, d.to_bits(), // v_mul_f32 v1, d, v1
                (8 << 25) | (2 << 17) | (2 << 9) | 255, d.to_bits(), // v_mul_f32 v2, d, v2
                (3 << 25) | (4 << 17) | (1 << 9) | 255, 1.5f32.to_bits(), // v_add_f32 v4, 1.5, v1
                (3 << 25) | (5 << 17) | (2 << 9) | 255, 1.5f32.to_bits(), // v_add_f32 v5, 1.5, v2
                (0x3F << 25) | (6 << 17) | (1 << 9) | 128, // v_mov_b32 v6, 0 (face +x)
                0xF000_0118 | (0x20 << 18), 0x00C4_0A04, // image_sample v10, v[4:6], cube, dmask r
                0xE070_1000, 0x8003_0A0F, // buffer_store_dword v10, v15, s[12:15] offen
                0xBF81_0000, // s_endpgm
            ]);
            let table = |slot, user_data| RootParam { root: RootType::Table, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data, slot };
            let range = |kind, at, words, slot, user_data| UsedResource {
                kind,
                root: RootType::Table,
                table_offset_dwords: at,
                lower_bound: 0,
                stride: 0,
                dwords: words,
                user_data,
                slot,
            };
            NativeProgram {
                stage: HwStage::Cs,
                wave64: false,
                vgprs: 16,
                layout: vec![table(0, 0), table(1, 2)],
                used: vec![
                    range(ResourceType::Srv, 0, 8, 0, 0),
                    range(ResourceType::Uav, 8, 4, 0, 0),
                    range(ResourceType::Sampler, 0, 4, 1, 2),
                ],
                io: StageIo::Cs(ComputeIo { rsrc2: 3 << 1, threads: [32, 1, 1] }),
                code: w.into_iter().flat_map(u32::to_le_bytes).collect(),
            }
        };
        let texels: Vec<_> = (0..6)
            .flat_map(|_| (0..MIPS).flat_map(|mip| std::iter::repeat_n([f32::from(mip); 4], ((SIZE >> mip) as usize).pow(2))))
            .collect();
        let sampler = D3D12_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            MaxLOD: f32::MAX,
            MaxAnisotropy: 1,
            ..Default::default()
        };
        for (rule, narrow) in [(false, false), (true, false), (false, true), (true, true)] {
            super::TEST_QUAD_GRADS.set(rule);
            let built = crate::emit::intersect_tests::build_compute_shader(&program(narrow));
            super::TEST_QUAD_GRADS.set(false);
            let (shader, _) = built.expect("translates");
            for (name, warp) in [("WARP", true), ("hardware", false)] {
                let Ok(host) = Host::new(warp) else {
                    eprintln!("no SM 6.6 {name} device; skipped");
                    continue;
                };
                // (the narrowed program reads its lane mask as data: it declares the console's
                // wave size, which WARP's lanes do not have)
                let (root, pso) = match host.compute_pipeline(&shader) {
                    Ok(p) => p,
                    Err(e) if warp && narrow => {
                        eprintln!("{name} narrow {narrow}: no pipeline ({e}); skipped");
                        continue;
                    }
                    Err(e) => panic!("{name} rule {rule} narrow {narrow}: {e}"),
                };
                let out = host
                    .dispatch(
                        &root,
                        &pso,
                        &Dispatch {
                            roots: vec![(0, Root::Constants(vec![0; shader.user_data_dwords() as usize]))],
                            views: &[View::Cube(SIZE, MIPS, &texels), View::RawUav(32)],
                            samplers: &[sampler],
                            groups: [1, 1, 1],
                        },
                    )
                    .unwrap();
                let levels: Vec<f32> = out[0].iter().copied().map(f32::from_bits).collect();
                eprintln!("{name} rule {rule} narrow {narrow}: {levels:?}");
                for (lane, &level) in levels.iter().enumerate() {
                    let expected = if narrow && lane % 4 == 1 {
                        0.0 // (not stored)
                    } else if rule {
                        4.0
                    } else {
                        0.0
                    };
                    assert!((level - expected).abs() < 0.05, "{name} rule {rule} narrow {narrow} lane {lane}: {level}");
                }
            }
        }
    }
}
