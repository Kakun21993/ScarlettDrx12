//! Table buffers (the host's `DARNER_TABLE_BUFFERS=shader`, `lower/tablebuf.rs`):
//! a structured and a raw buffer read through a table at entries the code
//! names, resolved from card tables laid out as `docs/table-buffers.md` says,
//! run on the host GPU and WARP.

use windows::Win32::Graphics::Direct3D12::*;

use super::host::{Dispatch, Host, Root, Stride, View};
use super::{HostShader, TableBufferSites, USER_TABLE_INDEX, lower, validator};
use crate::native::{
    ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
};
use crate::{io, ir, resource, structure};

/// The null slot of the test's view heap (layout `"tbr2"`): pool views from
/// 3, piece views from 51, the twin at 115, the entry rows at 116, the shape
/// rows at 117.
const NULL: u32 = 118;

/// Reads element 1 (bytes 4..8 of it) of the structured buffer at table
/// entry 0 into s5 and bytes 4..8 of the raw buffer at entry 1 into s4, and
/// stores both through the raw UAV at entry 2 (bytes 0 and 4).
const PROGRAM: &[u32] = &[
    0xBE82_0300, // s_mov_b32 s2, s0
    0xBE83_0380, // s_mov_b32 s3, 0
    0xF408_0501, // s_load_dwordx4 s[20:23], s[2:3], 64
    0xFA00_0040,
    0xF408_0201, // s_load_dwordx4 s[8:11], s[2:3], 0
    0xFA00_0000,
    0xF408_0301, // s_load_dwordx4 s[12:15], s[2:3], 32
    0xFA00_0020,
    0x7E06_0281, // v_mov_b32 v3, 1
    0xE030_2004, // buffer_load_dword v5, v3, s[8:11], 0 idxen offset:4
    0x8002_0503,
    0xE030_0004, // buffer_load_dword v6, off, s[12:15], 0 offset:4
    0x8003_0600,
    0x7E0A_0505, // v_readfirstlane_b32 s5, v5
    0x7E08_0506, // v_readfirstlane_b32 s4, v6
    0x7E08_0204, // v_mov_b32 v4, s4
    0x7E0A_0205, // v_mov_b32 v5, s5
    0xE070_0000, // buffer_store_dword v4, off, s[20:23], 0
    0x8005_0400,
    0xE070_0004, // buffer_store_dword v5, off, s[20:23], 0 offset:4
    0x8005_0500,
    0xBF81_0000, // s_endpgm
];

/// [`PROGRAM`] with a byte load of entry 1 as well (bytes 4..5 into v7,
/// stored at byte 8 of the UAV): entry 1 then needs the host's view.
const PROGRAM_WITH_BYTE: &[u32] = &[
    0xBE82_0300, // s_mov_b32 s2, s0
    0xBE83_0380, // s_mov_b32 s3, 0
    0xF408_0501, // s_load_dwordx4 s[20:23], s[2:3], 64
    0xFA00_0040,
    0xF408_0201, // s_load_dwordx4 s[8:11], s[2:3], 0
    0xFA00_0000,
    0xF408_0301, // s_load_dwordx4 s[12:15], s[2:3], 32
    0xFA00_0020,
    0x7E06_0281, // v_mov_b32 v3, 1
    0xE030_2004, // buffer_load_dword v5, v3, s[8:11], 0 idxen offset:4
    0x8002_0503,
    0xE030_0004, // buffer_load_dword v6, off, s[12:15], 0 offset:4
    0x8003_0600,
    0xE020_0004, // buffer_load_ubyte v7, off, s[12:15], 0 offset:4
    0x8003_0700,
    0x7E0A_0505, // v_readfirstlane_b32 s5, v5
    0x7E08_0506, // v_readfirstlane_b32 s4, v6
    0x7E08_0204, // v_mov_b32 v4, s4
    0x7E0A_0205, // v_mov_b32 v5, s5
    0xE070_0000, // buffer_store_dword v4, off, s[20:23], 0
    0x8005_0400,
    0xE070_0004, // buffer_store_dword v5, off, s[20:23], 0 offset:4
    0x8005_0500,
    0xE070_0008, // buffer_store_dword v7, off, s[20:23], 0 offset:8
    0x8005_0700,
    0xBF81_0000, // s_endpgm
];

