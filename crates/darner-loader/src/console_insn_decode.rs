//! Recognising the console CPU's instructions that a PC CPU may lack, from
//! the bytes at the faulting instruction pointer.
//!
//! Written from the CPU makers' manuals: AMD64 Architecture Programmer's
//! Manual (APM) vol. 3 (24594 rev. 3.39) for CLZERO (p. 156), MONITORX
//! (p. 238), MWAITX (p. 268), RDPID (p. 307) and RDPRU (p. 308); APM vol. 4
//! (26568 rev. 3.27) for EXTRQ (pp. 172-173) and INSERTQ (pp. 195-196);
//! Intel SDM vol. 2 (325383-093) for CLWB (2A 3-154), RDPID (2B 4-548), UD2
//! (2B 4-737), and ModRM, SIB and REX (2A 2.1.5, 2.2.1, tables 2-2, 2-3).
//! Only the forms a
//! title's 64-bit code uses are taken: register operands where the manual
//! allows only those, no segment or address-size prefix.

/// An instruction of the console's CPU (Zen 2) that this one may lack, with
/// what its emulation needs. Register numbers are as instructions encode
/// them (0 = rax / xmm0, ..., 15 = r15 / xmm15).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleOnly {
    /// `clwb m8`: write a cache line back, keeping it. Nothing to do for
    /// software: memory reads the same either way.
    Clwb,
    /// `clzero`: zero the 64-byte line that holds the address in rax.
    Clzero,
    /// A `clzero` loop, one line a pass while rax is below `end_reg`:
    /// `clzero; add rax, 0x40; cmp rax, end_reg; jb` back to the `clzero`.
    ClzeroLoop { end_reg: u8 },
    /// `rdpru`: a processor register (ecx 0: MPERF, 1: APERF) to edx:eax.
    Rdpru,
    /// `monitorx`: arm the address monitor for `mwaitx`.
    Monitorx,
    /// `mwaitx`: wait for a write to the monitored line, a timer or nothing.
    Mwaitx,
    /// `rdpid r64`: the processor's id (IA32_TSC_AUX) to the register.
    Rdpid(u8),
    /// `extrq`: a bit field of xmm `dst`'s low half, to its low bits. The
    /// field is `len`/`idx` (immediate form, `src` `None`), or in xmm
    /// `src`'s low half (register form; `len`/`idx` then 0).
    Extrq { dst: u8, src: Option<u8>, len: u8, idx: u8 },
    /// `insertq`: xmm `src`'s low bits into a bit field of xmm `dst`'s low
    /// half. The field is `len`/`idx` (`reg` false), or in `src`'s high
    /// half (`reg` true; `len`/`idx` then 0).
    Insertq { dst: u8, src: u8, reg: bool, len: u8, idx: u8 },
    /// `ud2`: always undefined. Only ours while a place is being rewritten
    /// (see `console_insn`); otherwise the title's own.
    Ud2,
}

/// The instruction at the start of `code` and its length, or `None` if it
/// is none of [`ConsoleOnly`] (or `code` ends before it does).
pub fn decode(code: &[u8]) -> Option<(ConsoleOnly, usize)> {
    use ConsoleOnly::*;
    match code {
        // APM vol. 3 opcode lines: CLZERO 0F 01 FC, MONITORX 0F 01 FA, MWAITX 0F 01 FB, RDPRU 0F 01 FD.
        [0x0f, 0x01, 0xfc, rest @ ..] => Some(match clzero_loop(rest) {
            Some(end_reg) => (ClzeroLoop { end_reg }, 3 + LOOP_TAIL),
            None => (Clzero, 3),
        }),
        [0x0f, 0x01, 0xfa, ..] => Some((Monitorx, 3)),
        [0x0f, 0x01, 0xfb, ..] => Some((Mwaitx, 3)),
        [0x0f, 0x01, 0xfd, ..] => Some((Rdpru, 3)),
        // SDM vol. 2: UD2 0F 0B.
        [0x0f, 0x0b, ..] => Some((Ud2, 2)),
        [prefix @ (0x66 | 0xf2 | 0xf3), rest @ ..] => prefixed(*prefix, rest),
        _ => None,
    }
}

/// Bytes of a [`ConsoleOnly::ClzeroLoop`] after its `clzero`.
const LOOP_TAIL: usize = 9;

