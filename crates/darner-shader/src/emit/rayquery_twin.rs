//! Twin walks of folded wave64 programs (`crate::fold`) for the `RayQuery` lift
//! (`lower::rayquery`).
//!
//! A console wave64 program translated through the folded form runs console lanes t and
//! t + 32 in host lane t: every vector instruction runs twice, under EXEC = E.lo on the
//! registers as they are (half A), then under EXEC = E.hi on their twins, VGPR v + N
//! (half B). A console traversal loop so becomes one loop holding two walks of two rays:
//! the node test `image_bvh64_intersect_ray` of half A and its twin of half B.
//!
//! Each walk is lifted on its own, as one query, from a view of the program in which the
//! other half's vector instructions are gone ([`view`]): they stand there as `s_nop`, so
//! every site and value keeps its number and the view's matches are the program's. The
//! two queries share the loop; the lowering traces A's ray, then B's, each in the lanes
//! whose half entered the loop (its EXEC dword at the loop's entry), and each query's
//! callback runs its own half's instructions only.

use std::collections::{HashMap, HashSet};

use super::{
    Bin, Callback, CallbackKind, CommitDecision, FinalizedCandidate, Fields, InstanceMask, Inst, IrIndex, LiveOutKind,
    Lower, Parts, PreboundLane, Query, Site, Stop, Term, TlasSource, TMin, V, Val, Why, pred, rq_op,
};
use super::super::super::WalkRefusal;
use crate::gfx10::{Encoding, Instruction, Operand};
use crate::ir::{EXEC, Program, Reg, Value};

thread_local! {
    /// E's SGPR while a twin half is matched in its view ([`enter`]).
    static IN_VIEW: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
}

/// Matching in a twin half's view (`twin`) until the guard drops; nothing for `None`.
pub(super) struct Entered(Option<u8>);

pub(super) fn enter(twin: Option<&Twin>) -> Entered {
    Entered(IN_VIEW.replace(twin.map(|t| t.e).or(IN_VIEW.get())))
}

impl Drop for Entered {
    fn drop(&mut self) {
        IN_VIEW.set(self.0);
    }
}

/// From `i` on in `insts`, the first instruction that is more than the fold's EXEC
/// bookkeeping (`s_mov_b32 exec_lo, E.x`, `s_mov_b32 E.x, exec_lo`, `s_or_b32 exec_lo, E.lo,
/// E.hi`) or an `s_nop` (the other half, in a view), while a twin half is matched; else `i`.
pub(super) fn skip_neutral(insts: &[Inst], mut i: usize) -> usize {
    let Some(e) = IN_VIEW.get() else { return i };
    let is_e = |op: &Operand| matches!(*op, Operand::Scalar { code, .. } if code == e || code == e + 1);
    let is_exec = |op: &Operand| matches!(*op, Operand::Scalar { code, .. } if code == EXEC);
    while let Some(inst) = insts.get(i) {
        let neutral = match (inst.name(), &inst.fields) {
            ("s_nop", _) => true,
            ("s_mov_b32", Fields::Sop { dst: Some(d), src, .. }) if src.len() == 1 => {
                (is_exec(d) && is_e(&src[0])) || (is_e(d) && is_exec(&src[0]))
            }
            ("s_or_b32", Fields::Sop { dst: Some(d), src, .. }) if src.len() == 2 => {
                is_exec(d) && is_e(&src[0]) && is_e(&src[1])
            }
            _ => false,
        };
        if !neutral {
            break;
        }
        i += 1;
    }
    i
}

/// Which console half a folded instruction runs for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Half {
    A,
    B,
}

/// One twin pair of node tests in one loop.
#[derive(Debug, Clone)]
pub(super) struct Twin {
    pub a: Site,
    pub b: Site,
    /// The program's console VGPR count: B's registers are A's plus this.
    pub n: u16,
    /// E (the console's EXEC): E.lo is SGPR `e`, E.hi `e + 1`.
    pub e: u8,
}

/// A view of the program for one half of a twin.
pub(super) struct View {
    pub prog: Program,
    pub half: Half,
    /// The sites of the other half's instructions (`s_nop` in `prog`).
    pub hidden: HashSet<Site>,
}

fn is_scalar(inst: &Inst) -> bool {
    matches!(
        inst.machine.encoding,
        Encoding::Sop1 | Encoding::Sop2 | Encoding::Sopk | Encoding::Sopc | Encoding::Sopp | Encoding::Smem
    )
}

/// The EXEC dword `inst` sets when it is `s_mov_b32 exec_lo, s<c>`.
fn exec_from(inst: &Inst) -> Option<u8> {
    if inst.name() != "s_mov_b32" {
        return None;
    }
    let Fields::Sop { dst: Some(Operand::Scalar { code, .. }), src, .. } = &inst.fields else {
        return None;
    };
    if *code != EXEC {
        return None;
    }
    match src.first() {
        Some(&Operand::Scalar { code, .. }) => Some(code),
        _ => None,
    }
}

/// The half of each vector instruction of `p` (scalar ones and the rewrite's own lane moves
/// are in neither): by its VGPRs, below `n` (A) or from `n` up to `2n` (B), else by the EXEC
/// dword its block last set (`s_mov_b32 exec_lo, E.lo` or `E.hi`).
pub(super) fn halves(p: &Program, n: u16, e: u8) -> HashMap<Site, Half> {
    let mut out = HashMap::new();
    for (b, block) in p.blocks.iter().enumerate() {
        let mut state: Option<Half> = None;
        for (i, inst) in block.insts.iter().enumerate() {
            if let Some(c) = exec_from(inst) {
                state = if c == e {
                    Some(Half::A)
                } else if c == e + 1 {
                    Some(Half::B)
                } else {
                    None
                };
                continue;
            }
            if is_scalar(inst) {
                if inst.writes.iter().any(|&(r, _)| r == Reg::S(EXEC)) {
                    state = None;
                }
                continue;
            }
            let (mut lo, mut hi, mut other) = (false, false, false);
            for &(r, _) in inst.reads.iter().chain(&inst.writes) {
                if let Reg::V(v) = r {
                    if v < n {
                        lo = true;
                    } else if v < 2 * n {
                        hi = true;
                    } else {
                        other = true;
                    }
                }
            }
            let half = match (lo, hi, other) {
                (true, false, false) => Some(Half::A),
                (false, true, false) => Some(Half::B),
                (false, false, false) => state,
                _ => None,
            };
            if let Some(h) = half {
                out.insert((b, i), h);
            }
        }
    }
    out
}

