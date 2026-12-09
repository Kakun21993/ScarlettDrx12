//! `DARNER_TABLE_BUFFERS=shader` (off by default): the bind. For a bound
//! descriptor table whose records lie in the graphics heap's twin, the host
//! passes the table's title index (`darner_shader::emit::USER_TABLE_INDEX`,
//! the title address of its first record over 32), and a translated shader
//! resolves its buffer shader views from the rows ([`super::rows`],
//! `docs/table-buffers.md`). An entry the rows say is DIRECT (its row DIRECT
//! and of the record's generation now, as [`super::rows::resolve_bound`]
//! decides with the rows' own resolving) then needs none of the host's
//! per-entry work for a host view (`crate::draw`'s `table_entry`: the mirror,
//! the view, `readable`'s refresh): only its piece or pool buffer is kept
//! with the list, as a refresh of a piece keeps it. A table whose entries are
//! all DIRECT or null is bound with its index alone: no table of its own in
//! dynamic slots, no per-entry work.
//!
//! What `readable` does for such an entry and why none of it is kept but the
//! keep: a piece's bytes are final for its life and its copy is the card's
//! own (`crate::shadow`'s refresh of a piece only keeps its buffer with the
//! list); a ReBAR pool's bytes are where the title's CPU writes them (its
//! refresh does nothing); the state `readable` asks for is the title
//! resource's host copy's, which the shader does not read (it reads the
//! piece or pool buffer, in the state its uploads and the pool leave it:
//! buffers are promoted to a shader-read state at their first read).
//!
//! Roll-out values, host side only (one translation for all, keyed in the
//! shader cache): `shader` every table in the twin; `shader:compute` only
//! tables bound for compute dispatches; `shader:transient` only tables in the
//! title's transient pool (`crate::transient_census::pool_range`).
//! `DARNER_TABLE_BUFFERS_VERIFY=1`: the index passed and the shaders reading
//! DIRECT entries as above, but the host's work done for every entry as
//! well, so that the host views exist (pictures compared, the self-check).
//!
//! Unordered views, textures, typed buffers, loose windows and constant
//! buffers always take the host's path: their rows are HOST or they have
//! none, or the shader does not name them as a buffer shader view.
//!
//! Every load of an entry resolved: the translation says per table which
//! entries all its programs' loads resolve and which some access reads
//! through the host's view (`darner_shader::emit::TableReads`: byte and 16-bit
//! loads, typed and unordered accesses, an entry the code computes). A DIRECT
//! entry is skipped only if every stage of the bound pipeline that declares
//! it reads it resolved only, and none reads it through the host's view
//! ([`resolved_only`]); else the host's path makes its view as before.
//!
//! Null entries: a null record has no row, and a shader reads the host slot
//! at the table's place for it. Such an entry counts toward a table bound by
//! its index alone only if that slot lies in the host heap and shows no view
//! (`HostHeap::shows_none`); else the table is made as before.
//!
//! A holder leaving between the bind and the run: a row DIRECT at the bind
//! turns HOST at the next send once its piece is released or its pool freed;
//! a list bound before and sent after that would read a host view the bind
//! did not make. Every such release is the title's (an object ended or made
//! again, memory given back to its allocator), which it may do only once the
//! lists that read the bytes have finished, so a list bound before the
//! release has been sent and run before it. Lists already sent read the rows
//! as they were (the rows go up on the queue ahead of later submissions) and
//! the piece's space rests until they finish (`crate::pieces`); a pool's
//! buffer is kept with every list that bound it. With
//! `DARNER_TABLE_BUFFERS_VERIFY=1` the line counts entries found DIRECT by a
//! bind whose holder left within two sends of it (`rows::LEFT_UNDER_BIND`):
//! a title that broke this would show there.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::OnceLock;

use darner_shader::emit::TableReads;

use super::rows::Reason;

/// Which tables the bind passes indices for (`DARNER_TABLE_BUFFERS`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Scope {
    /// `shader`: every table in the twin.
    All,
    /// `shader:compute`: tables bound for compute dispatches.
    Compute,
    /// `shader:transient`: tables in the title's transient pool.
    Transient,
}

/// The scope a value of `DARNER_TABLE_BUFFERS` asks for; none for other values.
pub(crate) fn parse_scope(value: Option<&str>) -> Option<Scope> {
    match value.map(str::trim)? {
        "shader" => Some(Scope::All),
        "shader:compute" => Some(Scope::Compute),
        "shader:transient" => Some(Scope::Transient),
        _ => None,
    }
}

