//! Typed buffer accesses through the classifiers' scalar unsigned view
//! (`DARNER_UINT_CLASSIFIERS`, `lower/uint_view.rs`). Ported from larp
//! (larpcity), commits ca51378 and b7a19c6.

use super::lower;
use crate::native::{ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource};
use crate::{io, ir, resource, structure};

const S_ENDPGM: u32 = 0xBF81_0000;

/// SOP1 `s_mov_b32 sdst, src0`.
const fn s_mov_b32(sdst: u8, src0: u8) -> u32 {
    0xBE80_0000 | (sdst as u32) << 16 | 0x03 << 8 | src0 as u32
}

/// SMEM `s_load_dwordx4 s[dst:dst+3], s[base:base+1], byte` (soffset = null).
const fn s_load_dwordx4(dst: u8, base: u8, byte: u32) -> [u32; 2] {
    [0x3D << 26 | 0x02 << 18 | (dst as u32) << 6 | (base as u32 >> 1), 125 << 25 | byte]
}

/// VOP1 `op vdst, src0` (`src0`: 0..105 = SGPR, 128 = 0, 256..511 = VGPR).
const fn vop1(op: u16, vdst: u8, src0: u16) -> u32 {
    0x7E00_0000 | (vdst as u32) << 17 | (op as u32) << 9 | (src0 as u32 & 0x1FF)
}

/// MUBUF `op vdata, vaddr, s[srsrc:srsrc+3], 0 [idxen] offset:byte_off`
/// (soffset the inline constant 0).
const fn mubuf(op: u8, vdata: u8, vaddr: u8, srsrc: u8, idxen: bool, byte_off: u16) -> [u32; 2] {
    [
        0x38 << 26 | (op as u32 >> 7 & 1) << 25 | (op as u32 & 0x7F) << 18 | (idxen as u32) << 13 | (byte_off as u32 & 0xFFF),
        0x80 << 24 | ((srsrc as u32 >> 2) & 0x1F) << 16 | (vdata as u32) << 8 | vaddr as u32,
    ]
}

/// MUBUF `buffer_store_format_xyzw` and `buffer_load_format_x`.
const STORE_FORMAT_XYZW: u8 = 0x07;
const LOAD_FORMAT_X: u8 = 0x00;
/// MUBUF `buffer_store_dword`.
const STORE_DWORD: u8 = 0x1C;

/// A one-thread console compute program: 4 dwords of root constants in
/// `s0..s3` (copied to `v1..v4`) and a table at user data `s4` (slot 1)
/// with a UAV range at dword 0 and one at `range` (as the classifiers' at
/// 480). It loads a typed view's descriptor from table dword `dword`, stores
/// `v1..v4` at element 0 and loads element 0 back into `v0` (format
/// accesses), then stores `v0` raw through the view at dword 0. Lowered with
/// `view` as the program's unsigned view: its typed buffer accesses.
fn typed_accesses(view: Option<(u8, u32)>, dword: u32, range: u32) -> Vec<(String, [i64; 2], Option<i64>)> {
    let mut words = vec![s_mov_b32(5, 0x80)];
    words.extend_from_slice(&s_load_dwordx4(8, 4, 0));
    for i in 0..4u8 {
        words.push(vop1(0x001, i + 1, u16::from(i)));
    }
    words.push(vop1(0x001, 5, 128)); // element 0
    words.extend_from_slice(&s_load_dwordx4(12, 4, dword * 4));
    words.extend_from_slice(&mubuf(STORE_FORMAT_XYZW, 1, 5, 12, true, 0));
    words.extend_from_slice(&mubuf(LOAD_FORMAT_X, 0, 5, 12, true, 0));
    words.extend_from_slice(&mubuf(STORE_DWORD, 0, 0, 8, false, 0));
    words.push(S_ENDPGM);
    let uav = |table_offset_dwords| UsedResource {
        kind: ResourceType::Uav,
        root: RootType::Table,
        table_offset_dwords,
        lower_bound: 0,
        stride: 0,
        dwords: 4,
        user_data: 4,
        slot: 1,
    };
    let native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 8,
        layout: vec![
            RootParam { root: RootType::Constants, table_offset_dwords: 0, sgprs: 4, base_register: 0, user_data: 0, slot: 0 },
            RootParam { root: RootType::Table, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data: 4, slot: 1 },
        ],
        used: vec![uav(0), uav(range)],
        io: StageIo::Cs(ComputeIo { rsrc2: 5 << 1, threads: [1, 1, 1] }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resource::track");
    let io = io::raise(&p, &native).expect("io::raise");
    let l = lower::uint_view::with_uint_buffer(view, || {
        lower::lower(&lower::Parts {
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
    })
    .expect("lower");
    #[cfg(windows)]
    if let Ok(mut v) = super::validator::Validator::load(super::validator::Validator::default_path().as_deref()) {
        let mut copy = l.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
    l.typed_buffer_accesses
}

/// A float typed store and load ([`typed_accesses`]): the handle a float
/// one of a typed UAV (`0x100a`, `0x409`), the store of all four channels.
fn float() -> Vec<(String, [i64; 2], Option<i64>)> {
    vec![
        ("dx.op.bufferStore.f32".to_owned(), [0x100a, 0x409], Some(15)),
        ("dx.op.bufferLoad.f32".to_owned(), [0x100a, 0x409], None),
    ]
}

/// The classifiers' view (table user data 4, dword 480) in a program that
/// has it: its load and store are unsigned through an `R32_UINT` handle
/// (`0x105`), the store with a full mask.
#[test]
fn uint_view_of_a_listed_program_is_loaded_and_stored_unsigned() {
    let accesses = typed_accesses(Some((4, 480)), 480, 480);
    assert_eq!(
        accesses,
        [
            ("dx.op.bufferStore.i32".to_owned(), [0x100a, 0x105], Some(15)),
            ("dx.op.bufferLoad.i32".to_owned(), [0x100a, 0x105], None),
        ]
    );
}

/// The same view in a program not listed (or with
/// `DARNER_UINT_CLASSIFIERS=0`): float, as before.
#[test]
fn uint_view_of_a_program_not_listed_stays_float() {
    assert_eq!(typed_accesses(None, 480, 480), float());
}

/// The neighbour in the same declared UAV range (dword 484, the range at
/// 480): not the unsigned view, float (larp b7a19c6).
#[test]
fn uint_view_neighbour_in_the_same_range_stays_float() {
    assert_eq!(typed_accesses(Some((4, 480)), 484, 480), float());
}

/// A program's container is matched by the hash the log names it by: bytes
/// that are none of the three programs get no unsigned view.
#[test]
fn uint_view_is_not_given_to_another_program() {
    lower::uint_view::note_program(b"not one of the classifiers");
    assert_eq!(lower::uint_view::noted(), None);
}
