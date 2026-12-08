//! (the port source, `DARNER_PORTED_SHADERS=1`) the port source's hand-made replacements of five programs outside the
//! water and ray tracing, made at run time from the title's own programs: the particle light
//! atlas (`2561af9577c47289`), two 8 x 8 tile filters (`b1eb5db361c10621`, `c07823591d4c66c0`),
//! a depth-slice binning pixel program (`c3f65a5eb6b8cbb3`) and the final picture's full-screen
//! pass (`7c649c422f6208e4`).
//!
//! What the port source's files change, program by program, and what is done here:
//!
//! - **The light atlas** (`ptfx_CS_lightAtlas_Sprite`, 64 x 1 x 1, one console wave a group).
//!   The wave's minimum and maximum of the lanes' light-grid bounds, the OR of their mask words
//!   and three per-lane values of the first lane in EXEC (0x3818-0x3820) are read by every lane:
//!   The port source's file gives every lane the console wave's (the two host waves meet), with the
//!   first-lane reads of values made of scalars each thread's own, and its loops end at the
//!   console's own tests. That is the form `by_hash` names for it (`Rule::WaveWideMade`:
//!   [`lower::with_made`] over `widen`, every per-lane branch around the wave-wide values the
//!   whole console wave's), which the port source's file was made from; here it is taken for this program
//!   with this switch alone, before the usual forms (which leave it unfolded, each host wave on
//!   its own: an upper host wave then reads its own first lane's values, not lane 0's). Its loop
//!   over the words of the light mask runs from the wave's lowest word to its highest, a count
//!   nothing in the program bounds: the default limit of every loop ([`lower::LOOP_LIMIT`]) in
//!   place of the compute stage's 4,096, as the port source's file has no guard ([`loop_limit`]).
//! - **The two tile filters** (64 x 1 x 1, one console wave a group, lane l the pixel at column
//!   l % 8, row l / 8 of a tile, or every second column of two tiles). A lane reads the value of
//!   eight lanes at dx, dy = +-2 (`v_readlane` in `v_readfirstlane` / `v_cmpx_eq` loops), lanes
//!   of the other host wave among them. The port source's file gives each the console lane's value (one
//!   exchange through group memory), with the first-lane reads of the taps (values made of
//!   scalars) each thread's own: the same form as the light atlas's. Where that form keeps 64
//!   lanes, the program folded (two console lanes a host lane, `DARNER_EXACT64`'s form), which
//!   also gives every lane the console wave's values.
//! - **The binning pixel program** and **the final pass**: nothing that changes a result. The
//!   binning program's two slice loops make at most 32 passes (start and end are integers 0 to
//!   31 whatever the data) and the pixel stage's guard is 128: the port source's file only leaves the guard
//!   out. The final pass's twelve first-lane reads are of values every lane holds alike (no
//!   wave-width dependence), and the rest of the port source's file is cost: list words and slots read once,
//!   the plain float forms where the legacy ones give the same value. Both translate as before.
//!
//! A program the rule cannot give its form (a form that fails, or still needs 64 lanes) is
//! translated as before, with the reason logged (`PORTED-MISC2`).

use crate::dxbc::Container;
use crate::native::{HwStage, NativeProgram};

use super::{HostShader, by_hash, lower};

/// What the rule does for a program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// The console wave whole: the wave-wide form with first-lane reads of values made of
    /// scalars each thread's own, else (with `fold`) folded, else as before.
    Whole { fold: bool },
    /// Nothing: the translation is already what the port source's file computes.
    AsIs,
}

/// (program hash, the program, its form, its loop limit or 0 for the stage's).
const TABLE: &[(u64, &str, Form, u32)] = &[
    (0x2561_af95_77c4_7289, "ptfx_CS_lightAtlas_Sprite", Form::Whole { fold: false }, lower::LOOP_LIMIT),
    (0xb1eb_5db3_61c1_0621, "8 x 8 tile filter (one tile a group)", Form::Whole { fold: true }, 0),
    (0xc078_2359_1d4c_66c0, "8 x 8 tile filter (two half tiles a group)", Form::Whole { fold: true }, 0),
    (0xc3f6_5a5e_b6b8_cbb3, "depth-slice binning (pixel)", Form::AsIs, 0),
    (0x7c64_9c42_2f62_08e4, "the final picture's full-screen pass (pixel)", Form::AsIs, 0),
];

fn entry(hash: u64) -> Option<&'static (u64, &'static str, Form, u32)> {
    TABLE.iter().find(|e| e.0 == hash)
}

/// The loop limit of its own the rule gives the program whose container is `container`, with
/// `DARNER_PORTED_SHADERS=1`; none for any other program or without the switch.
pub(super) fn loop_limit(container: &[u8]) -> Option<u32> {
    if !super::ported_shaders() {
        return None;
    }
    loop_limit_of(blake3_key(container))
}

fn loop_limit_of(hash: u64) -> Option<u32> {
    entry(hash).map(|e| e.3).filter(|&l| l > 0)
}

fn blake3_key(container: &[u8]) -> u64 {
    let h = blake3::hash(container);
    u64::from_be_bytes(h.as_bytes()[..8].try_into().expect("8 bytes"))
}

/// The program in `c` in the form the rule gives it, with `DARNER_PORTED_SHADERS=1`, on a host
/// of 32-lane waves; `None` (translated as before) for any other program, host or switch, and
/// for a program no such form takes (the reason logged).
pub(super) fn whole_wave(c: &Container, native: &NativeProgram, p: &crate::ir::Program) -> Option<HostShader> {
    if !super::ported_shaders() {
        return None;
    }
    whole_wave_of(by_hash::hash(c), c, native, p)
}