/// The bind's scope: none unless translated shaders read the rows
/// ([`super::rows::shader`]); read once (with `DARNER_AB` naming
/// `DARNER_TABLE_BUFFERS=a|b`, between two roll-out values while the title runs).
pub(crate) fn scope() -> Option<Scope> {
    if !super::rows::shader() {
        return None;
    }
    let scope = crate::valued!("DARNER_TABLE_BUFFERS", Option<Scope>, parse_scope);
    static SAID: OnceLock<()> = OnceLock::new();
    SAID.get_or_init(|| {
        tracing::info!(
            ?scope,
            verify = verify(),
            "table buffers bind: tables in the heap's twin get their title index; DIRECT entries skip the host's per-entry work{} (DARNER_TABLE_BUFFERS=shader, DARNER_TABLE_BUFFERS_VERIFY)",
            if verify() { "; VERIFY is on: the host's work is done for them as well" } else { "" }
        );
    });
    scope
}

/// `DARNER_TABLE_BUFFERS_VERIFY=1`: the host's per-entry work done for DIRECT
/// entries too (read once).
pub(crate) fn verify() -> bool {
    crate::asked_for!("DARNER_TABLE_BUFFERS_VERIFY")
}

/// Whether a table bound for a compute dispatch (`compute`), lying in the
/// transient pool or not (`transient`), is one `scope` passes the index of.
pub(crate) fn qualifies(scope: Scope, compute: bool, transient: bool) -> bool {
    match scope {
        Scope::All => true,
        Scope::Compute => compute,
        Scope::Transient => transient,
    }
}

/// The title index of the table at title address `table`: its address over
/// 32, if its first record lies in the heap's twin on 32 bytes below 4 GiB;
/// else `u32::MAX` (not known: the shader reads its host views).
pub(crate) fn index_of(table: u64) -> u32 {
    if table.is_multiple_of(32) && table >> 32 == 0 && crate::heap_twin::contains(table, 32) {
        (table >> 5) as u32
    } else {
        u32::MAX
    }
}

/// What the bind made of one entry of a table it passed the index of.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Decision {
    /// The shader resolves it from the rows.
    Direct,
    /// No view in the slot.
    Null,
    /// The host's path.
    Host,
}

/// Whether a table of these entries needs no host work at all: every entry
/// DIRECT or null, one at least DIRECT.
pub(crate) fn no_host_work(entries: &[Decision]) -> bool {
    entries.iter().all(|d| *d != Decision::Host) && entries.contains(&Decision::Direct)
}

/// Whether entry `k` of a table may skip the host's per-entry work as far as
/// the bound pipeline's programs read it: per stage, its translation's
/// [`TableReads`] of that table (none: it said nothing) and whether its
/// table plan declares the entry. Every stage that declares it must read it
/// resolved only; no stage may read it through the host's view or read the
/// table at an entry its code computes; a stage that says nothing of a
/// table it declares the entry of (translated before the setting, or the
/// entry read some way not noted) keeps the host's path. One stage at least
/// declares it.
pub(crate) fn resolved_only<'a>(k: u32, stages: impl IntoIterator<Item = (Option<&'a TableReads>, bool)>) -> bool {
    let mut declared = false;
    for (reads, declares) in stages {
        declared |= declares;
        let ok = match reads {
            None => !declares,
            Some(r) => {
                !r.computed && r.host.binary_search(&k).is_err() && (!declares || r.resolved.binary_search(&k).is_ok())
            }
        };
        if !ok {
            return false;
        }
    }
    declared
}

/// Why an entry of a table with its index passed takes the host's path.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HostWhy {
    /// Its row's (or the record has none).
    Row(Reason),
    /// Its record is outside the twin as a shader reads it.
    OutsideTwin,
    /// Loads of structured elements of a view whose row is raw.
    NotStructured,
    /// Not read as a buffer shader view on 32 bytes (unordered, a constant
    /// buffer, another kind at the same entry).
    NotRead,
    /// The table is also read at entries a root constant picks.
    Picked,
    /// The rows are not ready (no card buffers, twin or host heap yet).
    NotReady,
    /// A null entry whose slot at the table's place in the host heap is past
    /// its end or may show a view: a shader reads that slot for it (a null
    /// record has no row), so the table is not bound by its index alone.
    NullNotShown,
}

