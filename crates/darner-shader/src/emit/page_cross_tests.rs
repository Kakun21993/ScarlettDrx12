//! Accesses of two or more dwords to title memory by address that cross a
//! 64 KiB page, run on the card and on WARP against a directory of three
//! copies: the two pages either side of a boundary and an output page. The
//! first page's copy is a little longer than a page, so that reading or
//! writing past its end through the first page's view (what the translator
//! did before `lower.rs` `memory_group`) gives words of that copy, not zeros,
//! and shows.
//!
//! Ported from CNF-Larp as carried by Gimzzy-Larp 2.0.0
//! (GPL-3.0-or-later), `tests/page_boundaries/dispatch.rs`, onto this
//! crate's own harness ([`super::host`]). Its other test, which reads the
//! same-page path out of `dxc -dumpbin`, is in `lower/tests.rs` as a look at
//! the lowered module instead.

use super::host::{Dispatch, Host, Root, View};
use super::{HostShader, lower, validator};
use super::{MEMORY_FAULTS, SLOT_FAULTS, SLOT_MEMORY, USER_MEMORY_BASE};
use crate::native::{ComputeIo, HwStage, NativeProgram, RootParam, RootType, StageIo};
use crate::{io, ir, resource, structure};

const PAGE_WORDS: usize = 0x4000;
const PAGE_BYTES: u64 = 0x1_0000;
/// The first page's copy: a page and a little more (see the module's note).
const VIEW_WORDS: usize = PAGE_WORDS + 16;
const OUTPUT_WORDS: usize = 16;
const OUTPUT_ADDRESS: u64 = 0x2_0000;
const UNWRITTEN: u32 = 0xCDCD_CDCD;
const STORE_BASE: u32 = 0xC000_0100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    GlobalLoad,
    GlobalStore,
    ScalarLoad,
}

/// The program: s[0:1] the address under test, s[2:3] the output's. A
/// load's dwords are stored one by one to the output (so the observation does
/// not go through the grouping under test); a store writes STORE_BASE + k.
/// Without `active` the access runs under an EXEC that holds no lane.
fn program(op: Operation, width: u8, active: bool) -> Vec<u32> {
    const NULL: u32 = 125;
    const EXEC_LO: u32 = 126;
    let v_mov = |dst: u32, src: u32| 0x7E00_0200 | dst << 17 | src;
    let s_mov = |dst: u32, src: u32| 0xBE80_0300 | dst << 16 | src;
    let global = |opcode: u32, addr: u32, data: u32, dst: u32, offset: u32| {
        [0xDC00_8000 | opcode << 18 | offset, dst << 24 | NULL << 16 | data << 8 | addr]
    };
    // global_load_dword 0x0C, x2 0x0D, x4 0x0E, x3 0x0F; stores 0x1C on.
    let vector_width = || match width {
        2 => 1,
        3 => 3,
        4 => 2,
        _ => unreachable!(),
    };
    let mut code = Vec::new();
    if op != Operation::ScalarLoad {
        code.extend([v_mov(0, 0), v_mov(1, 1)]);
    }
    if op == Operation::GlobalStore || !active {
        for k in 0..u32::from(width) {
            code.extend([v_mov(4 + k, 255), STORE_BASE + k]);
        }
    }
    if !active {
        // Keep the lanes whose address's low word is 0: none here.
        code.push(s_mov(4, EXEC_LO));
        code.push(0x7C00_0000 | 0xD2 << 17 | 128); // v_cmpx_eq_u32 0, v0
    }
    match op {
        Operation::GlobalLoad => code.extend(global(0x0C + vector_width(), 0, 0, 4, 0)),
        Operation::GlobalStore => code.extend(global(0x1C + vector_width(), 0, 4, 0, 0)),
        Operation::ScalarLoad => {
            assert!(active && matches!(width, 2 | 4 | 8 | 16));
            // s_load_dwordxN s[8:...], s[0:1], 0
            code.extend([0xF400_0000 | width.ilog2() << 18 | 8 << 6, NULL << 25]);
        }
    }
    if !active {
        code.push(s_mov(EXEC_LO, 4));
    }
    if op != Operation::GlobalStore {
        code.extend([0xBF8C_0000, v_mov(2, 2), v_mov(3, 3)]); // s_waitcnt 0
        for k in 0..u32::from(width) {
            if op == Operation::ScalarLoad {
                code.push(v_mov(4 + k, 8 + k));
            }
            code.extend(global(0x1C, 2, 4 + k, 0, 4 * k));
        }
    }
    code.push(0xBF81_0000); // s_endpgm
    code
}

