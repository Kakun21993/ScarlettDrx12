//! `DARNER_ROOT_ARG_SKIP=1`: a draw's graphics root arguments that the host
//! list already holds are not set again. Off by default.
//!
//! Every draw and mesh dispatch of the title sets all of its pipeline's root
//! arguments on the host list ([`crate::draw::State::bind`]): the user-data
//! constants (up to 64 dwords) and each root view, whether or not they
//! changed since the draw before (a G-buffer pass: some 2,250 draws of one
//! pixel program a frame, in runs of a few dozen per pipeline). D3D12 keeps
//! root arguments across draws and across `SetPipelineState`; only
//! `SetGraphicsRootSignature` (and a new recording) leaves them undefined. So
//! an argument set again to the value it holds changes nothing the card
//! does, and leaving the call out is exact.
//!
//! What the host list holds is tracked per [`crate::draw::State`], keyed by
//! root parameter, and forgotten ([`RootArgs::clear`]) wherever that state's
//! own tracking of the root signature is: at every `SetGraphicsRootSignature`
//! it records (which follows every new recording, heap change, mesh rest and
//! `State::replay` after a pass of ours), and around indirect executions.
//! Every graphics root argument `bind` sets goes through here, so a
//! parameter one program uses for a root view of ours and another for the
//! title's is still known by the value set last. Compute arguments are not
//! filtered (the layer's own compute passes share those lists).
//!
//! A line every 600 frames counts the calls asked for and left out.
//!
//! `DARNER_ROOT_ARG_RANGE=1` (off; ported from larpcity 3bf768c, "limit root
//! constant updates to the changed word range"): the user-data constants of
//! graphics AND compute binds are written only from the first to the last
//! word that differs from what the host list holds at that parameter (one
//! call at that offset; D3D12 keeps the words outside it), and not at all
//! when none differs. Whole when nothing is known of the parameter: after a
//! new recording or a root signature set on that bind point (every
//! `Set*RootSignature` of [`crate::draw::State::bind`], which follows each
//! reset of its `host_roots`: a new list or epoch, heaps set, a mesh rest, a
//! pass of ours), after [`crate::draw::State::replay`], around indirect
//! executions, and when the parameter held another number of words (a
//! pipeline with another constant layout). With the switch off (it can be
//! flipped by `DARNER_AB`), a bind point's constants are written whole and
//! what is held there is forgotten, so turning it on starts from "unknown".
//! It shares the graphics store with `DARNER_ROOT_ARG_SKIP` (both keep the
//! whole block the list holds), and covers what that one leaves out.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// `DARNER_ROOT_ARG_RANGE=1` (`crate::ab` can flip it in a run).
pub(crate) fn range() -> bool {
    static SAID: std::sync::Once = std::sync::Once::new();
    let on = crate::asked_for!("DARNER_ROOT_ARG_RANGE");
    if on {
        SAID.call_once(|| {
            tracing::info!("DARNER_ROOT_ARG_RANGE=1: root constants are written only over the words that changed");
        });
    }
    on
}

/// Whether the switch is on (read once).
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        // (`DARNER_PORTED_CORE_RECORD`: on with it, the port source's own way.)
        let on = crate::switch::on("DARNER_ROOT_ARG_SKIP") || crate::ported_core_record::roots();
        if on {
            tracing::info!("DARNER_ROOT_ARG_SKIP=1: graphics root arguments the host list already holds are not set again");
        }
        on
    })
}

/// The kind of a root argument (a parameter's type is fixed by its root
/// signature; kept with the value all the same).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Cbv,
    Srv,
    Uav,
    Table,
}