const ROW_REASONS: usize = 8;
const WHY: usize = ROW_REASONS + 6;
const WHY_NAMES: [&str; WHY] = [
    "row unwritten",
    "row not SRV",
    "row typed",
    "row not in one piece",
    "row window-backed",
    "row released",
    "row no view",
    "row across a pool's end",
    "outside the twin",
    "raw row read as structured",
    "not a buffer SRV on 32 bytes",
    "table picked by index",
    "rows not ready",
    "null not shown at its place",
];

impl HostWhy {
    fn at(self) -> usize {
        match self {
            HostWhy::Row(reason) => reason as usize,
            HostWhy::OutsideTwin => ROW_REASONS,
            HostWhy::NotStructured => ROW_REASONS + 1,
            HostWhy::NotRead => ROW_REASONS + 2,
            HostWhy::Picked => ROW_REASONS + 3,
            HostWhy::NotReady => ROW_REASONS + 4,
            HostWhy::NullNotShown => ROW_REASONS + 5,
        }
    }
}

/// Counts since the last [`line`]: tables bound, with their index passed;
/// entries DIRECT by piece, by pool; null entries; tables with no host work;
/// host per-entry calls skipped; DIRECT entries skipped as every stage reads
/// them resolved only ([`resolved_only`]); DIRECT entries kept on the host's
/// path as a load needs the host's view.
static COUNTS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
pub(crate) const TABLES: usize = 0;
pub(crate) const INDEXED: usize = 1;
pub(crate) const BY_PIECE: usize = 2;
pub(crate) const BY_POOL: usize = 3;
pub(crate) const NULL: usize = 4;
pub(crate) const NO_HOST_WORK: usize = 5;
pub(crate) const SKIPPED: usize = 6;
pub(crate) const RESOLVED_ONLY: usize = 7;
pub(crate) const KEPT_FOR_LOAD: usize = 8;
pub(crate) const BY_TWIN: usize = 9;

/// The count of a DIRECT entry by the view slot it resolves to: a piece's,
/// a pool's or the heap twin's (`rows::TWIN_SLOT`).
pub(crate) fn by_slot(view: u32) -> usize {
    if view == super::rows::TWIN_SLOT {
        BY_TWIN
    } else if view >= super::rows::POOL_SLOT0 {
        BY_POOL
    } else {
        BY_PIECE
    }
}
static HOST: [AtomicU64; WHY] = [const { AtomicU64::new(0) }; WHY];

/// Adds `n` to count `at` ([`COUNTS`]).
pub(crate) fn count(at: usize, n: u64) {
    crate::tally::add(&COUNTS[at], n);
}

/// An entry took the host's path for `why`.
pub(crate) fn host(why: HostWhy) {
    crate::tally::add(&HOST[why.at()], 1);
}