/// `end_reg` if `rest` (the bytes after a `clzero`) is the rest of a
/// `clzero` loop: `add rax, 0x40` (SDM 2A 3-14: `48 83 /0 ib`), `cmp rax, end_reg`
/// (SDM 2A 3-161: `REX.W 39 /r` with rax in r/m, or `REX.W 3B /r` with rax in reg, both
/// register forms), `jb` back to the `clzero` (SDM 2A 3-499: `72 cb`, -12).
fn clzero_loop(rest: &[u8]) -> Option<u8> {
    let &[0x48, 0x83, 0xc0, 0x40, rex @ 0x48..=0x4f, op, modrm, 0x72, 0xf4, ..] = rest else {
        return None;
    };
    if modrm >> 6 != 3 {
        return None;
    }
    let reg = (modrm >> 3) & 7 | (rex & 4) << 1;
    let rm = modrm & 7 | (rex & 1) << 3;
    let end = match op {
        0x39 if rm == 0 => reg,
        0x3b if reg == 0 => rm,
        _ => return None,
    };
    // `cmp rax, rax` never loops: not this shape.
    (end != 0).then_some(end)
}

/// The instructions behind a mandatory prefix (`66`, `F2` or `F3`), an
/// optional REX prefix and `0F`.
fn prefixed(prefix: u8, code: &[u8]) -> Option<(ConsoleOnly, usize)> {
    let (rex, at) = match code.first()? {
        &rex @ 0x40..=0x4f => (rex, 1),
        _ => (0, 0),
    };
    let &[0x0f, op, modrm, ..] = code.get(at..)? else {
        return None;
    };
    let reg = (modrm >> 3) & 7 | (rex & 4) << 1;
    let rm = modrm & 7 | (rex & 1) << 3;
    let register = modrm >> 6 == 3;
    // Bytes up to and including ModRM, the prefix counted.
    let len = 1 + at + 3;
    match (prefix, op) {
        // SDM vol. 2: CLWB 66 0F AE /6, a memory operand (with mod 11 it is another instruction).
        (0x66, 0xae) if !register && (modrm >> 3) & 7 == 6 => {
            let end = len + address_len(modrm, code.get(at + 3..)?)?;
            (end <= 1 + code.len()).then_some((ConsoleOnly::Clwb, end))
        }
        // APM vol. 4: EXTRQ xmm1, imm8, imm8 is 66 0F 78 /0 ib ib: the field's length, then its index.
        (0x66, 0x78) if register && (modrm >> 3) & 7 == 0 => {
            let &[len_field, idx, ..] = code.get(at + 3..)? else {
                return None;
            };
            Some((ConsoleOnly::Extrq { dst: rm, src: None, len: len_field & 63, idx: idx & 63 }, len + 2))
        }
        // APM vol. 4: EXTRQ xmm1, xmm2 is 66 0F 79 /r, xmm1 in reg.
        (0x66, 0x79) if register => Some((ConsoleOnly::Extrq { dst: reg, src: Some(rm), len: 0, idx: 0 }, len)),
        // APM vol. 4: INSERTQ xmm1, xmm2, imm8, imm8 is F2 0F 78 /r ib ib, xmm1 in reg.
        (0xf2, 0x78) if register => {
            let &[len_field, idx, ..] = code.get(at + 3..)? else {
                return None;
            };
            Some((
                ConsoleOnly::Insertq { dst: reg, src: rm, reg: false, len: len_field & 63, idx: idx & 63 },
                len + 2,
            ))
        }
        // APM vol. 4: INSERTQ xmm1, xmm2 is F2 0F 79 /r.
        (0xf2, 0x79) if register => {
            Some((ConsoleOnly::Insertq { dst: reg, src: rm, reg: true, len: 0, idx: 0 }, len))
        }
        // SDM vol. 2 / APM vol. 3: RDPID r64 is F3 0F C7 /7, a register operand.
        (0xf3, 0xc7) if register && (modrm >> 3) & 7 == 7 => Some((ConsoleOnly::Rdpid(rm), len)),
        _ => None,
    }
}

/// The bytes after a ModRM byte that address memory (SIB, displacement),
/// for a memory operand in 64-bit mode (SDM vol. 2, 2.1.5 and 2.2.1.6):
/// mod 00 with r/m 101 is rip + disp32; r/m 100 adds a SIB byte, whose base
/// 101 under mod 00 means disp32 and no base. `after` starts behind ModRM.
fn address_len(modrm: u8, after: &[u8]) -> Option<usize> {
    let (mode, rm) = (modrm >> 6, modrm & 7);
    let sib = usize::from(rm == 4);
    let disp = match mode {
        0 if rm == 5 => 4,
        0 if rm == 4 && after.first()? & 7 == 5 => 4,
        0 => 0,
        1 => 1,
        _ => 4,
    };
    Some(sib + disp)
}

