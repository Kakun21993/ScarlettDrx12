//! (the port source, `DARNER_PORTED_SHADERS=1`) the port source's hand-made replacements of eight water and volumetric
//! compute programs, made at run time from the title's own programs.
//!
//! The port source ships HLSL rewrites of these programs. Each file's notes say what it does that the port source's
//! translation did not; most of it is cost (each table slot read once, the per-lane setup made
//! once instead of once per copy, plain float forms where the legacy ones give the same). What
//! changes a result is two things, and both are taken here from forms the translator already
//! has, for these programs alone:
//!
//! - **The console wave, whole.** The volumetric programs (8 x 8 groups, one console wave of
//!   64) and the read-back density grid (4 x 4 x 4) take values over the wave: first-lane reads,
//!   ORs of the lanes' light words, the least and greatest of LDS keys, the wave's sums. The port source's
//!   files give every lane the console wave's value (one meeting of the two host waves, or the
//!   lane's own where the console reads a value made of scalars). Here the program is folded
//!   first ([`super::folded`] under [`super::lower::with_exact_lds`], `DARNER_EXACT64`'s form:
//!   two console lanes to a host lane, so a host wave is the console wave and every wave-wide
//!   value is the console's), then, for the density grid, the console-branch form the port source's
//!   `by_hash` names for it ([`super::lower::with_console_branches`]). A program neither takes
//!   goes on through the usual forms, with its reason logged (`PORTED-WATER`).
//!   The volumetric programs' LDS identities (written only by thread 0 on the console) are the
//!   `by_hash` code rules, applied on every host already.
//! - **The console's own loop exits.** The port source's files leave out the translator's guard on loops
//!   (4,096 rounds a compute loop): each loop ends at the console's test. The density grid's
//!   march goes to 10,000 steps (`s_cmpk_gt_i32 s63, 0x270f`), and its translation left the
//!   program unstored at the 4,097th: a limit of its own above that ([`loop_limit`]). The
//!   water-volume loops (the underwater mask's combine and the tile classifier) run to the
//!   volume count, which nothing in the programs bounds: the default limit of every loop
//!   (`lower::LOOP_LIMIT`, 2^20) in place of the compute stage's 4,096.
//!
//! The underwater mask's combine (`07fb4c723c4241ed`, `d72397c79be4bd1a`) and the tile classifier
//! (`d3c330847c597f3c`, `ecbdc68c0c21db6f`) need no other form: the combine's one cross-lane read
//! is a first-lane read of a value every lane holds alike (a load addressed by scalars alone),
//! and the classifier is a console wave32 program with no wave operation the host does
//! differently (its lane is its thread's index in a group of 32).

use crate::dxbc::Container;
use crate::native::{HwStage, NativeProgram};

use super::{HostShader, by_hash, lower};

/// What the rule does for a program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// The console wave whole: folded exactly, else the console-branch form, else as before.
    Whole,
    /// Only the loop limit.
    Limit,
}

/// The density grid's march: 10,000 steps of the console's own count, and its light loops (32
/// bits a word) inside: a limit past the march's own stop.
const MARCH_LIMIT: u32 = 1 << 14;

