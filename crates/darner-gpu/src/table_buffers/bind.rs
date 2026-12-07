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
//! Not known on the CPU: whether every load a shader makes of an entry is one
//! the translator resolves (byte and 16-bit loads, loads at an entry the code
//! computes per lane, typed loads keep the host's view). Such a load of a
//! DIRECT entry skipped here reads a host view not made for the draw.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::OnceLock;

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
}

const ROW_REASONS: usize = 8;
const WHY: usize = ROW_REASONS + 5;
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
        }
    }
}

/// Counts since the last [`line`]: tables bound, with their index passed;
/// entries DIRECT by piece, by pool; null entries; tables with no host work;
/// host per-entry calls skipped.
static COUNTS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
pub(crate) const TABLES: usize = 0;
pub(crate) const INDEXED: usize = 1;
pub(crate) const BY_PIECE: usize = 2;
pub(crate) const BY_POOL: usize = 3;
pub(crate) const NULL: usize = 4;
pub(crate) const NO_HOST_WORK: usize = 5;
pub(crate) const SKIPPED: usize = 6;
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
        "table buffers bind (DARNER_TABLE_BUFFERS=shader{}) per frame: {:.0} tables bound, {:.0} with their index passed; entries DIRECT {:.0} (by piece {:.0}, by pool {:.0}), null {:.0}, on the host path {:.0} by reason ({}); tables with no host work {:.0}; host per-entry calls skipped {:.0}{}",
        match scope() {
            Some(Scope::Compute) => ":compute",
            Some(Scope::Transient) => ":transient",
            _ => "",
        },
        c[TABLES],
        c[INDEXED],
        c[BY_PIECE] + c[BY_POOL],
        c[BY_PIECE],
        c[BY_POOL],
        c[NULL],
        h.iter().sum::<f64>(),
        why.join(", "),
        c[NO_HOST_WORK],
        c[SKIPPED],
        if verify() { "; VERIFY on: the host's work done for DIRECT entries as well" } else { "" },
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
    fn every_reason_has_its_own_count() {
        let mut seen = [false; WHY];
        let reasons = (0..ROW_REASONS as u32).map(|r| HostWhy::Row(Reason::from_code(r)));
        let others = [HostWhy::OutsideTwin, HostWhy::NotStructured, HostWhy::NotRead, HostWhy::Picked, HostWhy::NotReady];
        for why in reasons.chain(others) {
            assert!(!seen[why.at()], "{why:?}");
            seen[why.at()] = true;
        }
        assert!(seen.iter().all(|s| *s));
    }
}