/// What one host list holds of the graphics root arguments set through
/// here since its root signature was last set.
#[derive(Default)]
pub(crate) struct RootArgs {
    /// Root constants by parameter: the dwords set from offset 0.
    constants: Vec<(u32, Vec<u32>)>,
    /// Root views and one-view tables by parameter: kind and GPU address
    /// (or descriptor handle).
    views: Vec<(u32, Kind, u64)>,
    /// `DARNER_ROOT_ARG_RANGE`: the compute root constants by parameter, as
    /// `constants` (compute root views are not followed).
    compute_constants: Vec<(u32, Vec<u32>)>,
    /// `DARNER_ROOT_ARG_RANGE`'s counts not yet added to the shared ones:
    /// sets asked, left out, words asked, words written.
    range_counts: [u64; 4],
}

impl RootArgs {
    /// Nothing is known any more, of either bind point (something else may
    /// have set arguments).
    pub(crate) fn clear(&mut self) {
        self.clear_graphics();
        self.clear_compute();
    }

    /// Nothing is known any more of the graphics bind point (its root
    /// signature was set).
    pub(crate) fn clear_graphics(&mut self) {
        self.constants.clear();
        self.views.clear();
    }

    /// Nothing is known any more of the compute bind point (its root
    /// signature was set).
    pub(crate) fn clear_compute(&mut self) {
        self.compute_constants.clear();
    }

    /// The constants of a bind point were written whole without being
    /// noted: what was held there is not known any more.
    pub(crate) fn constants_unknown(&mut self, compute: bool) {
        let held = if compute { &mut self.compute_constants } else { &mut self.constants };
        if !held.is_empty() {
            held.clear();
        }
    }

    /// `DARNER_ROOT_ARG_RANGE`: the words of `values` to write at `param`
    /// of the bind point, at their own offset: all of them when nothing is
    /// known there or it held another number of words, none when it holds
    /// these; noted as held.
    pub(crate) fn constant_range(&mut self, compute: bool, param: u32, values: &[u32]) -> std::ops::Range<usize> {
        let held = if compute { &mut self.compute_constants } else { &mut self.constants };
        let range = match held.iter_mut().find(|(p, _)| *p == param) {
            Some((_, words)) => {
                let range = constant_span(Some(words), values);
                if words.len() == values.len() {
                    words[range.clone()].copy_from_slice(&values[range.clone()]);
                } else {
                    words.clear();
                    words.extend_from_slice(values);
                }
                range
            }
            None => {
                held.push((param, values.to_vec()));
                0..values.len()
            }
        };
        // (Counted here and handed on in batches: not a shared atomic per bind.)
        let local = &mut self.range_counts;
        local[0] += 1;
        local[1] += u64::from(range.is_empty());
        local[2] += values.len() as u64;
        local[3] += range.len() as u64;
        if local[0] >= 1024 {
            for (sum, n) in COUNTS[RANGE_ASKED..].iter().zip(std::mem::take(local)) {
                sum.fetch_add(n, Relaxed);
            }
        }
        range
    }

    /// Whether `values` must be set at `param` (from offset 0); noted as
    /// held if so.
    pub(crate) fn constants(&mut self, param: u32, values: &[u32]) -> bool {
        count(CONSTANTS_ASKED);
        match self.constants.iter_mut().find(|(p, _)| *p == param) {
            Some((_, held)) if held.as_slice() == values => {
                count(CONSTANTS_LEFT_OUT);
                false
            }
            Some((_, held)) => {
                held.clear();
                held.extend_from_slice(values);
                true
            }
            None => {
                self.constants.push((param, values.to_vec()));
                true
            }
        }
    }

    /// Whether the view or table `value` of `kind` must be set at `param`;
    /// noted as held if so.
    pub(crate) fn view(&mut self, param: u32, kind: Kind, value: u64) -> bool {
        count(VIEWS_ASKED);
        match self.views.iter_mut().find(|(p, ..)| *p == param) {
            Some((_, k, v)) if *k == kind && *v == value => {
                count(VIEWS_LEFT_OUT);
                false
            }
            Some(entry) => {
                *entry = (param, kind, value);
                true
            }
            None => {
                self.views.push((param, kind, value));
                true
            }
        }
    }
}

