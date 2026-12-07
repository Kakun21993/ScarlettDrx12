//! Buffer atomics through views a program picks from the view heap: typed
//! through views the host's table marks as of a 32-bit integer format, raw
//! elsewhere. (Ported from larp (larpcity), commit 4e4e005.)

use super::{lower, validator};
use crate::native::{ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource};
use crate::{io, ir, resource, structure};

const S_ENDPGM: u32 = 0xBF81_0000;

/// SOP1 `s_mov_b32 sdst, src0`.
const fn s_mov_b32(sdst: u8, src0: u8) -> u32 {
    0xBE80_0000 | (sdst as u32) << 16 | 0x03 << 8 | src0 as u32
}

/// SMEM `s_load_dwordx4 s[dst:dst+3], s[base:base+1], 0` (soffset = null).
const fn s_load_dwordx4(dst: u8, base: u8) -> [u32; 2] {
    [0x3D << 26 | 0x02 << 18 | (dst as u32) << 6 | (base as u32 >> 1), 125 << 25]
}

/// SMEM `s_load_dwordx4 s[dst:dst+3], s[base:base+1], s<soffset>`.
const fn s_load_dwordx4_at(dst: u8, base: u8, soffset: u8) -> [u32; 2] {
    [0x3D << 26 | 0x02 << 18 | (dst as u32) << 6 | (base as u32 >> 1), (soffset as u32) << 25]
}

/// VOP1 `op vdst, src0` (`src0`: 0..105 = SGPR, 256..511 = VGPR).
const fn vop1(op: u16, vdst: u8, src0: u16) -> u32 {
    0x7E00_0000 | (vdst as u32) << 17 | (op as u32) << 9 | (src0 as u32 & 0x1FF)
}

/// MUBUF `buffer_store_dword vdata, off, s[srsrc:srsrc+3], 0 offset:byte_off`.
const fn buffer_store_dword(vdata: u8, srsrc: u8, byte_off: u16) -> [u32; 2] {
    [
        0x38 << 26 | 0x1C << 18 | (byte_off as u32 & 0xFFF),
        0x80 << 24 | ((srsrc as u32 >> 2) & 0x1F) << 16 | (vdata as u32) << 8,
    ]
}

/// MUBUF `op vdata, vaddr, s[srsrc:srsrc+3], 0 [idxen] offset:byte_off`
/// (soffset the inline constant 0).
const fn mubuf(op: u8, vdata: u8, vaddr: u8, srsrc: u8, idxen: bool, byte_off: u16) -> [u32; 2] {
    [
        0x38 << 26 | (op as u32 >> 7 & 1) << 25 | (op as u32 & 0x7F) << 18 | (idxen as u32) << 13 | (byte_off as u32 & 0xFFF),
        0x80 << 24 | ((srsrc as u32 >> 2) & 0x1F) << 16 | (vdata as u32) << 8 | vaddr as u32,
    ]
}

/// MUBUF `buffer_atomic_add` (0x32) or `buffer_atomic_cmpswap` (0x31)
/// `vdata, vaddr, s[srsrc:srsrc+3], 0 [idxen]`, returning the memory's
/// value with `glc`.
const fn buffer_atomic(op: u8, vdata: u8, vaddr: u8, srsrc: u8, idxen: bool, glc: bool) -> [u32; 2] {
    let [w0, w1] = mubuf(op, vdata, vaddr, srsrc, idxen, 0);
    [w0 | (glc as u32) << 14, w1]
}

/// A one-thread console compute program: 4 dwords of root constants in
/// `s0..s3` (copied to `v1..v4`), the descriptor of a raw buffer from a
/// table (user data `s4`) in `s[8:11]`, and with `heap` the view heap's
/// address in `s6` (a `ResourceHeap` parameter; the body sets `s7`); runs
/// `body`, then stores `v0` to byte 0 of the buffer. Lowered, and validated
/// where `dxil.dll` is.
fn build_cs(body: &[u32], heap: bool) {
    let mut words = vec![s_mov_b32(5, 0x80)];
    words.extend_from_slice(&s_load_dwordx4(8, 4));
    for i in 0..4u8 {
        words.push(vop1(0x001, i + 1, u16::from(i)));
    }
    words.extend_from_slice(body);
    words.extend_from_slice(&buffer_store_dword(0, 8, 0));
    words.push(S_ENDPGM);
    let mut native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 8,
        layout: vec![
            RootParam { root: RootType::Constants, table_offset_dwords: 0, sgprs: 4, base_register: 0, user_data: 0, slot: 0 },
            RootParam { root: RootType::Table, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data: 4, slot: 1 },
        ],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 4,
            user_data: 4,
            slot: 1,
        }],
        io: StageIo::Cs(ComputeIo { rsrc2: 5 << 1, threads: [1, 1, 1] }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    if heap {
        native.layout.push(RootParam {
            root: RootType::ResourceHeap,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data: 6,
            slot: 2,
        });
        native.io = StageIo::Cs(ComputeIo { rsrc2: 8 << 1, threads: [1, 1, 1] });
    }
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resource::track");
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
    .expect("lower");
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = l.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
}

/// A buffer atomic (`op`) through a view picked from the heap, at element 1
/// of the slot in root constant 3, or at byte 0 of the table's raw view
/// (`heap` false): the `dx.op` calls and handles it emits.
fn atomic_ops(op: u8, heap: bool) -> Vec<String> {
    // s7 = 0 (the heap's high dword), v5 = 1 (the element), v0 = 7, v1 = 3.
    let mut body = vec![s_mov_b32(7, 0x80), vop1(0x001, 5, 129), vop1(0x001, 0, 135), vop1(0x001, 1, 131)];
    let srsrc = if heap {
        body.extend(s_load_dwordx4_at(12, 6, 3));
        12
    } else {
        8
    };
    body.extend(buffer_atomic(op, 0, 5, srsrc, heap, true));
    let ((), ops) = super::shader::recording(|| build_cs(&body, heap));
    ops
}

fn after<'a>(ops: &'a [String], handle: &str) -> Vec<&'a str> {
    let at = ops.iter().position(|o| o == handle).unwrap_or_else(|| panic!("no {handle} in {ops:?}"));
    ops[at + 1..].iter().map(String::as_str).collect()
}

/// An atomic through a view the program picks from the heap is a typed one
/// at the element where the host's table marks the slot's view as one of a
/// 32-bit integer format (a typed view on the host, unsigned or signed as the
/// table says), raw elsewhere; one through the table's view stays raw alone.
#[test]
fn heap_atomics_go_typed_through_integer_views_and_raw_elsewhere() {
    for (op, name) in [(0x32, "atomicBinOp.i32"), (0x31, "atomicCompareExchange.i32")] {
        let ops = atomic_ops(op, true);
        for handle in ["handle 0x100a 0x105", "handle 0x100a 0x104"] {
            let typed = after(&ops, handle);
            assert_eq!(typed.iter().find(|o| o.starts_with("atomic")), Some(&name), "{handle}: {ops:?}");
        }
        assert_eq!(ops.iter().filter(|o| *o == name).count(), 3, "two typed and a raw {name}: {ops:?}");
        assert!(ops.iter().any(|o| o == "handle 0x100b 0x0"), "the raw handle: {ops:?}");

        let ops = atomic_ops(op, false);
        assert!(!ops.iter().any(|o| o.starts_with("handle 0x100a")), "no typed handle: {ops:?}");
        assert_eq!(ops.iter().filter(|o| *o == name).count(), 1, "{ops:?}");
    }
}