fn build(op: Operation, width: u8, active: bool) -> HostShader {
    let native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 4 + u16::from(width),
        layout: vec![RootParam {
            root: RootType::Constants,
            table_offset_dwords: 0,
            sgprs: 4,
            base_register: 0,
            user_data: 0,
            slot: 0,
        }],
        used: Vec::new(),
        io: StageIo::Cs(ComputeIo {
            rsrc2: 4 << 1,
            threads: [1, 1, 1],
        }),
        code: program(op, width, active).iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("tracked");
    let io = io::raise(&p, &native).expect("io::raise");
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
    })
    .unwrap_or_else(|e| panic!("{op:?} x{width} active={active}: {e:?}"));
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = lowered.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
    HostShader {
        ray_queries: Default::default(),
        table_cbvs: Vec::new(),
        table_reads: Vec::new(),
        stage: HwStage::Cs,
        dxil: lowered.dxil,
        user_data: lowered.user_data,
        samplers: lowered.samplers,
        static_samplers: Vec::new(),
        root_cbvs: lowered.root_cbvs,
        root_srvs: lowered.root_srvs,
        root_uavs: lowered.root_uavs,
        root_indexed_views: res.root_indexed_views,
        half_views: lowered.half_views,
        half_accesses: lowered.half_accesses,
        lds_meetings: lowered.lds_meetings,
        constant_reads: lowered.constant_reads,
        slot_views: lowered.slot_views,
    }
}

#[derive(Clone, Copy, Debug)]
struct Case {
    op: Operation,
    width: u8,
    /// Dwords of the access on the first page.
    before_boundary: usize,
    boundary: u64,
    /// Whether the second page has a copy.
    resident: bool,
    active: bool,
}

impl Case {
    fn crossing(op: Operation, width: u8, before_boundary: usize, boundary: u64) -> Self {
        Self {
            op,
            width,
            before_boundary,
            boundary,
            resident: true,
            active: true,
        }
    }

    fn address(self) -> u64 {
        self.boundary - (4 * self.before_boundary) as u64
    }

    /// Page A, page B, the output, the fault notes.
    fn initial(self) -> [Vec<u32>; 4] {
        [
            (0..VIEW_WORDS as u32).map(|i| 0xA000_0000 + i).collect(),
            (0..VIEW_WORDS as u32).map(|i| 0xB000_0000 + i).collect(),
            vec![UNWRITTEN; OUTPUT_WORDS],
            vec![0; MEMORY_FAULTS as usize],
        ]
    }

    fn expected(self, mut data: [Vec<u32>; 4]) -> [Vec<u32>; 4] {
        for k in 0..usize::from(self.width) {
            let index = PAGE_WORDS - self.before_boundary + k;
            let (page, word) = (index / PAGE_WORDS, index % PAGE_WORDS);
            let mapped = page == 0 || self.resident;
            if self.active && !mapped {
                let page = (self.boundary / PAGE_BYTES) as u32;
                data[3][(page % (MEMORY_FAULTS - 1) + 1) as usize] = page;
            }
            let store = STORE_BASE + k as u32;
            match self.op {
                Operation::GlobalStore if self.active && mapped => data[page][word] = store,
                Operation::GlobalStore => (),
                _ => {
                    data[2][k] = match (self.active, mapped) {
                        (false, _) => store,
                        (true, false) => 0,
                        (true, true) => data[page][word],
                    };
                }
            }
        }
        data
    }
}