fn bvh_regs(inst: &Inst) -> Option<(u16, Vec<u16>)> {
    let Fields::Image { data, addr, .. } = &inst.fields else {
        return None;
    };
    let Operand::Vector { reg: dst, .. } = *data else {
        return None;
    };
    let mut regs = Vec::new();
    for a in addr {
        if let Operand::Vector { reg, dwords } = *a {
            regs.extend((0..dwords).map(|k| reg + u16::from(k)));
        }
    }
    Some((dst, regs))
}

/// The EXEC dword set last before `site` in its block.
fn exec_before(p: &Program, site: Site) -> Option<u8> {
    p.blocks[site.0].insts[..site.1].iter().rev().find_map(|i| {
        if let Some(c) = exec_from(i) {
            Some(Some(c))
        } else if i.writes.iter().any(|&(r, _)| r == Reg::S(EXEC)) && is_scalar(i) {
            Some(None)
        } else {
            None
        }
    })?
}

/// The twin pairs among `sites` (the program's `image_bvh64_intersect_ray`s): two in the same
/// loop (`same_loop`) whose registers differ by one count N, the second under E.hi where the
/// first is under E.lo. Only in a folded program (`lower::FOLDED`).
pub(super) fn pairs(p: &Program, sites: &[Site], same_loop: impl Fn(Site, Site) -> bool) -> Vec<Twin> {
    let mut out = Vec::new();
    if !super::super::FOLDED.get() {
        return out;
    }
    let mut used = HashSet::new();
    for (k, &a) in sites.iter().enumerate() {
        for &b in &sites[k + 1..] {
            if used.contains(&a) || used.contains(&b) {
                continue;
            }
            let (ia, ib) = (&p.blocks[a.0].insts[a.1], &p.blocks[b.0].insts[b.1]);
            let (Some((da, ra)), Some((db, rb))) = (bvh_regs(ia), bvh_regs(ib)) else {
                continue;
            };
            let (a, b, da, ra, db, rb) = if db > da { (a, b, da, ra, db, rb) } else { (b, a, db, rb, da, ra) };
            let n = db - da;
            if n == 0 || ra.len() != rb.len() || ra.iter().zip(&rb).any(|(x, y)| y.checked_sub(*x) != Some(n)) {
                continue;
            }
            let (Some(ea), Some(eb)) = (exec_before(p, a), exec_before(p, b)) else {
                continue;
            };
            if eb != ea + 1 || !same_loop(a, b) {
                continue;
            }
            used.insert(a);
            used.insert(b);
            out.push(Twin { a, b, n, e: ea });
        }
    }
    out
}

/// `p` with the vector instructions of the half other than `half` made `s_nop`s (no reads,
/// no writes), at the same sites.
pub(super) fn view(p: &Program, twin: &Twin, half: Half) -> View {
    let halves = halves(p, twin.n, twin.e);
    let mut prog = p.clone();
    let mut hidden = HashSet::new();
    for (&site, &h) in &halves {
        if h == half {
            continue;
        }
        let inst = &mut prog.blocks[site.0].insts[site.1];
        let offset = inst.machine.offset;
        *inst = Inst {
            machine: Instruction::new(offset, Encoding::Sopp, 0, vec![0xBF80_0000]),
            fields: Fields::Sopp { imm: 0 },
            reads: Vec::new(),
            writes: Vec::new(),
        };
        hidden.insert(site);
    }
    View { prog, half, hidden }
}

/// Whether value `v` (written to `reg`) belongs to the other half's registers than `half`.
pub(super) fn others_reg(reg: Reg, n: u16, half: Half) -> bool {
    match (reg, half) {
        (Reg::V(r), Half::A) => (n..2 * n).contains(&r),
        (Reg::V(r), Half::B) => r < n,
        _ => false,
    }
}

/// (`DARNER_HW_RT_TWIN_DUMP=1`) The loop of a twin as text: each instruction with its half.
pub(super) fn dump(p: &Program, twin: &Twin, loop_blocks: &HashSet<usize>, header: usize) {
    let halves = halves(p, twin.n, twin.e);
    let mut blocks: Vec<usize> = loop_blocks.iter().copied().collect();
    blocks.sort_unstable();
    eprintln!("TWIN a={:?} b={:?} n={} e={} header=B{header}", twin.a, twin.b, twin.n, twin.e);
    for b in blocks {
        let blk = &p.blocks[b];
        eprintln!("  B{b} preds {:?} exit {:?}", blk.preds, blk.exit);
        for phi in &blk.phis {
            eprintln!("    phi {:?} {:?} <- {:?}", phi.value, phi.reg, phi.args);
        }
        for (i, inst) in blk.insts.iter().enumerate() {
            let h = match halves.get(&(b, i)) {
                Some(Half::A) => "A",
                Some(Half::B) => "B",
                None => "-",
            };
            let w: Vec<String> = inst.writes.iter().map(|(r, v)| format!("{r:?}={v:?}")).collect();
            eprintln!("    {i:3} {h} {:#06x} {:<50} W{w:?}", inst.machine.offset, inst.machine.text(false));
        }
    }
}

/// `parts` with the program `p` (a view of its own).
pub(super) fn parts_with<'a>(parts: &Parts<'a>, p: &'a Program) -> Parts<'a> {
    Parts {
        native: parts.native,
        p,
        st: parts.st,
        io: parts.io,
        res: parts.res,
        inputs: parts.inputs.clone(),
        outputs: parts.outputs.clone(),
        prims: parts.prims.clone(),
        mesh_stride: parts.mesh_stride,
    }
}

/// For the second half of a twin (view `2k + 1`): the loop of the first half's candidate, which
/// it shares.
pub(super) fn partner_blocks<C>(
    view: Option<usize>,
    candidates: &[C],
    of: impl Fn(&C) -> (Option<usize>, &HashSet<usize>),
) -> Option<HashSet<usize>> {
    let k = view?;
    if k % 2 == 0 {
        return None;
    }
    candidates.iter().map(&of).find(|(v, _)| *v == Some(k - 1)).map(|(_, b)| b.clone())
}