/// [`PROGRAM`] lowered with table buffers at null slot `null` (`None`: off).
fn build(null: Option<u32>) -> (HostShader, TableBufferSites) {
    build_of(PROGRAM, null)
}

/// `program` lowered with table buffers at null slot `null` (`None`: off).
fn build_of(program: &[u32], null: Option<u32>) -> (HostShader, TableBufferSites) {
    let range = |kind, table_offset_dwords, stride| UsedResource {
        kind,
        root: RootType::Table,
        table_offset_dwords,
        lower_bound: 0,
        stride,
        dwords: 4,
        user_data: 0,
        slot: 0,
    };
    let native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 32,
        layout: vec![RootParam { root: RootType::Table, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data: 0, slot: 0 }],
        used: vec![range(ResourceType::Srv, 0, 8), range(ResourceType::Srv, 8, 0), range(ResourceType::Uav, 16, 0)],
        io: StageIo::Cs(ComputeIo { rsrc2: 1 << 1, threads: [1, 1, 1] }),
        code: program.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("builds");
    let st = structure::structure(&p).expect("structures");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("tracks");
    let io = io::raise(&p, &native).expect("raises");
    super::shader::TABLE_BUFFERS_HERE.set(null);
    let lowered = lower::lower(&lower::Parts {
        native: &native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    });
    super::shader::TABLE_BUFFERS_HERE.set(None);
    let lowered = lowered.expect("lowers");
    let shader = HostShader {
        ray_queries: Default::default(),
        table_cbvs: Vec::new(),
        table_reads: lowered.table_reads,
        stage: HwStage::Cs,
        dxil: lowered.dxil,
        user_data: lowered.user_data,
        samplers: lowered.samplers,
        static_samplers: Vec::new(),
        root_cbvs: lowered.root_cbvs,
        root_srvs: lowered.root_srvs,
        root_uavs: lowered.root_uavs,
        root_indexed_views: Vec::new(),
        half_views: lowered.half_views,
        half_accesses: lowered.half_accesses,
        lds_meetings: lowered.lds_meetings,
        constant_reads: lowered.constant_reads,
        slot_views: lowered.slot_views,
    };
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        v.validate(&mut shader.dxil.clone()).expect("DXIL validation failed");
    }
    (shader, lowered.table_buffers)
}

/// The host's views: the structured buffer's element 1 at bytes 4..8 is
/// 0xa3, the raw buffer's bytes 4..8 0xb1.
const HOST_STRUCTURED: [u32; 4] = [0xa0, 0xa1, 0xa2, 0xa3];
const HOST_RAW: [u32; 4] = [0xb0, 0xb1, 0xb2, 0xb3];
/// What the host path reads: [raw, structured].
const FROM_HOST: [u32; 2] = [0xb1, 0xa3];

/// A row: DIRECT or HOST, generation, piece view slot, stride, format code,
/// first byte (or bytes added), length.
fn row(direct: bool, generation: u32, slot: u32, stride: u32, format: u32, first: u32, len: u32) -> [u32; 4] {
    if direct {
        [generation | 1 << 30, slot | stride << 8 | format << 20, first, len]
    } else {
        [generation, 2 | stride << 8 | format << 20, 0, 0]
    }
}

/// The entry row of the structured view (entry 5, generation 7: bytes 16..48
/// of piece view 0) and the shape row of the raw one (shape 3: 0x40 bytes
/// past its record's address, 16 bytes; in pool place 0 by its address).
fn rows(generation: u32, structured_len: u32, raw_direct: bool, raw_len: u32) -> ([u32; 4], [u32; 4]) {
    (row(true, generation, 0, 8, 0xfff, 16, structured_len), row(raw_direct, 0, 0, 0, 0, 0x40, raw_len))
}