/// Runs `case` with `shader` and checks every word of the pages, the output
/// and the fault notes.
fn check(host: &Host, label: &str, shader: &HostShader, case: Case) {
    assert!(shader.root_cbvs.is_empty());
    assert_eq!(shader.root_srvs, [SLOT_MEMORY]);
    assert_eq!(shader.root_uavs, [SLOT_FAULTS]);
    let (root, pso) = host
        .compute_pipeline(shader)
        .unwrap_or_else(|e| panic!("{label}: compute pipeline: {e}"));
    // Copy 1 the page before the boundary, 2 the one after (when resident),
    // 3 the output's; the null view at heap slot 0.
    let pages = [case.boundary / PAGE_BYTES - 1, case.boundary / PAGE_BYTES, OUTPUT_ADDRESS / PAGE_BYTES];
    let mut directory = vec![0; (pages[1] as usize + 1) * 2];
    for (i, page) in pages.into_iter().enumerate() {
        if i != 1 || case.resident {
            directory[2 * page as usize] = i as u32 + 1;
        }
    }
    let args = [case.address() as u32, (case.address() >> 32) as u32, OUTPUT_ADDRESS as u32, 0];
    let mut constants = vec![0; shader.user_data_dwords() as usize];
    for u in &shader.user_data {
        constants[u.index as usize] = match u.root {
            RootType::Constants if u.slot == 0 => args[u.dword as usize],
            RootType::Other(USER_MEMORY_BASE) => 0,
            _ => panic!("unexpected user data {u:?}"),
        };
    }
    let initial = case.initial();
    fn copy(data: &[u32]) -> View<'_> {
        View::RawRange {
            data,
            first: 0,
            count: data.len() as u32,
            uav: true,
        }
    }
    let out = host
        .dispatch(&root, &pso, &Dispatch {
            roots: vec![
                (0, Root::Constants(constants)),
                (1, Root::Uav(initial[3].clone())),
                (2, Root::View { srv: true, data: directory }),
            ],
            views: &[View::RawUav(4), copy(&initial[0]), copy(&initial[1]), copy(&initial[2])],
            samplers: &[],
            groups: [1, 1, 1],
        })
        .unwrap_or_else(|e| panic!("{label}: dispatch: {e}"));
    let actual = [&out[1], &out[2], &out[3], &out[4]];
    let expected = case.expected(initial);
    for (name, i) in [("output", 2), ("page A", 0), ("page B", 1), ("fault notes", 3)] {
        for (w, (&a, &e)) in actual[i].iter().zip(&expected[i]).enumerate() {
            assert_eq!(
                a,
                e,
                "{label} {case:?} at {:#x}: {name} word {w} (got {a:#010x}, want {e:#010x})",
                case.address()
            );
        }
    }
}

/// Runs `f` on the card and on WARP, whichever is there; at least one must be.
fn on_each_device(mut f: impl FnMut(&Host, &str)) {
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut ran = 0;
    for (label, warp) in [("hardware", false), ("WARP", true)] {
        let Ok(host) = Host::new(warp) else {
            eprintln!("no SM 6.6 {label} device; skipped");
            continue;
        };
        f(&host, label);
        ran += 1;
    }
    assert!(ran > 0, "no SM 6.6 device available");
}

/// Below 4 GiB, and at 4 GiB (the next page's address carries into the
/// high word).
const BOUNDARIES: [u64; 2] = [0x40_0000, 1 << 32];
/// Dwords on the first page: all the crossing splits, and groups that end
/// on the boundary or lie wholly before it.
const BEFORE: [usize; 9] = [1, 2, 3, 4, 5, 9, 13, 16, 32];

#[test]
fn vector_loads_that_cross_a_page_read_each_dword_from_its_own_page() {
    on_each_device(|host, label| {
        for width in [2, 3, 4] {
            let shader = build(Operation::GlobalLoad, width, true);
            for boundary in BOUNDARIES {
                for before in BEFORE {
                    check(host, label, &shader, Case::crossing(Operation::GlobalLoad, width, before, boundary));
                }
            }
        }
    });
}

#[test]
fn vector_stores_that_cross_a_page_write_each_dword_to_its_own_page() {
    on_each_device(|host, label| {
        for width in [2, 3, 4] {
            let shader = build(Operation::GlobalStore, width, true);
            for boundary in BOUNDARIES {
                for before in BEFORE {
                    check(host, label, &shader, Case::crossing(Operation::GlobalStore, width, before, boundary));
                }
            }
        }
    });
}

#[test]
fn scalar_loads_that_cross_a_page_read_each_dword_from_its_own_page() {
    on_each_device(|host, label| {
        for width in [2, 4, 8, 16] {
            let shader = build(Operation::ScalarLoad, width, true);
            for boundary in BOUNDARIES {
                for before in BEFORE {
                    check(host, label, &shader, Case::crossing(Operation::ScalarLoad, width, before, boundary));
                }
            }
        }
    });
}

/// A second page without a copy: an active access notes it, reads zeros
/// and drops the stores; one under an empty EXEC does neither.
#[test]
fn a_crossing_access_to_a_page_without_a_copy_notes_it_only_when_it_runs() {
    on_each_device(|host, label| {
        for op in [Operation::GlobalLoad, Operation::GlobalStore, Operation::ScalarLoad] {
            for active in [true, false] {
                if !active && op == Operation::ScalarLoad {
                    continue;
                }
                let shader = build(op, 2, active);
                for resident in [false, true] {
                    let case = Case {
                        resident,
                        active,
                        ..Case::crossing(op, 2, 1, 1 << 32)
                    };
                    check(host, label, &shader, case);
                }
            }
        }
        for width in [3, 4] {
            let shader = build(Operation::GlobalStore, width, false);
            for resident in [true, false] {
                let case = Case {
                    resident,
                    active: false,
                    ..Case::crossing(Operation::GlobalStore, width, 1, 1 << 32)
                };
                check(host, label, &shader, case);
            }
        }
    });
}