fn whole_wave_of(hash: u64, c: &Container, native: &NativeProgram, p: &crate::ir::Program) -> Option<HostShader> {
    let &(_, name, form, _) = entry(hash)?;
    let Form::Whole { fold } = form else { return None };
    if native.stage != HwStage::Cs || !native.wave64 || lower::host_max_wave() != 32 {
        return None;
    }
    let why = std::env::var_os("DARNER_WAVE_WHY").is_some();
    let wide = lower::with_made(|| super::widen(c, native, p, why, super::WidenMode::All, false, false));
    let wide_err = match wide {
        Ok((shader, wave)) if wave != Some(64) => return Some(shader),
        Ok(_) => "still 64 lanes".to_string(),
        Err(e) => e.to_string(),
    };
    if !fold {
        eprintln!("PORTED-MISC2 {hash:016x} {name}: as before (wave-wide, made: {wide_err})");
        return None;
    }
    match lower::with_exact_lds(|| super::folded(c, native, why)) {
        Ok(shader) => Some(shader),
        Err(e) => {
            eprintln!("PORTED-MISC2 {hash:016x} {name}: as before (wave-wide, made: {wide_err}; folded: {e})");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_names_each_program_once() {
        for (i, e) in TABLE.iter().enumerate() {
            assert!(TABLE[i + 1..].iter().all(|o| o.0 != e.0), "{:016x} twice", e.0);
        }
        assert_eq!(loop_limit_of(0x2561_af95_77c4_7289), Some(lower::LOOP_LIMIT));
        assert_eq!(loop_limit_of(0xb1eb_5db3_61c1_0621), None);
        assert_eq!(loop_limit_of(0x7c64_9c42_2f62_08e4), None);
        assert_eq!(loop_limit_of(0x0123_4567_89ab_cdef), None);
    }

    #[test]
    fn off_without_the_switch() {
        if super::super::ported_shaders() {
            return;
        }
        assert_eq!(loop_limit(b"any container"), None);
    }
}

/// The programs from the bench folder (`DARNER_EXACT64_SHADERS` or `target/bench/shaders`), else
/// from `DARNER_PORTED_CAPTURE` (a run's dump of console programs), skipped when absent: no title
/// bytes in the repository.
#[cfg(all(test, windows))]
mod disk_tests {
    use super::*;
    use crate::dxbc::FourCC;

    fn dir() -> std::path::PathBuf {
        std::env::var_os("DARNER_EXACT64_SHADERS")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/bench/shaders")))
    }

    fn program(hash: u64, stage: &str) -> Option<Vec<u8>> {
        let file = format!("{hash:016x}.{stage}.cdxil");
        std::fs::read(dir().join(&file)).ok().or_else(|| {
            let capture = std::env::var_os("DARNER_PORTED_CAPTURE")?;
            std::fs::read(std::path::Path::new(&capture).join(&file)).ok()
        })
    }

    fn with_limit(limit: Option<u32>, bytes: &[u8]) -> Result<HostShader, crate::ShaderError> {
        let was = super::super::PROGRAM_LOOP_LIMIT.with(|l| l.replace(limit));
        let r = super::super::translate_plain(bytes);
        super::super::PROGRAM_LOOP_LIMIT.with(|l| l.set(was));
        r
    }

    /// Each program on disk, on a host of 32-lane waves: a whole-wave program's form translates,
    /// validates and differs from the translation without the rule; an as-is program translates.
    #[test]
    fn rule_forms_translate_and_validate() {
        let was = lower::TEST_HOST_WAVE.replace(Some(32));
        let path = super::super::validator::Validator::default_path();
        let mut validator = super::super::validator::Validator::load(path.as_deref()).ok();
        eprintln!("validator: {}", if validator.is_some() { "loaded" } else { "absent; DXIL not validated" });
        for &(hash, name, form, _) in TABLE {
            let stage = if form == Form::AsIs { "pixel" } else { "compute" };
            let Some(bytes) = program(hash, stage) else {
                eprintln!("{hash:016x} {name}: absent; skipped");
                continue;
            };
            let before = with_limit(None, &bytes);
            if form == Form::AsIs {
                let before = before.unwrap_or_else(|e| panic!("{name}: refused: {e}"));
                eprintln!("{hash:016x} {name}: as is, {} bytes of DXIL", before.dxil.len());
                continue;
            }
            if let Some(limit) = loop_limit_of(hash) {
                let after = with_limit(Some(limit), &bytes).expect("translated with the limit");
                if let Some(v) = validator.as_mut() {
                    v.validate(&mut after.dxil.clone()).unwrap_or_else(|e| panic!("{name}: invalid: {e}"));
                }
                eprintln!("{hash:016x} {name}: loop limit {limit}: {} bytes of DXIL", after.dxil.len());
            }
            let c = Container::parse(&bytes).expect("container");
            let part = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC)).expect("part");
            let native = crate::native_programs(part.data)
                .expect("programs")
                .into_iter()
                .find(|p| p.stage == HwStage::Cs)
                .expect("compute");
            let p = crate::spill::build(&native).expect("ir");
            let shader = whole_wave_of(hash, &c, &native, &p).unwrap_or_else(|| panic!("{name}: no whole-wave form"));
            if let Some(v) = validator.as_mut() {
                v.validate(&mut shader.dxil.clone()).unwrap_or_else(|e| panic!("{name}: invalid: {e}"));
            }
            let same = before.as_ref().is_ok_and(|b| b.dxil == shader.dxil);
            eprintln!(
                "{hash:016x} {name}: whole wave: {} bytes of DXIL (before: {}), the same as without the rule: {same}",
                shader.dxil.len(),
                match &before {
                    Ok(b) => format!("{} bytes", b.dxil.len()),
                    Err(e) => format!("refused: {e}"),
                }
            );
        }
        lower::TEST_HOST_WAVE.set(was);
    }
}