const CONSTANTS_ASKED: usize = 0;
const CONSTANTS_LEFT_OUT: usize = 1;
const VIEWS_ASKED: usize = 2;
const VIEWS_LEFT_OUT: usize = 3;
/// `DARNER_ROOT_ARG_RANGE`, both bind points: sets asked, left out (no word
/// changed), words asked, words written (in that order, [`RootArgs::constant_range`]).
const RANGE_ASKED: usize = 4;
static COUNTS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

fn count(which: usize) {
    COUNTS[which].fetch_add(1, Relaxed);
}

/// The words of `new` that differ from `old`, the words a root parameter
/// holds: from the first to the last that differs (one call, even with
/// unchanged words between), empty when none does, all of them when `old`
/// is not known or has another length (larpcity 3bf768c, `constant_span`).
pub(crate) fn constant_span(old: Option<&[u32]>, new: &[u32]) -> std::ops::Range<usize> {
    let Some(old) = old.filter(|v| v.len() == new.len()) else {
        return 0..new.len();
    };
    let Some(first) = old.iter().zip(new).position(|(a, b)| a != b) else {
        return 0..0;
    };
    let tail = old[first + 1..].iter().rev().zip(new.iter().rev()).take_while(|(a, b)| a == b).count();
    first..new.len() - tail
}

