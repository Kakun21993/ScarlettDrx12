//! `image_load` of integer textures as integers (`DARNER_INT_IMAGE_LOAD=1`):
//! a non-d16 `image_load`/`image_load_mip` whose channels every use reads as
//! integers is lowered with `ElementType::U32` (`0x405`) and
//! `dx.op.textureLoad.i32` instead of a float load. Ported from larp
//! (larpcity), commit 0a53b79.
//!
//! Integer textures (`R32_UINT`, `R16_UINT`, `R8_UINT`) declared with
//! `ElementType::F32` (`0x409`) and read with `textureLoad.f32` compile under
//! Vulkan (vkd3d-proton) to `OpTypeImage %float` + `OpImageFetch %v4float`
//! against a `VK_FORMAT_*_UINT` view (`VUID-vkCmdDraw-None-08611`), which
//! corrupts integer texel reads such as local-light shadow masks and tiled
//! light grids (red artefacts on NVIDIA Linux). On Windows the float load is
//! taken to read the bits; off by default, it changes the DXIL of every
//! program it applies to.

use super::*;

/// `DARNER_INT_IMAGE_LOAD=1`: [`Lower::image_load_read_as_int`] picks the
/// integer load. Off (the default), every `image_load` is a float one.
pub(super) fn int_image_load_on() -> bool {
    #[cfg(test)]
    if TEST_ON.get() {
        return true;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_INT_IMAGE_LOAD").is_some_and(|v| v == "1"))
}

#[cfg(test)]
thread_local! {
    /// The tests' way to translate as with `DARNER_INT_IMAGE_LOAD=1`.
    pub(in crate::emit) static TEST_ON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl<'a> Lower<'a> {
    /// The phis each value is an argument of.
    fn phi_users(&self) -> &HashMap<Value, Vec<Value>> {
        self.phi_users.get_or_init(|| {
            let mut users: HashMap<Value, Vec<Value>> = HashMap::default();
            for phi in self.x.p.blocks.iter().flat_map(|b| &b.phis) {
                for &a in &phi.args {
                    users.entry(a).or_default().push(phi.value);
                }
            }
            users
        })
    }

    /// Whether `inst` is an `image_load`/`image_load_mip` (non-d16) whose
    /// loaded channels are consumed exclusively as integer values (after
    /// following type-neutral moves, selects and bitwise ops).
    pub(super) fn image_load_read_as_int(&self, inst: &Inst) -> bool {
        let Fields::Image {
            data: Operand::Vector { reg, .. },
            dmask,
            d16,
            ..
        } = &inst.fields
        else {
            return false;
        };
        if *d16 || !matches!(inst.name(), "image_load" | "image_load_mip") {
            return false;
        }
        let count = dmask.count_ones() as u16;
        if count == 0 {
            return false;
        }
        let p = self.x.p;
        let mut seen = HashSet::new();
        let mut work = Vec::new();
        for k in 0..count {
            if let Some(v) = inst.write(Reg::V(reg + k))
                && seen.insert(v)
            {
                work.push(v);
            }
        }
        if work.is_empty() {
            return false;
        }
        let (phis, readers) = (self.phi_users(), self.value_readers());
        let mut saw_int = false;
        while let Some(val) = work.pop() {
            for &phi in phis.get(&val).into_iter().flatten() {
                if seen.insert(phi) {
                    work.push(phi);
                }
            }
            for &u in readers.get(&val).into_iter().flatten() {
                let operands = crate::ir::operand_reads(p, u);
                let regs: Vec<Reg> = u
                    .reads
                    .iter()
                    .filter(|rd| rd.1 == val && operands.contains(&rd.0))
                    .map(|rd| rd.0)
                    .collect();
                if regs.is_empty() {
                    continue;
                }
                if is_type_neutral_passthrough(u, &regs) {
                    for &(wr, w) in &u.writes {
                        if matches!(wr, Reg::V(_) | Reg::S(_)) && seen.insert(w) {
                            work.push(w);
                        }
                    }
                    continue;
                }
                if is_int_only_consumer(u, &regs) {
                    saw_int = true;
                    continue;
                }
                return false;
            }
        }
        saw_int
    }
}

fn operand_has_reg(op: Operand, r: Reg) -> bool {
    match (op, r) {
        (Operand::Vector { reg, dwords }, Reg::V(v)) => v >= reg && v < reg.saturating_add(u16::from(dwords)),
        (Operand::Scalar { code, dwords }, Reg::S(s)) => s >= code && s < code.saturating_add(dwords),
        _ => false,
    }
}

/// Whether `u` copies, selects, or applies type-neutral bitwise/lane-shuffle
/// ops to `regs` without implying either float or integer interpretation on its
/// own. (Permlanes, the scalar bitwise ops, `v_xor3_b32`, `v_and_or_b32`,
/// `v_bfi_b32` and the LDS swizzles: larp (larpcity), commit 8f45a5c.)
fn is_type_neutral_passthrough(u: &Inst, regs: &[Reg]) -> bool {
    let name = u.name();
    match &u.fields {
        Fields::Valu(v) => {
            if v.abs != 0 || v.neg != 0 || v.neg_hi != 0 || v.clamp || v.omod != 0 {
                return false;
            }
            if matches!(name, "v_readlane_b32" | "v_permlane16_b32" | "v_permlanex16_b32") {
                return v.src.first().is_some_and(|&s0| regs.iter().all(|&r| operand_has_reg(s0, r)))
                    && !v.src.iter().skip(1).any(|&s| regs.iter().any(|&r| operand_has_reg(s, r)));
            }
            matches!(
                name,
                "v_mov_b32"
                    | "v_cndmask_b32"
                    | "v_readfirstlane_b32"
                    | "v_and_b32"
                    | "v_or_b32"
                    | "v_xor_b32"
                    | "v_not_b32"
                    | "v_or3_b32"
                    | "v_xor3_b32"
                    | "v_and_or_b32"
                    | "v_bfi_b32"
            )
        }
        Fields::Sop { .. } => matches!(
            name,
            "s_mov_b32"
                | "s_cmov_b32"
                | "s_cselect_b32"
                | "s_and_b32"
                | "s_andn2_b32"
                | "s_or_b32"
                | "s_orn2_b32"
                | "s_xor_b32"
                | "s_xnor_b32"
                | "s_nand_b32"
                | "s_nor_b32"
                | "s_not_b32"
        ),
        Fields::Ds { addr, data, .. } => {
            matches!(name, "ds_swizzle_b32" | "ds_bpermute_b32")
                && regs.iter().all(|&r| {
                    data.iter().any(|&d| operand_has_reg(d, r)) && !addr.is_some_and(|a| operand_has_reg(a, r))
                })
        }
        _ => false,
    }
}

/// Whether `u` consumes `regs` unambiguously as integer data (integer ALU,
/// integer compare/convert, bit shift/extract, or memory address/coordinate).
fn is_int_only_consumer(u: &Inst, regs: &[Reg]) -> bool {
    let name = u.name();
    match &u.fields {
        Fields::Valu(v) => {
            if v.abs != 0 || v.neg != 0 || v.neg_hi != 0 || v.clamp || v.omod != 0 {
                return false;
            }
            if matches!(name, "v_readlane_b32" | "v_permlane16_b32" | "v_permlanex16_b32") {
                return v.src.iter().skip(1).any(|&s| regs.iter().all(|&r| operand_has_reg(s, r)))
                    && !v.src.first().is_some_and(|&s0| regs.iter().any(|&r| operand_has_reg(s0, r)));
            }
            const INT_SUFFIXES: &[&str] = &[
                "_u32", "_i32", "_u16", "_i16", "_u24", "_i24", "_u8", "_i8", "_u64", "_i64", "_ubyte0", "_ubyte1",
                "_ubyte2", "_ubyte3",
            ];
            if INT_SUFFIXES.iter().any(|s| name.ends_with(s)) {
                return true;
            }
            matches!(
                name,
                "v_lshlrev_b32"
                    | "v_lshlrev_b16"
                    | "v_lshlrev_b64"
                    | "v_lshrrev_b32"
                    | "v_lshrrev_b16"
                    | "v_lshrrev_b64"
                    | "v_lshl_or_b32"
                    | "v_bfm_b32"
                    | "v_bfrev_b32"
                    | "v_ffbl_b32"
                    | "v_bcnt_u32_b32"
                    | "v_alignbit_b32"
                    | "v_alignbyte_b32"
                    | "v_perm_b32"
            )
        }
        Fields::Sop { .. } => {
            const SOP_INT_SUFFIXES: &[&str] = &["_u32", "_i32", "_u64", "_i64"];
            if SOP_INT_SUFFIXES.iter().any(|s| name.ends_with(s)) {
                return true;
            }
            matches!(
                name,
                "s_lshl_b32"
                    | "s_lshr_b32"
                    | "s_lshl_b64"
                    | "s_lshr_b64"
                    | "s_bitcmp0_b32"
                    | "s_bitcmp1_b32"
                    | "s_bitset0_b32"
                    | "s_bitset1_b32"
                    | "s_ff0_i32_b32"
                    | "s_ff1_i32_b32"
                    | "s_bcnt0_i32_b32"
                    | "s_bcnt1_i32_b32"
                    | "s_flbit_i32_b32"
            )
        }
        Fields::Image { addr, data, rsrc, sampler, .. } => {
            (matches!(name, "image_load" | "image_load_mip" | "image_store") || name.starts_with("image_atomic_"))
                && regs.iter().all(|&r| {
                    addr.iter().any(|&a| operand_has_reg(a, r))
                        && !operand_has_reg(*data, r)
                        && !operand_has_reg(*rsrc, r)
                        && !sampler.is_some_and(|s| operand_has_reg(s, r))
                })
        }
        Fields::Buffer { addr, soffset, data, rsrc, .. } => regs.iter().all(|&r| {
            (operand_has_reg(*addr, r) || operand_has_reg(*soffset, r))
                && !data.is_some_and(|d| operand_has_reg(d, r))
                && !operand_has_reg(*rsrc, r)
        }),
        Fields::Ds { addr, data, .. } => regs.iter().all(|&r| {
            addr.is_some_and(|a| operand_has_reg(a, r)) && !data.iter().any(|&d| operand_has_reg(d, r))
        }),
        Fields::Smem { soffset, base, data, .. } => regs.iter().all(|&r| {
            operand_has_reg(*soffset, r) && !operand_has_reg(*base, r) && !data.is_some_and(|d| operand_has_reg(d, r))
        }),
        Fields::Flat { addr, saddr, data, .. } => regs.iter().all(|&r| {
            (addr.is_some_and(|a| operand_has_reg(a, r)) || saddr.is_some_and(|s| operand_has_reg(s, r)))
                && !data.is_some_and(|d| operand_has_reg(d, r))
        }),
        _ => false,
    }
}