/// The bit field EXTRQ takes from `v`: `len` bits (0: 64) from bit `idx`,
/// at the bottom, the bits above them clear. Only the low 6 bits of each
/// count (APM vol. 4, EXTRQ). Past bit 63 (`idx + len > 64`, undefined in
/// the manual) the field holds what there is.
pub fn extrq(v: u64, len: u8, idx: u8) -> u64 {
    (v >> (idx & 63)) & mask(len)
}

/// INSERTQ: `dst` with `len` bits (0: 64) from bit `idx` replaced by the
/// low bits of `src`. Only the low 6 bits of each count (APM vol. 4,
/// INSERTQ). Past bit 63 (`idx + len > 64`, undefined in the manual) the
/// field's upper bits are dropped.
pub fn insertq(dst: u64, src: u64, len: u8, idx: u8) -> u64 {
    let field = mask(len) << (idx & 63);
    dst & !field | (src << (idx & 63)) & field
}

/// The low `len` bits set (0: all 64).
fn mask(len: u8) -> u64 {
    match len & 63 {
        0 => u64::MAX,
        n => (1 << n) - 1,
    }
}

#[cfg(test)]
mod tests {
    use super::ConsoleOnly::*;
    use super::*;

    // Encodings from the manuals' opcode tables, with ModRM and REX built by hand.

    #[test]
    fn clwb_takes_its_address_bytes() {
        // clwb [rax]: 66 0F AE /6, ModRM 00 110 000.
        assert_eq!(decode(&[0x66, 0x0f, 0xae, 0x30]), Some((Clwb, 4)));
        // clwb [r9+0x40]: REX.B, ModRM 01 110 001, disp8.
        assert_eq!(decode(&[0x66, 0x41, 0x0f, 0xae, 0x71, 0x40]), Some((Clwb, 6)));
        // clwb [rsp+rcx*8+0x1000]: ModRM 10 110 100, SIB, disp32.
        assert_eq!(decode(&[0x66, 0x0f, 0xae, 0xb4, 0xcc, 0, 0x10, 0, 0]), Some((Clwb, 9)));
        // clwb [rip+disp32].
        assert_eq!(decode(&[0x66, 0x0f, 0xae, 0x35, 1, 2, 3, 4]), Some((Clwb, 8)));
        // Cut short, and the register form (another instruction).
        assert_eq!(decode(&[0x66, 0x0f, 0xae, 0x35, 1, 2]), None);
        assert_eq!(decode(&[0x66, 0x0f, 0xae, 0xf0]), None);
    }

    #[test]
    fn clzero_alone() {
        assert_eq!(decode(&[0x0f, 0x01, 0xfc]), Some((Clzero, 3)));
        assert_eq!(decode(&[0x0f, 0x01, 0xfc, 0x90]), Some((Clzero, 3)));
    }

    #[test]
    fn clzero_loop_against_r10() {
        // clzero; add rax, 0x40; cmp rax, r10 (4C 39 D0); jb -12.
        let code = [0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x4c, 0x39, 0xd0, 0x72, 0xf4];
        assert_eq!(decode(&code), Some((ClzeroLoop { end_reg: 10 }, 12)));
        // The same compare the other way round: cmp rax, rdx as 48 3B C2.
        let other = [0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x3b, 0xc2, 0x72, 0xf4];
        assert_eq!(decode(&other), Some((ClzeroLoop { end_reg: 2 }, 12)));
    }

    #[test]
    fn a_loop_shaped_compare_is_the_loop_only_against_rax() {
        // cmp rcx, r10 (4C 39 D1): rax is not compared, so not the loop.
        let code = [0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x4c, 0x39, 0xd1, 0x72, 0xf4];
        assert_eq!(decode(&code), Some((Clzero, 3)));
        // cmp rax, rax.
        let same = [0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xc0, 0x72, 0xf4];
        assert_eq!(decode(&same), Some((Clzero, 3)));
        // A jump elsewhere.
        let away = [0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x4c, 0x39, 0xd0, 0x72, 0xf0];
        assert_eq!(decode(&away), Some((Clzero, 3)));
    }