/// The 600-frame line: called at each graphics bind with either switch on.
pub(crate) fn report() {
    static FROM: AtomicU64 = AtomicU64::new(u64::MAX);
    let frame = crate::frame::current();
    let from = FROM.load(Relaxed);
    if from == u64::MAX {
        let _ = FROM.compare_exchange(u64::MAX, frame, Relaxed, Relaxed);
        return;
    }
    if frame < from + 600 || FROM.compare_exchange(from, frame, Relaxed, Relaxed).is_err() {
        return;
    }
    let frames = (frame - from) as f64;
    let [ca, cl, va, vl, ra, rl, wa, ws] = COUNTS.each_ref().map(|c| c.swap(0, Relaxed) as f64 / frames);
    if ra > 0.0 {
        tracing::info!(
            "root constants a frame over {frames:.0} frames (DARNER_ROOT_ARG_RANGE, graphics and compute): set {:.0} of {:.0} \
             ({:.0} left out as held), words written {:.0} of {:.0}",
            ra - rl,
            ra,
            rl,
            ws,
            wa
        );
    }
    if !on() {
        return;
    }
    tracing::info!(
        "graphics root arguments a frame over {frames:.0} frames (DARNER_ROOT_ARG_SKIP): constants set {:.0} of {:.0} asked \
         ({:.0} left out as held), root views and one-view tables set {:.0} of {:.0} ({:.0} left out)",
        ca - cl,
        ca,
        cl,
        va - vl,
        va,
        vl
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_argument_is_set_again_only_when_it_changed() {
        let mut held = RootArgs::default();
        assert!(held.constants(0, &[1, 2, 3, 4]));
        assert!(!held.constants(0, &[1, 2, 3, 4]));
        assert!(held.constants(0, &[1, 2, 3, 5]));
        // A shorter set is another set (the dwords past it keep what they
        // held, but this one is not known to equal the one before).
        assert!(held.constants(0, &[1, 2, 3]));
        assert!(!held.constants(0, &[1, 2, 3]));
        // Another parameter has its own.
        assert!(held.constants(1, &[1, 2, 3]));
        assert!(held.view(2, Kind::Cbv, 0x1000));
        assert!(!held.view(2, Kind::Cbv, 0x1000));
        assert!(held.view(2, Kind::Cbv, 0x1100));
        assert!(held.view(3, Kind::Srv, 0x1100));
        // The same value of another kind at a parameter is set.
        assert!(held.view(3, Kind::Table, 0x1100));
        assert!(!held.view(3, Kind::Table, 0x1100));
    }

    #[test]
    fn nothing_is_held_after_a_root_signature() {
        let mut held = RootArgs::default();
        assert!(held.constants(0, &[7]));
        assert!(held.view(1, Kind::Uav, 9));
        held.clear();
        assert!(held.constants(0, &[7]));
        assert!(held.view(1, Kind::Uav, 9));
    }

    /// From larpcity 3bf768c (`root_invalidation_and_constant_span`).
    #[test]
    fn the_span_is_the_changed_words() {
        let a = [1, 2, 3, 4, 5, 6];
        let b = [1, 7, 3, 8, 5, 6];
        assert_eq!(constant_span(None, &a), 0..6);
        assert_eq!(constant_span(Some(&a[..3]), &a), 0..6);
        assert_eq!(constant_span(Some(&a), &a), 0..0);
        assert_eq!(constant_span(Some(&a), &b), 1..4);
    }

    /// From larpcity 3bf768c (`changing_constants_reconstruct_every_word`).
    #[test]
    fn changing_constants_reconstruct_every_word() {
        let mut seed = 23u64;
        for len in 1..=64 {
            let mut old = vec![0; len];
            for i in 0..500 {
                let mut new = old.clone();
                for _ in 0..i % 9 {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    new[(seed >> 32) as usize % len] = seed as u32;
                }
                let r = constant_span((i % 13 != 0).then_some(old.as_slice()), &new);
                if i % 13 == 0 {
                    assert_eq!(r, 0..len);
                }
                old[r.clone()].copy_from_slice(&new[r]);
                assert_eq!(old, new);
            }
        }
    }

    /// After larpcity 3bf768c (`root_changes_and_list_reset_invalidate_cached_words`), on
    /// what `crate::draw::State::bind` calls: a root signature set on one bind point forgets
    /// only that one; a whole write forgets the bind point; `clear` (a replay, an indirect
    /// execution) forgets both.
    #[test]
    fn root_changes_invalidate_only_their_bind_point() {
        let mut held = RootArgs::default();
        let a = [1, 2, 3, 4];
        let b = [1, 9, 3, 4];
        assert_eq!(held.constant_range(false, 0, &a), 0..4);
        assert_eq!(held.constant_range(false, 1, &a), 0..4);
        assert_eq!(held.constant_range(true, 0, &a), 0..4);
        assert_eq!(held.constant_range(false, 0, &b), 1..2);
        assert_eq!(held.constant_range(false, 0, &b), 0..0);
        // Another number of words (another constant layout): whole.
        assert_eq!(held.constant_range(false, 0, &b[..3]), 0..3);
        assert_eq!(held.constant_range(false, 0, &b), 0..4);

        // A graphics signature leaves the compute constants as they are.
        held.clear_graphics();
        assert_eq!(held.constant_range(false, 0, &a), 0..4);
        assert_eq!(held.constant_range(false, 1, &a), 0..4);
        assert_eq!(held.constant_range(true, 0, &b), 1..2);
        held.clear_compute();
        assert_eq!(held.constant_range(true, 0, &b), 0..4);
        assert_eq!(held.constant_range(false, 0, &a), 0..0);

        // Written whole without being noted, then asked again: whole.
        held.constants_unknown(true);
        assert_eq!(held.constant_range(true, 0, &b), 0..4);
        assert_eq!(held.constant_range(false, 0, &a), 0..0);

        // `DARNER_ROOT_ARG_SKIP`'s check reads the same graphics store.
        assert!(!held.constants(0, &a));
        assert!(held.constants(0, &b));
        assert_eq!(held.constant_range(false, 0, &b), 0..0);

        held.clear();
        assert_eq!(held.constant_range(false, 0, &a), 0..4);
        assert_eq!(held.constant_range(true, 0, &b), 0..4);
    }

    /// A parameter a program uses for one of our views, and another program
    /// of the same root signature for the title's: the value set last is
    /// what is held, whichever set it.
    #[test]
    fn the_value_set_last_is_held_whoever_set_it() {
        let mut held = RootArgs::default();
        assert!(held.view(4, Kind::Srv, 0xA000)); // the title's view
        assert!(held.view(4, Kind::Srv, 0xB000)); // ours, same parameter
        assert!(held.view(4, Kind::Srv, 0xA000)); // the title's again: set
    }
}