/// The lane mask a half walks in: its EXEC dword (E.lo, E.hi) where the loop is entered, as
/// the structurisation knows it.
pub(super) fn entry_mask(
    parts: &Parts<'_>,
    ir: &IrIndex<'_>,
    twin: &Twin,
    half: Half,
    header: usize,
    loop_blocks: &HashSet<usize>,
) -> Result<Value, String> {
    let reg = Reg::S(if half == Half::A { twin.e } else { twin.e + 1 });
    let phi = parts.p.blocks[header]
        .phis
        .iter()
        .find(|phi| phi.reg == reg)
        .ok_or("twin: no EXEC dword phi at the loop header")?;
    let entry = ir
        .header_phi_entry_val(phi.value, loop_blocks)
        .filter(|&v| v != phi.value)
        .ok_or("twin: the EXEC dword enters the loop from more than one place")?;
    if !parts.st.masks.contains_key(&entry) {
        return Err("twin: the EXEC dword at the loop's entry is no tracked lane mask".to_owned());
    }
    Ok(entry)
}

/// What the lowering needs of a half of a twin walk.
#[derive(Debug, Clone)]
pub(crate) struct TwinQuery {
    #[allow(dead_code)]
    pub half: Half,
    #[allow(dead_code)]
    pub n: u16,
    #[allow(dead_code)]
    pub e: u8,
    /// The other half's instructions: never lowered in this query's callback.
    pub hidden: HashSet<Site>,
}

pub(super) fn query(view: &View, twin: &Twin) -> TwinQuery {
    TwinQuery { half: view.half, n: twin.n, e: twin.e, hidden: view.hidden.clone() }
}

#[allow(dead_code)]
impl TwinQuery {
    /// Whether a lane mask held in SGPR `c` is the other half's: a console wave64 mask lies
    /// in an aligned pair, lanes 0..31 in the even SGPR, 32..63 in the odd one.
    pub(super) fn others_mask_reg(&self, c: u8) -> bool {
        if c == EXEC || c == EXEC + 1 {
            return false;
        }
        match self.half {
            Half::A => c % 2 == 1,
            Half::B => c % 2 == 0,
        }
    }

    /// Whether a phi of `reg` is the other half's data (its VGPRs).
    pub(super) fn others_reg(&self, reg: Reg) -> bool {
        others_reg(reg, self.n, self.half)
    }
}

/// After the candidates' live-outs are found ([`super::finalize_candidate`]): a twin walk whose
/// halves are not both lifted is not lifted; and every value the loop leaves is bound by one of
/// the two queries, the one of the half whose registers hold it (else the one that knows it as
/// more than dead). Returns whether a candidate was dropped.
pub(super) fn settle(
    p: &Program,
    twins: &[Twin],
    cand_views: &[Option<usize>],
    callbacks: &[Option<CallbackKind>],
    active: &mut [bool],
    finals: &mut [Option<FinalizedCandidate>],
    reasons: &mut [Option<(WalkRefusal, String)>],
) -> bool {
    let mut dropped = false;
    let reg_of = || {
        let mut m: HashMap<Value, Reg> = HashMap::new();
        for b in &p.blocks {
            for phi in &b.phis {
                m.insert(phi.value, phi.reg);
            }
            for i in &b.insts {
                for &(r, v) in &i.writes {
                    m.insert(v, r);
                }
            }
        }
        m
    };
    let mut regs: Option<HashMap<Value, Reg>> = None;
    for (k, t) in twins.iter().enumerate() {
        let ia = cand_views.iter().position(|&v| v == Some(2 * k));
        let ib = cand_views.iter().position(|&v| v == Some(2 * k + 1));
        let on = |i: Option<usize>| i.is_some_and(|i| active[i]);
        match (ia, ib) {
            _ if on(ia) && on(ib) => {}
            _ if !on(ia) && !on(ib) => continue,
            _ => {
                let (alive, gone) = if on(ia) { (ia, ib) } else { (ib, ia) };
                let alive = alive.expect("active");
                let (code, why) = gone
                    .and_then(|g| reasons[g].clone())
                    .unwrap_or_else(|| (WalkRefusal::Unpaired, "not a walk the lift knows".to_owned()));
                active[alive] = false;
                finals[alive] = None;
                reasons[alive] = Some((code, format!("twin: the other half is not lifted ({why})")));
                dropped = true;
                continue;
            }
        }
        let (ia, ib) = (ia.expect("a"), ib.expect("b"));
        // (both halves run the callback's blocks in one loop, `Lower::emit_twin_ray_queries`)
        let same = match (&callbacks[ia], &callbacks[ib]) {
            (None, None) => None,
            (Some(CallbackKind::Blocks { blocks: a, merge_block: ma }), Some(CallbackKind::Blocks { blocks: b, merge_block: mb })) => {
                (a != b || ma != mb).then_some("twin: the halves' callbacks are not the same blocks")
            }
            _ => Some("twin: a callback other than blocks, or in one half only"),
        };
        if let Some(why) = same {
            for i in [ia, ib] {
                active[i] = false;
                finals[i] = None;
                reasons[i] = Some((WalkRefusal::Callback, why.to_owned()));
            }
            dropped = true;
            continue;
        }
        let (Some(fa), Some(fb)) = (&finals[ia], &finals[ib]) else { continue };
        // (`DARNER_HW_RT_CAP=1` pass counters are counted by the one-query lift only)
        let counted = |f: &FinalizedCandidate| {
            f.live_outs.iter().any(|&(_, k, _)| matches!(k, LiveOutKind::PassCount(_) | LiveOutKind::PassFlag(..)))
        };
        if counted(fa) || counted(fb) {
            for i in [ia, ib] {
                active[i] = false;
                finals[i] = None;
                reasons[i] = Some((WalkRefusal::LiveOut, "twin: a pass counter leaves the walk".to_owned()));
            }
            dropped = true;
            continue;
        }
        let regs = regs.get_or_insert_with(reg_of);
        let owner = |v: Value| match regs.get(&v) {
            Some(&r) if others_reg(r, t.n, Half::B) => Some(Half::A),
            Some(&r) if others_reg(r, t.n, Half::A) => Some(Half::B),
            _ => None,
        };
        let a: HashMap<Value, LiveOutKind> = fa.live_outs.iter().map(|&(v, k, _)| (v, k)).collect();
        let b: HashMap<Value, LiveOutKind> = fb.live_outs.iter().map(|&(v, k, _)| (v, k)).collect();
        let dead = |k: &LiveOutKind| matches!(k, LiveOutKind::DeadZero);
        // (which query keeps each value both know)
        let mut keep_a: HashSet<Value> = HashSet::new();
        let mut keep_b: HashSet<Value> = HashSet::new();
        let mut conflict = None;
        for (&v, ka) in &a {
            match b.get(&v) {
                None => {
                    keep_a.insert(v);
                }
                Some(kb) => match owner(v) {
                    Some(Half::A) => {
                        keep_a.insert(v);
                    }
                    Some(Half::B) => {
                        keep_b.insert(v);
                    }
                    None => match (dead(ka), dead(kb)) {
                        (_, true) => {
                            keep_a.insert(v);
                        }
                        (true, false) => {
                            keep_b.insert(v);
                        }
                        (false, false) => conflict = Some(v),
                    },
                },
            }
        }
        for &v in b.keys() {
            if !a.contains_key(&v) {
                keep_b.insert(v);
            }
        }
        if let Some(v) = conflict {
            for i in [ia, ib] {
                active[i] = false;
                finals[i] = None;
                reasons[i] = Some((WalkRefusal::LiveOut, format!("twin: both halves bind the shared value {v:?}")));
            }
            dropped = true;
            continue;
        }
        if let Some(f) = finals[ia].as_mut() {
            f.live_outs.retain(|(v, _, _)| keep_a.contains(v));
        }
        if let Some(f) = finals[ib].as_mut() {
            f.live_outs.retain(|(v, _, _)| keep_b.contains(v));
        }
    }
    dropped
}