    #[test]
    fn rdpru() {
        assert_eq!(decode(&[0x0f, 0x01, 0xfd]), Some((Rdpru, 3)));
    }

    #[test]
    fn monitorx() {
        assert_eq!(decode(&[0x0f, 0x01, 0xfa]), Some((Monitorx, 3)));
    }

    #[test]
    fn mwaitx() {
        assert_eq!(decode(&[0x0f, 0x01, 0xfb]), Some((Mwaitx, 3)));
    }

    #[test]
    fn rdpid() {
        // rdpid rax: F3 0F C7 /7, ModRM 11 111 000.
        assert_eq!(decode(&[0xf3, 0x0f, 0xc7, 0xf8]), Some((Rdpid(0), 4)));
        // rdpid r11: REX.B.
        assert_eq!(decode(&[0xf3, 0x41, 0x0f, 0xc7, 0xfb]), Some((Rdpid(11), 5)));
        // A memory operand is not RDPID.
        assert_eq!(decode(&[0xf3, 0x0f, 0xc7, 0x38]), None);
    }

    #[test]
    fn extrq_forms() {
        // extrq xmm2, 8, 4: 66 0F 78 /0, ModRM 11 000 010, then length and index.
        assert_eq!(
            decode(&[0x66, 0x0f, 0x78, 0xc2, 8, 4]),
            Some((Extrq { dst: 2, src: None, len: 8, idx: 4 }, 6))
        );
        // extrq xmm9, xmm3: 66 REX.R 0F 79 /r, ModRM 11 001 011.
        assert_eq!(
            decode(&[0x66, 0x44, 0x0f, 0x79, 0xcb]),
            Some((Extrq { dst: 9, src: Some(3), len: 0, idx: 0 }, 5))
        );
        // The immediate form's reg field must be 0.
        assert_eq!(decode(&[0x66, 0x0f, 0x78, 0xca, 8, 4]), None);
    }

    #[test]
    fn insertq_forms() {
        // insertq xmm0, xmm1, 16, 16: F2 0F 78 /r, ModRM 11 000 001, as the title's.
        assert_eq!(
            decode(&[0xf2, 0x0f, 0x78, 0xc1, 16, 16]),
            Some((Insertq { dst: 0, src: 1, reg: false, len: 16, idx: 16 }, 6))
        );
        // insertq xmm12, xmm1: F2 REX.R 0F 79 /r, ModRM 11 100 001.
        assert_eq!(
            decode(&[0xf2, 0x44, 0x0f, 0x79, 0xe1]),
            Some((Insertq { dst: 12, src: 1, reg: true, len: 0, idx: 0 }, 5))
        );
    }

    #[test]
    fn ud2() {
        assert_eq!(decode(&[0x0f, 0x0b]), Some((Ud2, 2)));
    }

    #[test]
    fn other_bytes_are_none() {
        assert_eq!(decode(&[]), None);
        assert_eq!(decode(&[0x0f, 0x01, 0xf9]), None); // rdtscp
        assert_eq!(decode(&[0x66, 0x0f, 0x7e, 0xc0]), None); // movd eax, xmm0
        assert_eq!(decode(&[0x90]), None);
    }

    #[test]
    fn extrq_fields() {
        assert_eq!(extrq(0x1234_5678_9abc_def0, 8, 4), 0xef);
        // A length of 0 means 64.
        assert_eq!(extrq(0x1234_5678_9abc_def0, 0, 0), 0x1234_5678_9abc_def0);
        // Only the low 6 bits of the counts.
        assert_eq!(extrq(0xff00, 64 + 8, 64 + 8), 0xff);
        // Past bit 63: what there is.
        assert_eq!(extrq(u64::MAX, 16, 56), 0xff);
        assert_eq!(extrq(u64::MAX, 0, 8), u64::MAX >> 8);
    }

    #[test]
    fn insertq_fields() {
        assert_eq!(insertq(0, 0xffff_ffff, 16, 16), 0xffff_0000);
        assert_eq!(insertq(u64::MAX, 0, 8, 8), 0xffff_ffff_ffff_00ff);
        // A length of 0 means 64.
        assert_eq!(insertq(1, 0xdead_beef, 0, 0), 0xdead_beef);
        // Past bit 63: the field's upper bits dropped.
        assert_eq!(insertq(0, u64::MAX, 16, 56), 0xff00_0000_0000_0000);
        assert_eq!(insertq(0, 0x1ff, 0, 60), 0xf000_0000_0000_0000);
    }
}