/// Runs the program with title index `index` for its table and the two rows
/// `rows` gives; per adapter that ran: [raw, structured] as read.
fn run(shader: &HostShader, index: u32, (entry_row, shape_row): ([u32; 4], [u32; 4])) -> Vec<(&'static str, [u32; 2])> {
    // Piece view 0: 0xc000 + its dword number; pool view 0: 0xd000 + it.
    let piece: Vec<u32> = (0..128).map(|i| 0xc000 + i).collect();
    let pool: Vec<u32> = (0..128).map(|i| 0xd000 + i).collect();
    // The twin from title address 0x1000: the table's records at 0x1040.
    // Its first 64 bytes 0xe000 + their dword (what a view of the twin reads).
    let mut twin: [u32; 32] = std::array::from_fn(|i| if i < 16 { 0xe000 + i as u32 } else { 0 });
    twin[16..19].copy_from_slice(&[u32::from_le_bytes(*b"vVIE"), 5, 7]);
    // A placed record: shape 3, address 2^33 + 0xc0 (the pool from 2^33).
    twin[24..27].copy_from_slice(&[u32::from_le_bytes(*b"vVIE"), 0xc0, 2 << 30 | 3 << 8 | 2]);
    // The header: the pieces from 2^32, the twin, pool place 0 from 2^33
    // (0x1000 bytes, views from 64); row 5 at byte 96 + 80.
    let mut entry = [0u32; 48];
    entry[..12].copy_from_slice(&[u32::from_le_bytes(*b"tbr2"), 1 << 21, 0, 1, 0x1000, 0, 128, 64, 0, 2, 0x1000, 64]);
    entry[44..48].copy_from_slice(&entry_row);
    let mut shape = [0u32; 16];
    shape[12..16].copy_from_slice(&shape_row);
    let zeros = [0u32; 4];
    let raw = |data| View::Buffer { data, stride: Stride::Raw };
    let mut views = vec![raw(&HOST_STRUCTURED), raw(&HOST_RAW), View::RawUav(2), raw(&pool)];
    views.extend((1..48).map(|_| raw(&zeros)));
    views.push(raw(&piece));
    views.extend((1..64).map(|_| raw(&zeros)));
    views.extend([raw(&twin), raw(&entry), raw(&shape), raw(&zeros)]);
    assert_eq!(views.len() as u32, NULL + 1);
    let mut user = vec![0u32; shader.user_data_dwords().max(1) as usize];
    for u in &shader.user_data {
        user[u.index as usize] = match u.root {
            RootType::Table => 0,
            RootType::Other(USER_TABLE_INDEX) => index,
            other => panic!("{other:?}"),
        };
    }
    let clamp = D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
    let samplers = [D3D12_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
        AddressU: clamp,
        AddressV: clamp,
        AddressW: clamp,
        MaxAnisotropy: 1,
        MaxLOD: f32::MAX,
        ..Default::default()
    }];
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    for (label, warp) in [("hardware", false), ("warp", true)] {
        let Ok(host) = Host::new(warp) else { continue };
        let (root, pso) = host.compute_pipeline(shader).unwrap_or_else(|e| panic!("{label}: {e}"));
        let roots = vec![(0, Root::Constants(user.clone()))];
        let words = host
            .dispatch(&root, &pso, &Dispatch { roots, views: &views, samplers: &samplers, groups: [1, 1, 1] })
            .unwrap_or_else(|e| panic!("{label}: dispatch failed: {e}"));
        out.push((label, [words[0][0], words[0][1]]));
    }
    out
}

/// The table's title index: its first record at title address 0x1040.
const INDEX: u32 = 0x1040 / 32;