// ---------------------------------------------------------------------------
// Both halves with a candidate callback: one loop proceeds the two queries
// ---------------------------------------------------------------------------

/// One half's query while [`Lower::emit_twin_ray_queries`] runs.
struct Side {
    rq: V,
    /// The lanes whose half entered the loop.
    active: V,
    acc_inits: Vec<V>,
    live_inits: Vec<V>,
}

/// One half's candidate, read where its query has a triangle candidate (else zero).
struct Candidate {
    is: V,
    t: V,
    ff: V,
    ff_i: V,
    u: V,
    v: V,
    old_t: V,
    sentinel: V,
    old_u: V,
    old_v: V,
    old_ff_i: V,
}

impl Lower<'_> {
    /// Values computed in a block of their own that only lanes with `cond` run: each value
    /// where `cond` holds, else zero. `make` runs in the guarded block.
    fn guarded_values(&mut self, cond: V, make: impl FnOnce(&mut Self, usize) -> Vec<V>) -> Vec<V> {
        let from = self.cur;
        let run = self.s.m.new_block();
        let join = self.s.m.new_block();
        self.s.m.terminate(from, Term::CondBr(cond, run, join));
        self.cur = run;
        let made = make(self, run);
        let end = self.cur;
        self.s.m.terminate(end, Term::Br(join));
        self.cur = join;
        let i32t = self.s.t.i32;
        let zero = self.s.m.i32(0);
        made.into_iter()
            .map(|v| {
                let phi = self.s.m.phi(join, i32t);
                self.s.m.set_phi(phi, vec![(v, end), (zero, from)]);
                phi
            })
            .collect()
    }

    /// One half's query: the handle, the structure, the ray, traced where the half entered
    /// the loop.
    fn twin_side(&mut self, q: &Query, qidx: usize, fail: &impl Fn(Why) -> Stop, header_block: usize) -> Result<Side, Stop> {
        let rq = self.s.allocate_ray_query(self.s.entry, q.const_ray_flags);
        self.rq_handles.insert(qidx, rq);
        let tlas_handle = match q.tlas {
            TlasSource::RootTable { tlas_slot, .. } => self.s.root_tlas_handle(tlas_slot),
            TlasSource::Heap { const_off, dynamic } => {
                let c = self.cur;
                let mut byte = self.s.m.i32(const_off);
                if let Some(dv) = dynamic {
                    let d = self.i32_of(dv).map_err(fail)?;
                    byte = self.s.m.bin(c, Bin::Add, byte, d);
                }
                let k5 = self.s.m.i32(5);
                let idx = self.s.m.bin(c, Bin::LShr, byte, k5);
                self.s.heap_handle(c, idx, false, false, (16, 0))
            }
        };
        let mut origin = [rq; 3];
        let mut dir = [rq; 3];
        for c in 0..3 {
            let ov = self.i32_of(q.origin_vals[c]).map_err(fail)?;
            let dv = self.i32_of(q.dir_vals[c]).map_err(fail)?;
            origin[c] = self.as_float(ov);
            dir[c] = self.as_float(dv);
        }
        let tmax_i32 = self.i32_of(q.tmax_val).map_err(fail)?;
        let tmax = self.as_float(tmax_i32);
        let tmin = match q.tmin {
            TMin::Zero => self.s.m.f32(0.0f32.to_bits()),
            TMin::Value(v) => {
                let tv = self.i32_of(v).map_err(fail)?;
                self.as_float(tv)
            }
        };
        let at = self.cur;
        let instance_mask = match q.instance_mask {
            InstanceMask::Const(m) => self.s.m.i32(u32::from(m)),
            InstanceMask::Value(v) => {
                let mv = self.i32_of(v).map_err(fail)?;
                let kff = self.s.m.i32(0xFF);
                self.s.m.bin(at, Bin::And, mv, kff)
            }
            InstanceMask::ValueShr24(v) => {
                let mv = self.i32_of(v).map_err(fail)?;
                let k24 = self.s.m.i32(24);
                self.s.m.bin(at, Bin::LShr, mv, k24)
            }
        };
        let mut acc_inits = Vec::with_capacity(q.accumulators.len());
        for acc in &q.accumulators {
            acc_inits.push(self.i32_of(acc.header_phi).map_err(fail)?);
        }
        let zero = self.s.m.i32(0);
        let mut live_inits = Vec::with_capacity(q.live_outs.len());
        for &(_, kind, init_phi) in &q.live_outs {
            live_inits.push(match kind {
                LiveOutKind::IterOverflowZero | LiveOutKind::DeadZero => zero,
                LiveOutKind::Accumulator(ai) => acc_inits[ai],
                LiveOutKind::CommittedRayT => tmax_i32,
                LiveOutKind::EntryValue(hp) => self.i32_of(hp).map_err(fail)?,
                _ => init_phi.and_then(|hp| self.i32_of(hp).ok()).unwrap_or(zero),
            });
        }
        // (the lanes whose half entered the loop: its EXEC dword there, `entry_mask`)
        let mask_v = q.active_mask.ok_or_else(|| fail("twin: a half without its lanes"))?;
        let &b_node = self.x.st.masks.get(&mask_v).ok_or_else(|| fail("twin: a half's lanes untracked"))?;
        let needed = self.x.st.bools.meet_seen(
            &[(self.x.st.reach[header_block], true), (b_node, false)],
            &mut crate::structure::Meets::default(),
        );
        let active = if needed { self.boolean(b_node, at).map_err(fail)? } else { self.s.m.bool(true) };
        let dyn_flags = match q.dyn_ray_flags {
            Some(df) => self.i32_of(df).map_err(fail)?,
            None => self.s.m.i32(0),
        };
        let at = self.cur;
        let trace = self.s.m.new_block();
        let next = self.s.m.new_block();
        self.s.m.terminate(at, Term::CondBr(active, trace, next));
        self.s.ray_query_trace_inline(trace, rq, tlas_handle, dyn_flags, instance_mask, origin, tmin, dir, tmax);
        self.s.m.terminate(trace, Term::Br(next));
        self.cur = next;
        Ok(Side { rq, active, acc_inits, live_inits })
    }

    /// One half's candidate where `cond` (its query has a triangle candidate).
    fn twin_candidate(&mut self, rq: V, cond: V) -> Candidate {
        let v = self.guarded_values(cond, |l, b| {
            let t_f = l.s.ray_query_state_f32(b, rq, rq_op::CANDIDATE_TRIANGLE_RAY_T);
            let t = l.as_int(t_f);
            let ff_b = l.s.ray_query_state_i1(b, rq, rq_op::CANDIDATE_TRIANGLE_FRONT_FACE);
            let k1 = l.s.m.i32(1);
            let k0 = l.s.m.i32(0);
            let ff = l.s.m.select(b, ff_b, k1, k0);
            let u_f = l.s.ray_query_state_vec_f32(b, rq, rq_op::CANDIDATE_TRIANGLE_BARYCENTRICS, 0);
            let u = l.as_int(u_f);
            let v_f = l.s.ray_query_state_vec_f32(b, rq, rq_op::CANDIDATE_TRIANGLE_BARYCENTRICS, 1);
            let v = l.as_int(v_f);
            let ot_f = l.s.ray_query_state_f32(b, rq, rq_op::COMMITTED_RAY_T);
            let old_t = l.as_int(ot_f);
            let st_i = l.s.ray_query_state_i32(b, rq, rq_op::COMMITTED_STATUS);
            let hit = l.s.m.cmp(b, pred::EQ, st_i, k1);
            let k8 = l.s.m.i32(8);
            let sentinel = l.s.m.select(b, hit, k8, k0);
            let ou_f = l.s.ray_query_state_vec_f32(b, rq, rq_op::COMMITTED_TRIANGLE_BARYCENTRICS, 0);
            let old_u = l.as_int(ou_f);
            let ov_f = l.s.ray_query_state_vec_f32(b, rq, rq_op::COMMITTED_TRIANGLE_BARYCENTRICS, 1);
            let old_v = l.as_int(ov_f);
            let off_b = l.s.ray_query_state_i1(b, rq, rq_op::COMMITTED_TRIANGLE_FRONT_FACE);
            let old_ff = l.s.m.select(b, off_b, k1, k0);
            vec![t, ff, u, v, old_t, sentinel, old_u, old_v, old_ff]
        });
        let c = self.cur;
        let k0 = self.s.m.i32(0);
        let ff = self.s.m.cmp(c, pred::NE, v[1], k0);
        let k_fe = self.s.m.i32(0xfe);
        let k_ff = self.s.m.i32(0xff);
        let ff_i = self.s.m.select(c, ff, k_fe, k_ff);
        let off = self.s.m.cmp(c, pred::NE, v[8], k0);
        let old_ff_i = self.s.m.select(c, off, k_fe, k_ff);
        Candidate {
            is: cond,
            t: v[0],
            ff,
            ff_i,
            u: v[2],
            v: v[3],
            old_t: v[4],
            sentinel: v[5],
            old_u: v[6],
            old_v: v[7],
            old_ff_i,
        }
    }

    /// Binds one half's callback inputs ([`Callback`]) to its candidate.
    fn twin_bind_candidate(&mut self, cb: &Callback, q: &Query, c: &Candidate, acc_phis: &[V]) {
        let zero = self.s.m.i32(0);
        let at = self.cur;
        self.vals.insert(cb.cand_t, Val::I32(c.t));
        if let Some(ff_v) = cb.cand_ff {
            self.vals.insert(ff_v, Val::I32(c.ff_i));
        }
        if let Some(inv_v) = cb.cand_inv_d {
            let pos1 = self.s.m.i32(1.0f32.to_bits());
            let neg1 = self.s.m.i32((-1.0f32).to_bits());
            let synth = self.s.m.select(at, c.ff, pos1, neg1);
            self.vals.insert(inv_v, Val::I32(synth));
        }
        if let Some(u_v) = cb.cand_u {
            self.vals.insert(u_v, Val::I32(c.u));
        }
        if let Some(v_v) = cb.cand_v {
            self.vals.insert(v_v, Val::I32(c.v));
        }
        let k8 = self.s.m.i32(8);
        for &v in &cb.cand_tris {
            self.vals.insert(v, Val::I32(k8));
        }
        for &v in &cb.cand_insts {
            self.vals.insert(v, Val::I32(k8));
        }
        for &v in &cb.cand_flags {
            self.vals.insert(v, Val::I32(zero));
        }
        self.vals.insert(cb.committed_t_old, Val::I32(c.old_t));
        for v in [cb.committed_tri_old, cb.committed_inst_old].into_iter().flatten() {
            self.vals.insert(v, Val::I32(c.sentinel));
        }
        if let Some(v) = cb.committed_u_old {
            self.vals.insert(v, Val::I32(c.old_u));
        }
        if let Some(v) = cb.committed_v_old {
            self.vals.insert(v, Val::I32(c.old_v));
        }
        if let Some(v) = cb.committed_ff_old {
            self.vals.insert(v, Val::I32(c.old_ff_i));
        }
        for &(rv, src_v) in &cb.forwarded_in_loop_vals {
            if !self.vals.contains_key(&rv)
                && let Ok(v) = self.get(src_v)
            {
                self.vals.insert(rv, v);
            }
        }
        for (acc, &ap) in q.accumulators.iter().zip(acc_phis) {
            self.vals.insert(acc.header_phi, Val::I32(ap));
            for &v in &acc.in_loop_vals {
                self.vals.insert(v, Val::I32(ap));
            }
        }
        for &old_v in &cb.dead_old_dsts {
            self.vals.entry(old_v).or_insert(Val::I32(zero));
        }
    }

    /// A twin walk whose halves both run a candidate callback (`twin`): both rays traced (each
    /// in its half's lanes), then one loop proceeds both queries and runs the callback's
    /// blocks once for the two candidates, as the console's folded loop does: lanes 0..31 of
    /// the callback (its EXEC dword E.lo) are those with a candidate of A's query, lanes
    /// 32..63 (E.hi) those with one of B's. Each half commits its own candidate.
    pub(super) fn emit_twin_ray_queries(&mut self, header_block: usize, qa: usize, qb: usize) -> Result<(), Stop> {
        let qs = [self.rq.query_list[qa].clone(), self.rq.query_list[qb].clone()];
        let offset = self.x.p.blocks[header_block].offset;
        let fail = move |w: Why| Stop::Fail(crate::ShaderError::Unsupported { offset, what: w });
        let p = self.x.p;
        let (Some(cba), Some(cbb)) = (qs[0].callback.clone(), qs[1].callback.clone()) else {
            return Err(fail("twin: a callback walk without its callbacks"));
        };
        let (CallbackKind::Blocks { blocks, merge_block }, CallbackKind::Blocks { blocks: blocks_b, merge_block: merge_b }) =
            (&cba.kind, &cbb.kind)
        else {
            return Err(fail("twin: an inline callback"));
        };
        if blocks != blocks_b || merge_block != merge_b {
            return Err(fail("twin: the halves' callbacks are not the same blocks"));
        }
        let (blocks, merge_block) = (blocks.clone(), *merge_block);
        if qs.iter().any(|q| q.live_outs.iter().any(|&(_, k, _)| matches!(k, LiveOutKind::PassCount(_) | LiveOutKind::PassFlag(..)))) {
            return Err(fail("twin: a pass counter leaves the walk"));
        }

        // 1. The header's phis from the loop's entry (as `emit_ray_query_at`).
        if qs[0].entry_preds.len() != 1 {
            return Err(fail("twin: a walk entered from more than one place"));
        }
        let ep = qs[0].entry_preds[0];
        let ep_idx = p.blocks[header_block].preds.iter().position(|&x| x == ep).expect("entry");
        for phi in &p.blocks[header_block].phis {
            if matches!(phi.reg, Reg::S(c) if c == EXEC || c == EXEC + 1) {
                continue;
            }
            let val = match self.get(phi.args[ep_idx]) {
                Ok(v) => v,
                Err(w) => Val::Missing(w),
            };
            self.vals.insert(phi.value, val);
        }

        // 2. Both rays, each traced in its half's lanes.
        let sa = self.twin_side(&qs[0], qa, &fail, header_block)?;
        let sb = self.twin_side(&qs[1], qb, &fail, header_block)?;
        let sides = [sa, sb];
        let i1 = self.s.t.i1;
        let i32t = self.s.t.i32;
        let f = self.s.m.bool(false);

        // 3. The loop: each query proceeds while it has more.
        let pre = self.cur;
        let hdr = self.s.m.new_block();
        self.s.m.terminate(pre, Term::Br(hdr));
        let live_phis = [self.s.m.phi(hdr, i1), self.s.m.phi(hdr, i1)];
        let mut acc_phis: Vec<Vec<V>> = Vec::new();
        for q in &qs {
            acc_phis.push(q.accumulators.iter().map(|_| self.s.m.phi(hdr, i32t)).collect());
        }
        self.cur = hdr;
        let mut more = [f, f];
        for k in 0..2 {
            let from = self.cur;
            let run = self.s.m.new_block();
            let join = self.s.m.new_block();
            self.s.m.terminate(from, Term::CondBr(live_phis[k], run, join));
            let got = self.s.ray_query_proceed(run, sides[k].rq);
            self.s.m.terminate(run, Term::Br(join));
            let phi = self.s.m.phi(join, i1);
            self.s.m.set_phi(phi, vec![(got, run), (f, from)]);
            more[k] = phi;
            self.cur = join;
        }
        let any = self.s.m.bin(self.cur, Bin::Or, more[0], more[1]);
        let body = self.s.m.new_block();
        let done = self.s.m.new_block();
        self.s.m.terminate(self.cur, Term::CondBr(any, body, done));

        // 4. Which half has a triangle candidate.
        self.cur = body;
        let mut is_tri = [f, f];
        for k in 0..2 {
            let rq = sides[k].rq;
            let v = self.guarded_values(more[k], |l, b| {
                let ctype = l.s.ray_query_state_i32(b, rq, rq_op::CANDIDATE_TYPE);
                let k0 = l.s.m.i32(0);
                let is = l.s.m.cmp(b, pred::EQ, ctype, k0);
                let one = l.s.m.i32(1);
                vec![l.s.m.select(b, is, one, k0)]
            });
            let k0 = self.s.m.i32(0);
            is_tri[k] = self.s.m.cmp(self.cur, pred::NE, v[0], k0);
        }
        let any_tri = self.s.m.bin(self.cur, Bin::Or, is_tri[0], is_tri[1]);
        let cb_body = self.s.m.new_block();
        let latch = self.s.m.new_block();
        let no_tri = self.cur;
        self.s.m.terminate(no_tri, Term::CondBr(any_tri, cb_body, latch));

        // 5. The candidates and what the callback reads of them, per half.
        self.cur = cb_body;
        let cand = [self.twin_candidate(sides[0].rq, is_tri[0]), self.twin_candidate(sides[1].rq, is_tri[1])];
        let cbs = [&cba, &cbb];
        for k in 0..2 {
            self.twin_bind_candidate(cbs[k], &qs[k], &cand[k], &acc_phis[k]);
        }
        // The lane bits the skipped walk set before the callback: each half's own (as its
        // query found them), in the lanes with its candidate.
        let at = self.cur;
        let tq = [qs[0].twin.clone().expect("twin"), qs[1].twin.clone().expect("twin")];
        let defs = def_sites(p);
        let mut lanes: HashMap<Value, V> = HashMap::new();
        for k in 0..2 {
            for &(lv, kind) in &cbs[k].prebound_lanes {
                if defs.get(&lv).is_some_and(|s| tq[k].hidden.contains(s)) {
                    continue;
                }
                let bit = match kind {
                    PreboundLane::Const(true) => cand[k].is,
                    PreboundLane::Const(false) => f,
                    PreboundLane::CandFrontFace => self.s.m.bin(at, Bin::And, cand[k].ff, cand[k].is),
                };
                lanes.insert(lv, bit);
            }
        }
        for (lv, bit) in lanes {
            self.lane_bits.insert(lv, bit);
        }
        // Joins of lane masks the skipped walk set: a console mask's even dword holds half A's
        // lanes, the odd one half B's.
        let phi_regs: HashMap<Value, Reg> =
            p.blocks.iter().flat_map(|b| b.phis.iter()).map(|ph| (ph.value, ph.reg)).collect();
        let mut joins: HashMap<Value, V> = HashMap::new();
        for k in 0..2 {
            for &pid in &cbs[k].prebound_mask_phis {
                let bit = match phi_regs.get(&pid) {
                    Some(&Reg::S(c)) if c == EXEC || c == EXEC + 1 => self.s.m.bin(at, Bin::Or, cand[0].is, cand[1].is),
                    Some(&Reg::S(c)) if c % 2 == 0 => cand[0].is,
                    Some(&Reg::S(_)) => cand[1].is,
                    _ => return Err(fail("twin: a lane-mask join of no SGPR")),
                };
                joins.insert(pid, bit);
            }
        }
        for (pid, bit) in joins {
            self.mask_phis.insert(pid, bit);
        }

        // 6. The callback's blocks, once for both halves (as `emit_ray_query_at`).
        let cb_commit_blk = self.s.m.new_block();
        let saved_merge = self.block[merge_block];
        self.block[merge_block] = Some(cb_commit_blk);
        let cb_set: HashSet<usize> = blocks.iter().copied().collect();
        for &b in &blocks {
            let is_hdr = p.blocks[b].preds.iter().any(|&pr| cb_set.contains(&pr) && self.rpo[b] <= self.rpo[pr]);
            if is_hdr {
                let blk = self.block[b].expect("reachable");
                let phi = self.s.m.phi(blk, i32t);
                self.counters.insert(b, (phi, Vec::new()));
            }
        }
        let cb_entry_dxil = self.block[blocks[0]].expect("reachable");
        let into = self.cur;
        self.enter_loop(header_block, blocks[0], into);
        self.s.m.terminate(into, Term::Br(cb_entry_dxil));
        for &b in &blocks {
            self.cur = self.block[b].expect("reachable");
            self.cur_ir = b;
            for (pi, phi) in p.blocks[b].phis.iter().enumerate() {
                let val = match phi.reg {
                    Reg::S(c) if c == EXEC || c == EXEC + 1 => Val::Missing("a lane mask"),
                    _ if self.bad.contains_key(&phi.value) => Val::Missing(self.bad[&phi.value]),
                    Reg::Scc => {
                        let v = self.s.m.phi(self.cur, i1);
                        self.data_phis.push((v, b, pi));
                        Val::Bit(v)
                    }
                    _ => {
                        let v = self.s.m.phi(self.cur, i32t);
                        self.data_phis.push((v, b, pi));
                        Val::I32(v)
                    }
                };
                self.vals.insert(phi.value, val);
            }
            self.lds_run = None;
            let mut i = 0;
            while i < p.blocks[b].insts.len() {
                self.inst(b, i)?;
                if let Some(end) = self.sections.get(&b).and_then(|s| s.get(&i)).map(|s| s.end) {
                    self.flush_block_marks();
                    for j in i + 1..end {
                        if super::super::whole_wave_side_effect(&p.blocks[b].insts[j]) {
                            return Err(fail("a side effect in a whole-wave section"));
                        }
                        self.section_inst(b, j, i);
                    }
                    i = end;
                    continue;
                }
                i += 1;
            }
            self.flush_block_marks();
            self.exit(b)?;
            self.tail[b] = Some(self.cur);
        }
        self.block[merge_block] = saved_merge;

        // 7. Each half commits its own candidate; its accumulators move on where it had one.
        self.cur = cb_commit_blk;
        let mut acc_nexts: Vec<Vec<V>> = Vec::new();
        for k in 0..2 {
            let mut nexts = Vec::new();
            for (ai, acc) in qs[k].accumulators.iter().enumerate() {
                let nv = self.i32_of(acc.next_val).map_err(fail)?;
                let c = self.cur;
                nexts.push(self.s.m.select(c, cand[k].is, nv, acc_phis[k][ai]));
            }
            acc_nexts.push(nexts);
        }
        for k in 0..2 {
            let cb = cbs[k];
            let cond = match cb.commit_decision {
                CommitDecision::Always => Some(cand[k].is),
                CommitDecision::Never => None,
                CommitDecision::Mask { mask_val, invert } => {
                    let &b_node =
                        self.x.st.masks.get(&mask_val).ok_or_else(|| fail("callback commit mask not tracked"))?;
                    let c = self.cur;
                    let mut m = self.boolean(b_node, c).map_err(fail)?;
                    if invert {
                        let t = self.s.m.bool(true);
                        m = self.s.m.bin(c, Bin::Xor, m, t);
                    }
                    Some(self.s.m.bin(c, Bin::And, m, cand[k].is))
                }
            };
            if let Some(cond) = cond {
                let from = self.cur;
                let commit = self.s.m.new_block();
                let next = self.s.m.new_block();
                self.s.m.terminate(from, Term::CondBr(cond, commit, next));
                self.s.ray_query_commit_non_opaque(commit, sides[k].rq);
                if cb.abort_on_commit {
                    self.s.ray_query_abort(commit, sides[k].rq);
                }
                self.s.m.terminate(commit, Term::Br(next));
                self.cur = next;
            }
        }
        let cb_end = self.cur;
        self.s.m.terminate(cb_end, Term::Br(latch));
        for k in 0..2 {
            for (ai, &ap) in acc_phis[k].iter().enumerate() {
                let lp = self.s.m.phi(latch, i32t);
                self.s.m.set_phi(lp, vec![(ap, no_tri), (acc_nexts[k][ai], cb_end)]);
                self.s.m.set_phi(ap, vec![(sides[k].acc_inits[ai], pre), (lp, latch)]);
            }
            self.s.m.set_phi(live_phis[k], vec![(sides[k].active, pre), (more[k], latch)]);
        }
        self.s.m.terminate(latch, Term::Br(hdr));

        // 8. What each half's walk leaves, read where it traced (else what it entered with).
        self.cur = done;
        for k in 0..2 {
            let q = &qs[k];
            let rq = sides[k].rq;
            let accs = acc_phis[k].clone();
            let inits = sides[k].acc_inits.clone();
            let from = self.cur;
            let run = self.s.m.new_block();
            let join = self.s.m.new_block();
            self.s.m.terminate(from, Term::CondBr(sides[k].active, run, join));
            self.cur = run;
            let mut acc_outs = accs.clone();
            let mut t_cached: Option<V> = None;
            if super::min_t_clamp() && q.accumulators.iter().any(|a| a.min_t) {
                let t_f = self.s.ray_query_state_f32(run, rq, rq_op::COMMITTED_RAY_T);
                t_cached = Some(self.as_int(t_f));
                for (i, a) in q.accumulators.iter().enumerate() {
                    if a.min_t {
                        let acc_f = self.as_float(accs[i]);
                        let nearer = self.s.m.cmp(run, pred::OLT, acc_f, t_f);
                        acc_outs[i] = self.s.m.select(run, nearer, accs[i], inits[i]);
                    }
                }
            }
            let zero = self.s.m.i32(0);
            let mut outs = Vec::with_capacity(q.live_outs.len());
            for (li, &(_, kind, _)) in q.live_outs.iter().enumerate() {
                let v = match kind {
                    LiveOutKind::CommittedRayT => *t_cached.get_or_insert_with(|| {
                        let f = self.s.ray_query_state_f32(run, rq, rq_op::COMMITTED_RAY_T);
                        self.as_int(f)
                    }),
                    LiveOutKind::CommittedHitSentinel => {
                        let st_i = self.s.ray_query_state_i32(run, rq, rq_op::COMMITTED_STATUS);
                        let k1 = self.s.m.i32(1);
                        let hit = self.s.m.cmp(run, pred::EQ, st_i, k1);
                        let k8 = self.s.m.i32(8);
                        self.s.m.select(run, hit, k8, zero)
                    }
                    LiveOutKind::CommittedBaryU => {
                        let f = self.s.ray_query_state_vec_f32(run, rq, rq_op::COMMITTED_TRIANGLE_BARYCENTRICS, 0);
                        self.as_int(f)
                    }
                    LiveOutKind::CommittedBaryV => {
                        let f = self.s.ray_query_state_vec_f32(run, rq, rq_op::COMMITTED_TRIANGLE_BARYCENTRICS, 1);
                        self.as_int(f)
                    }
                    LiveOutKind::CommittedFrontFace => {
                        let ff = self.s.ray_query_state_i1(run, rq, rq_op::COMMITTED_TRIANGLE_FRONT_FACE);
                        let k_fe = self.s.m.i32(0xfe);
                        let k_ff = self.s.m.i32(0xff);
                        self.s.m.select(run, ff, k_fe, k_ff)
                    }
                    LiveOutKind::IterOverflowZero | LiveOutKind::DeadZero => zero,
                    LiveOutKind::Accumulator(idx) => acc_outs[idx],
                    // (the register's value at the loop's entry, `twin_side`)
                    LiveOutKind::EntryValue(_) => sides[k].live_inits[li],
                    LiveOutKind::PassCount(_) | LiveOutKind::PassFlag(..) => unreachable!("refused above"),
                };
                outs.push(v);
            }
            self.s.m.terminate(run, Term::Br(join));
            self.cur = join;
            for ((&(val, kind, _), &out), &init) in q.live_outs.iter().zip(&outs).zip(&sides[k].live_inits) {
                let merged = if matches!(kind, LiveOutKind::IterOverflowZero | LiveOutKind::DeadZero) {
                    zero
                } else {
                    let phi = self.s.m.phi(join, i32t);
                    self.s.m.set_phi(phi, vec![(out, run), (init, from)]);
                    phi
                };
                self.vals.insert(val, Val::I32(merged));
            }
        }

        // 9. On to the loop's exit (as `emit_ray_query_at`).
        let final_blk = self.cur;
        let q = &qs[0];
        self.tail[q.latch] = Some(final_blk);
        if self.rpo[q.exit] > self.rpo[q.latch] {
            self.enter_loop(q.latch, q.exit, final_blk);
        }
        let exit_dxil = self.block[q.exit].expect("reachable exit");
        self.s.m.terminate(final_blk, Term::Br(exit_dxil));
        Ok(())
    }
}

/// The site that defines each value of `p`.
fn def_sites(p: &Program) -> HashMap<Value, Site> {
    let mut m = HashMap::new();
    for (b, blk) in p.blocks.iter().enumerate() {
        for (i, inst) in blk.insts.iter().enumerate() {
            for &(_, w) in &inst.writes {
                m.insert(w, (b, i));
            }
        }
    }
    m
}