/// The line, with the frame-rate line (every 5 s): per frame.
pub(crate) fn line(frames: f64) {
    if scope().is_none() {
        return;
    }
    let per = |a: &AtomicU64| a.swap(0, Relaxed) as f64 / frames.max(1.0);
    let c = COUNTS.each_ref().map(per);
    let h = HOST.each_ref().map(per);
    let why: Vec<String> = WHY_NAMES.iter().zip(h).map(|(name, n)| format!("{name} {n:.0}")).collect();
    tracing::info!(
        "table buffers bind (DARNER_TABLE_BUFFERS=shader{}) per frame: {:.0} tables bound, {:.0} with their index passed; entries DIRECT {:.0} (by piece {:.0}, by pool {:.0}, by twin {:.0}; skipped as read resolved only {:.0}, kept as a load needs the host view {:.0}), null {:.0}, on the host path {:.0} by reason ({}); tables with no host work {:.0}; host per-entry calls skipped {:.0}{}",
        match scope() {
            Some(Scope::Compute) => ":compute",
            Some(Scope::Transient) => ":transient",
            _ => "",
        },
        c[TABLES],
        c[INDEXED],
        c[BY_PIECE] + c[BY_POOL] + c[BY_TWIN],
        c[BY_PIECE],
        c[BY_POOL],
        c[BY_TWIN],
        c[RESOLVED_ONLY],
        c[KEPT_FOR_LOAD],
        c[NULL],
        h.iter().sum::<f64>(),
        why.join(", "),
        c[NO_HOST_WORK],
        c[SKIPPED],
        if verify() {
            format!(
                "; VERIFY on: the host's work done for DIRECT entries as well; DIRECT entries whose piece or pool left within two sends of their bind {} (must be 0)",
                super::rows::LEFT_UNDER_BIND.swap(0, Relaxed)
            )
        } else {
            String::new()
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roll_out_values_and_the_tables_they_pass() {
        assert_eq!(parse_scope(Some("shader")), Some(Scope::All));
        assert_eq!(parse_scope(Some(" shader:compute ")), Some(Scope::Compute));
        assert_eq!(parse_scope(Some("shader:transient")), Some(Scope::Transient));
        for other in [None, Some("rows"), Some("census"), Some("shader:"), Some("1"), Some("")] {
            assert_eq!(parse_scope(other), None, "{other:?}");
        }
        // (compute, transient) of each table.
        let tables = [(false, false), (true, false), (false, true), (true, true)];
        let passed = |scope| tables.map(|(c, t)| qualifies(scope, c, t));
        assert_eq!(passed(Scope::All), [true; 4]);
        assert_eq!(passed(Scope::Compute), [false, true, false, true]);
        assert_eq!(passed(Scope::Transient), [false, false, true, true]);
    }

    #[test]
    fn only_tables_all_direct_or_null_need_no_host_work() {
        use Decision::{Direct, Host, Null};
        assert!(no_host_work(&[Direct]));
        assert!(no_host_work(&[Direct, Null, Direct]));
        assert!(!no_host_work(&[Direct, Host]));
        assert!(!no_host_work(&[Host]));
        // Nothing resolved: nothing gained, the host's path as before.
        assert!(!no_host_work(&[Null, Null]));
        assert!(!no_host_work(&[]));
    }

    #[test]
    fn an_entry_is_skipped_only_if_every_stage_reads_it_resolved_only() {
        let reads = |resolved: &[u32], host: &[u32], computed| TableReads { slot: 3, resolved: resolved.to_vec(), host: host.to_vec(), computed };
        let pixel = reads(&[0, 1], &[2], false);
        // One stage: resolved only, read through the host's view, not read.
        assert!(resolved_only(0, [(Some(&pixel), true)]));
        assert!(!resolved_only(2, [(Some(&pixel), true)]));
        assert!(!resolved_only(4, [(Some(&pixel), true)]), "declared, never noted as read");
        assert!(!resolved_only(0, [(Some(&pixel), false)]), "no stage declares it");
        // A stage translated without the setting says nothing of a table it reads.
        assert!(!resolved_only(0, [(Some(&pixel), true), (None, true)]));
        assert!(resolved_only(0, [(Some(&pixel), true), (None, false)]));
        // Another stage reads it with a byte load (host), or the table at a computed entry.
        let vertex = reads(&[1], &[0], false);
        assert!(!resolved_only(0, [(Some(&pixel), true), (Some(&vertex), false)]));
        assert!(resolved_only(1, [(Some(&pixel), true), (Some(&vertex), true)]));
        let computed = reads(&[1], &[], true);
        assert!(!resolved_only(1, [(Some(&pixel), true), (Some(&computed), true)]));
    }

    #[test]
    fn direct_entries_are_counted_by_their_view() {
        use super::super::rows::{POOL_SLOT0, TWIN_SLOT};
        assert_eq!(by_slot(0), BY_PIECE);
        assert_eq!(by_slot(POOL_SLOT0 - 1), BY_PIECE);
        assert_eq!(by_slot(POOL_SLOT0), BY_POOL);
        assert_eq!(by_slot(TWIN_SLOT - 1), BY_POOL);
        assert_eq!(by_slot(TWIN_SLOT), BY_TWIN);
    }

    #[test]
    fn every_reason_has_its_own_count() {
        let mut seen = [false; WHY];
        let reasons = (0..ROW_REASONS as u32).map(|r| HostWhy::Row(Reason::from_code(r)));
        let others = [HostWhy::OutsideTwin, HostWhy::NotStructured, HostWhy::NotRead, HostWhy::Picked, HostWhy::NotReady, HostWhy::NullNotShown];
        for why in reasons.chain(others) {
            assert!(!seen[why.at()], "{why:?}");
            seen[why.at()] = true;
        }
        assert!(seen.iter().all(|s| *s));
    }
}