/// Off, no site is counted and no host value asked for; on, the two loads
/// are resolved (the stores are unordered), and the title index is asked.
#[test]
fn table_buffer_sites_are_counted_only_with_the_setting() {
    let (off, sites) = build(None);
    assert_eq!(sites, TableBufferSites::default());
    assert!(off.user_data.iter().all(|u| u.root == RootType::Table), "{:?}", off.user_data);
    let (on, sites) = build(Some(NULL));
    assert_eq!(sites, TableBufferSites { resolved: 2, unordered: 2, ..Default::default() });
    assert!(on.user_data.iter().any(|u| u.root == RootType::Other(USER_TABLE_INDEX)));
}

/// What the host may leave out: off, nothing said; on, entries 0 and 1
/// resolved only, the UAV at entry 2 on the host's path. A byte load of
/// entry 1 beside its resolved dword load puts entry 1 on the host's path.
#[test]
fn table_reads_say_which_entries_need_the_hosts_view() {
    use super::TableReads;
    let (off, _) = build(None);
    assert!(off.table_reads.is_empty(), "{:?}", off.table_reads);
    let (on, _) = build(Some(NULL));
    assert_eq!(on.table_reads, vec![TableReads { slot: 0, resolved: vec![0, 1], host: vec![2], computed: false }]);
    let (mixed, sites) = build_of(PROGRAM_WITH_BYTE, Some(NULL));
    assert_eq!(sites, TableBufferSites { resolved: 2, unordered: 3, other: 1, ..Default::default() });
    assert_eq!(mixed.table_reads, vec![TableReads { slot: 0, resolved: vec![0], host: vec![1, 2], computed: false }]);
}

/// (a) The title index not known: the host's views, as with the setting off.
#[test]
fn an_unknown_title_index_reads_the_hosts_views() {
    let (off, _) = build(None);
    let (on, _) = build(Some(NULL));
    for (label, got) in run(&off, INDEX, rows(7, 32, true, 16)) {
        assert_eq!(got, FROM_HOST, "{label}, off");
    }
    for (label, got) in run(&on, u32::MAX, rows(7, 32, true, 16)) {
        assert_eq!(got, FROM_HOST, "{label}");
    }
}

/// (b) Known, both rows DIRECT: the raw view through pool view 0 (its byte
/// 0x104), the structured one through piece view 0 (16 + 8 + 4 = byte 28).
#[test]
fn direct_rows_read_the_piece_and_pool_views() {
    let (on, _) = build(Some(NULL));
    for (label, got) in run(&on, INDEX, rows(7, 32, true, 16)) {
        assert_eq!(got, [0xd000 + 0x104 / 4, 0xc000 + 7], "{label}");
    }
}

/// (b2) An entry row on the heap twin's view (slot 112, host slot `N - 3`):
/// the structured view's element 1 at bytes 4..8 from its first byte 0 of the
/// twin (byte 12).
#[test]
fn a_row_on_the_twin_reads_the_twin() {
    let (on, _) = build(Some(NULL));
    let twin_row = row(true, 7, 112, 8, 0xfff, 0, 32);
    for (label, got) in run(&on, INDEX, (twin_row, row(true, 0, 0, 0, 0, 0x40, 16))) {
        assert_eq!(got, [0xd000 + 0x104 / 4, 0xe000 + 3], "{label}");
    }
    // Past the twin row's length: zeros.
    for (label, got) in run(&on, INDEX, (row(true, 7, 112, 8, 0xfff, 0, 8), row(true, 0, 0, 0, 0, 0x40, 16))) {
        assert_eq!(got[1], 0, "{label}");
    }
}

/// (c) A row of another generation, a HOST shape row: the host's views.
#[test]
fn a_host_row_or_another_generation_falls_back() {
    let (on, _) = build(Some(NULL));
    for (label, got) in run(&on, INDEX, rows(8, 32, false, 16)) {
        assert_eq!(got, FROM_HOST, "{label}");
    }
}

/// (d) Reads past a resolved view's length give zeros.
#[test]
fn a_read_past_a_resolved_view_is_zero() {
    let (on, _) = build(Some(NULL));
    for (label, got) in run(&on, INDEX, rows(7, 12, true, 4)) {
        assert_eq!(got, [0, 0], "{label}");
    }
}