/// (program hash, the program, its form, its loop limit).
const TABLE: &[(u64, &str, Form, u32)] = &[
    (0x07fb_4c72_3c42_41ed, "CS_CombineFacingCountWithNearPlaneContribution_neither", Form::Limit, lower::LOOP_LIMIT),
    (0xd723_97c7_9be4_bd1a, "CS_CombineFacingCountWithNearPlaneContribution_neither_BoundsCheck", Form::Limit, lower::LOOP_LIMIT),
    (0xd3c3_3084_7c59_7f3c, "CS_ClassifyTilesOptimised_v2", Form::Limit, lower::LOOP_LIMIT),
    (0xecbd_c68c_0c21_db6f, "CS_ClassifyTilesOptimised_v2 (BoundsCheck)", Form::Limit, lower::LOOP_LIMIT),
    // The march (at most 6 or 8 segments), the light words and bits, a light's planes (at
    // most 255) and the slices (at most 67): under the stage's 4,096 once the wave is whole.
    (0x6871_d6e4_b3ac_9a10, "CS_TransmissionVolumetrics", Form::Whole, 0),
    (0x926c_46ba_b3b8_6bd6, "CS_TransmissionVolumetricsSubmerged", Form::Whole, 0),
    (0xa101_79ab_7eda_0dc3, "CS_TransmissionVolumetrics_VolumePortalsOnly", Form::Whole, 0),
    (0x1369_8681_2880_cead, "CS_GatherDensityAreaForReadBack", Form::Whole, MARCH_LIMIT),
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
    if form != Form::Whole {
        return None;
    }
    if native.stage != HwStage::Cs || !native.wave64 || lower::host_max_wave() != 32 {
        return None;
    }
    let why = std::env::var_os("DARNER_WAVE_WHY").is_some();
    let folded = lower::with_exact_lds(|| super::folded(c, native, why));
    let fold_err = match folded {
        Ok(shader) => return Some(shader),
        Err(e) => e,
    };
    let branches = lower::with_console_branches(|| {
        super::widen(c, native, p, why, super::WidenMode::All, false, true)
    });
    match branches {
        Ok((shader, wave)) if wave != Some(64) => Some(shader),
        Ok(_) => {
            eprintln!("PORTED-WATER {hash:016x} {name}: as before (folded: {fold_err}; console branches: still 64 lanes)");
            None
        }
        Err(e) => {
            eprintln!("PORTED-WATER {hash:016x} {name}: as before (folded: {fold_err}; console branches: {e})");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_names_each_program_once_with_a_limit_past_its_own_stops() {
        for (i, e) in TABLE.iter().enumerate() {
            assert!(TABLE[i + 1..].iter().all(|o| o.0 != e.0), "{:016x} twice", e.0);
        }
        // the density grid's march: 10,000 steps of its own count
        assert!(loop_limit_of(0x1369_8681_2880_cead).is_some_and(|l| l > 10_000));
        // the water-volume loops: the default limit, past the compute stage's 4,096
        assert_eq!(loop_limit_of(0x07fb_4c72_3c42_41ed), Some(lower::LOOP_LIMIT));
        // the volumetric programs keep the stage's
        assert_eq!(loop_limit_of(0x6871_d6e4_b3ac_9a10), None);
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

/// The programs from the bench folder (`DARNER_EXACT64_SHADERS` or `target/bench/shaders`),
/// skipped when absent: no title bytes in the repository.
#[cfg(all(test, windows))]
mod disk_tests {
    use super::*;
    use crate::dxbc::FourCC;

    fn dir() -> std::path::PathBuf {
        std::env::var_os("DARNER_EXACT64_SHADERS")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/bench/shaders")))
    }

    /// From the bench folder, else from `DARNER_PORTED_CAPTURE` (a run's dump of console programs).
    fn program(hash: u64) -> Option<Vec<u8>> {
        let file = format!("{hash:016x}.compute.cdxil");
        std::fs::read(dir().join(&file)).ok().or_else(|| {
            let capture = std::env::var_os("DARNER_PORTED_CAPTURE")?;
            std::fs::read(std::path::Path::new(&capture).join(&file)).ok()
        })
    }

    /// Each program on disk, on a host of 32-lane waves: its rule's whole-wave form translates
    /// and validates; its loop limit changes the translation (the loop guards) and validates.
    #[test]
    fn rule_forms_translate_and_validate() {
        let was = lower::TEST_HOST_WAVE.replace(Some(32));
        let path = super::super::validator::Validator::default_path();
        let mut validator = super::super::validator::Validator::load(path.as_deref()).ok();
        eprintln!("validator: {}", if validator.is_some() { "loaded" } else { "absent; DXIL not validated" });
        let with_limit = |limit: Option<u32>, bytes: &[u8]| {
            let was = super::super::PROGRAM_LOOP_LIMIT.with(|l| l.replace(limit));
            let r = super::super::translate_plain(bytes);
            super::super::PROGRAM_LOOP_LIMIT.with(|l| l.set(was));
            r
        };
        for &(hash, name, form, limit) in TABLE {
            let Some(bytes) = program(hash) else {
                eprintln!("{hash:016x} {name}: absent; skipped");
                continue;
            };
            if let Some(limit) = loop_limit_of(hash) {
                let before = with_limit(None, &bytes).expect("translated without the limit");
                let after = with_limit(Some(limit), &bytes).expect("translated with the limit");
                assert_ne!(before.dxil, after.dxil, "{name}: the limit changes nothing");
                if let Some(v) = validator.as_mut() {
                    v.validate(&mut after.dxil.clone()).unwrap_or_else(|e| panic!("{name}: invalid: {e}"));
                }
                eprintln!("{hash:016x} {name}: loop limit {limit}: {} bytes of DXIL (before {})", after.dxil.len(), before.dxil.len());
            }
            let _ = limit;
            let Some(bytes) = program(hash) else {
                eprintln!("{hash:016x} {name}: absent; skipped");
                continue;
            };
            let c = Container::parse(&bytes).expect("container");
            let part = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC)).expect("part");
            let native = crate::native_programs(part.data)
                .expect("programs")
                .into_iter()
                .find(|p| p.stage == HwStage::Cs)
                .expect("compute");
            let p = crate::spill::build(&native).expect("ir");
            let made = whole_wave_of(hash, &c, &native, &p);
            if form != Form::Whole {
                assert!(made.is_none(), "{name}: no form of its own");
                eprintln!("{hash:016x} {name}: wave64 {}, loop limit only", native.wave64);
                continue;
            }
            let shader = made.unwrap_or_else(|| panic!("{name}: no whole-wave form"));
            // (the same as without the rule where the usual forms fold it too)
            let before = with_limit(None, &bytes);
            let same = before.as_ref().is_ok_and(|b| b.dxil == shader.dxil);
            if let Some(v) = validator.as_mut() {
                v.validate(&mut shader.dxil.clone()).unwrap_or_else(|e| panic!("{name}: invalid: {e}"));
            }
            eprintln!("{hash:016x} {name}: whole wave: {} bytes of DXIL, the same as without the rule: {same}", shader.dxil.len());
        }
        lower::TEST_HOST_WAVE.set(was);
    }
}
