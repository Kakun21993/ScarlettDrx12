//! The lists of view slots a draw's descriptor tables are read through, as
//! the port source builds them (its `crate::draw` `Built`, `State::stand`,
//! `SlotTable`): the second piece of `DARNER_PORTED_CORE_SLOTS`.
//!
//! A translated stage that reads its view tables through lists
//! (`darner_shader::emit` with `DARNER_PORTED_SLOT_TABLES`) reads, for each
//! table, dword `address / 32` of the raw buffer `t<SLOT_TABLES>`: the host
//! view heap slot of the table's entry, or for a table's constant view where
//! its constants lie. A table's list is one word per slot of the table.
//!
//! A list is built at the first bind that reads its table and stands while
//! the title's list part, the host list, the draw state's place in the order
//! of lists and the view heap are the same, and (a persistent table) the
//! table was not written ([`Stand`]). Each entry keeps whether making its
//! memory readable is owed at its next read ([`OWED`]), how long the work
//! done stands ([`Lasts`]) and what its word is ([`Own`]). What undoes the
//! work is an event of the host list, told by counts the draw state keeps
//! ([`Counts`]); what undoes a word is a kept view's slot that may have moved
//! (`moved`), after which the list's entries are taken again.
//!
//! A transient table is filled anew for nearly every draw, mostly with the
//! records of the fill before at the same root slot. So where the list of
//! the fill before would stand but for the new fill, the new list is built
//! from it: an entry whose record's 32 bytes are those its word was found
//! from keeps its word, its owed work and how long that lasts.
//!
//! Everything the list asks of the draw state goes through [`Walker`]: what
//! a record's word is, the work of making its memory readable, the null
//! slot, and the scratch memory the words are written to.

use darner_shader::ResourceType;

use crate::tablefill::{self, Described, N};

/// What an entry's word in a list is, for a walk again of the list: a kept
/// view's slot or the null slot, found again at every walk ([`Own::None`]);
/// or the list's own, which stands: a single slot with a view of the entry's
/// record made in it, a single slot with the null view made for a view
/// staging refused, the place of a constant view's constants or of a view's
/// bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum Own {
    None = 0,
    View = 1,
    Refused = 2,
    Place = 3,
}

const OWN_SHIFT: u32 = 30;
/// In an entry of [`Built::entries`]: making its memory readable is owed at
/// its next read by a stage.
const OWED: u32 = 1 << 29;
/// In an entry of [`Built::entries`]: where its [`Lasts`] is (two bits).
const LASTS_SHIFT: u32 = 27;

/// How long the work of making an entry's memory readable stands in its
/// list: until the list's bits of the view's kind are emptied (a mirrored
/// copy, a texture); until a write lock on a buffer object opens; while the
/// list stands (a copy whose card buffer is the layer's, held by the list;
/// a constant view's place; the null slot).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum Lasts {
    Counts = 0,
    Opening = 1,
    List = 2,
}

impl Lasts {
    fn of(entry: u32) -> Lasts {
        match entry >> LASTS_SHIFT & 3 {
            1 => Lasts::Opening,
            2 => Lasts::List,
            _ => Lasts::Counts,
        }
    }
}

impl Own {
    fn of(entry: u32) -> Own {
        match entry >> OWN_SHIFT {
            1 => Own::View,
            2 => Own::Refused,
            3 => Own::Place,
            _ => Own::None,
        }
    }
}

/// An entry of a list as a walk finds it: its word, whether its memory's
/// work is owed again at its next use, how long the work done stands, and
/// what the word is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) word: u32,
    pub(crate) owed: bool,
    pub(crate) lasts: Lasts,
    pub(crate) own: Own,
}

/// The counts a list's entries were walked under: how often a kept view's
/// slot may have moved (`super::moved`), and how often the draw state's
/// bits of buffer views, of texture views and of buffer objects' views
/// were emptied.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    pub(crate) moved: u64,
    pub(crate) buffers: u64,
    pub(crate) textures: u64,
    pub(crate) objects: u64,
}

/// The entries of a table a stage reads: those it names (by entry, and as
/// bits) and those a bind selects beside them (by a root constant, or moved
/// halves through), in order.
#[derive(Clone, Copy)]
pub(crate) struct Reads<'a> {
    pub(crate) named: &'a [Option<ResourceType>],
    pub(crate) bits: &'a [u64],
    pub(crate) picks: &'a [u32],
}

impl Reads<'_> {
    fn names(&self, k: u32) -> bool {
        self.named.get(k as usize).is_some_and(Option::is_some)
    }

    pub(crate) fn has(&self, k: u32) -> bool {
        self.names(k) || self.picks.binary_search(&k).is_ok()
    }
}

/// Where a list stands: the part of the title's list, the host list, the
/// draw state's serial in the order of lists, the view heap, the
/// persistent table's writes (else 0).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stand {
    pub(crate) part: u64,
    pub(crate) list: u64,
    pub(crate) live: u64,
    pub(crate) heap: usize,
    pub(crate) writes: u64,
}

/// The table a list is of: its handle, its first slot in the view heap, how
/// many of its entries lie in the heap ([`entries_in`]), and what describes
/// it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Table {
    pub(crate) handle: u64,
    pub(crate) first: u32,
    pub(crate) in_heap: u32,
    pub(crate) described: Described,
}

/// What a list asks of the draw state that binds it.
pub(crate) trait Walker {
    /// The word of the null slot that ends the title's slots.
    fn null(&self) -> u32;
    /// The 32 bytes of the record at `handle`, a slot in the view heap.
    fn record(&self, handle: u64) -> [u64; 4];
    /// The word of an entry whose record names bytes by their place in the
    /// heap view (a list names them with no view made), if it does.
    fn bytes_word(&mut self, handle: u64) -> Option<u32>;
    /// The word for the record at `handle`, an entry its layout names as
    /// `kind` (`title`: its slot in the heap, none past the heap's end);
    /// `read`: the binding stage reads it; `kept`: at a walk again, the
    /// entry's word as built when it is the list's own. None: no single slot
    /// was free, the stage cannot run.
    fn list_entry(&mut self, title: Option<u32>, handle: u64, kind: ResourceType, read: bool, kept: Option<(Own, u32)>) -> Option<Entry>;
    /// The work owed by an entry the stage reads, done: how long it stands,
    /// none if it is owed again at the next read.
    fn read_entry(&mut self, title: Option<u32>, word: u32, handle: u64, kind: ResourceType) -> Option<Lasts>;
    /// `words` written into the host list's scratch memory: their chunk and
    /// byte offset.
    fn put(&mut self, words: &[u32]) -> Option<(usize, u64)>;
}

/// A table's list (the port source's `Built`; the module comment).
#[derive(Default)]
pub(crate) struct Built {
    /// It holds a list.
    pub(crate) made: bool,
    stand: Stand,
    /// The counts its entries' words and work stand under.
    counts: Counts,
    /// The table's size in slots.
    pub(crate) count: u32,
    /// The entries its layout names, each its index in the table, its class
    /// (`crate::tablefill::CLASS_SHIFT`), how long its work done stands, whether
    /// its work is owed again at its next use and what its word is.
    pub(crate) entries: Vec<u32>,
    /// How many of `entries` are [`OWED`], and which, a bit by the entry's
    /// slot of the table.
    owed: u32,
    owing: Vec<u64>,
    /// By slot of the table, its entry's place in `entries` plus one (0: the
    /// layout names none there).
    pub(crate) at: Vec<u16>,
    /// The list: a word per slot, at least one.
    pub(crate) words: Vec<u32>,
    /// The slots whose word names bytes of the fed heap by their place.
    pub(crate) bytes: Vec<u32>,
    /// Where its words lie: the scratch chunk and the byte offset there.
    pub(crate) chunk: usize,
    pub(crate) offset: u64,
    /// A transient table's, for a build from the list of the fill before at
    /// this root slot: whether a list stood here when the fill now bound was
    /// bound ([`SlotTable::bound`]), the layout the list was built from, and
    /// by entry the 32 bytes of the record its word was found from (none
    /// past the heap's end).
    prior: bool,
    layout: u64,
    records: Vec<Option<[u64; 4]>>,
    /// The entries and the bytes' slots of the list before, while a build
    /// reads them (kept for their room).
    before: Vec<u32>,
    before_bytes: Vec<u32>,
    /// During the bind that built the list from the list before: the entries
    /// the build found anew, a bit by the entry's slot of the table.
    found: Vec<u64>,
}

/// How many of the entries of a table at `table` lie in a heap that ends at
/// `end`: the first so many. Entry k, at `table` + 32·k, lies in the heap
/// exactly when k < ceil((end − table) / 32). Past these an entry has no
/// record (the null slot).
pub(crate) fn entries_in(end: u64, table: u64) -> u32 {
    u32::try_from(end.saturating_sub(table).div_ceil(32)).unwrap_or(u32::MAX)
}

/// The class of a list's entry as the layout names it.
pub(crate) fn entry_kind(entry: u32) -> ResourceType {
    match entry >> tablefill::CLASS_SHIFT & 3 {
        tablefill::SRV => ResourceType::Srv,
        tablefill::UAV => ResourceType::Uav,
        _ => ResourceType::Cbv,
    }
}

/// A list's entry (its index and class) with what a walk found.
fn walked(entry: u32, found: &Entry) -> u32 {
    entry & !(3 << OWN_SHIFT | OWED | 3 << LASTS_SHIFT)
        | (found.own as u32) << OWN_SHIFT
        | if found.owed { OWED } else { 0 }
        | (found.lasts as u32) << LASTS_SHIFT
}

impl Built {
    /// Sets `owed` and `owing` by the entries that are [`OWED`].
    fn owe(&mut self) {
        self.owing.clear();
        self.owing.resize(self.words.len().div_ceil(64), 0);
        self.owed = 0;
        for &e in &self.entries {
            if e & OWED != 0 {
                let k = (e & tablefill::INDEX) as usize;
                self.owing[k / 64] |= 1 << (k % 64);
                self.owed += 1;
            }
        }
    }

    /// Whether the entry at slot `k` of the table is owed.
    fn owes(&self, k: u32) -> bool {
        self.owing.get(k as usize / 64).is_some_and(|w| w & 1 << (k % 64) != 0)
    }

    /// How many entries owe work now.
    pub(crate) fn owed(&self) -> u32 {
        self.owed
    }

    /// The list of `table` made to stand for a bind at `at`, under the
    /// counts `now`, for a stage that reads `reads`: built (from the list
    /// before where it can be), taken again, or its owed work done, as the
    /// port source's `State::stand`. `entries` puts the table's entries
    /// into its vector and gives the table's size (`tablefill::entries`).
    /// None: the stage cannot run (no description, no slot, no scratch).
    pub(crate) fn stand(
        &mut self,
        w: &mut impl Walker,
        at: Stand,
        table: Table,
        entries: impl FnOnce(&mut Vec<u32>) -> Option<u32>,
        now: Counts,
        reads: Reads<'_>,
    ) -> Option<()> {
        let stands = self.made && self.stand == at;
        let in_heap = table.in_heap;
        let title = |k: u32| (k < in_heap).then_some(table.first + k);
        let handle = |k: u32| table.handle + u64::from(k) * 32;
        if !stands {
            // Built from the list of the fill before at this root slot,
            // where that list would stand now but for the new fill: it stood
            // when this fill was bound, in the same part, host list, live
            // serial and view heap, with no kept view's slot moved since its
            // words were taken, and the layout is the same one and, read now,
            // names the same entries.
            let layout = match table.described {
                Described::Transient(layout) => layout,
                _ => 0,
            };
            let from_before = std::mem::take(&mut self.prior)
                && layout != 0
                && self.layout == layout
                && Stand { writes: self.stand.writes, ..at } == self.stand
                && self.counts.moved == now.moved;
            self.made = false;
            std::mem::swap(&mut self.entries, &mut self.before);
            std::mem::swap(&mut self.bytes, &mut self.before_bytes);
            self.entries.clear();
            self.bytes.clear();
            let count = entries(&mut self.entries)?;
            const SHAPE: u32 = tablefill::INDEX | 3 << tablefill::CLASS_SHIFT;
            let from_before = from_before
                && count == self.count
                && self.entries.len() == self.before.len()
                && self.entries.iter().zip(&self.before).all(|(e, old)| (e ^ old) & SHAPE == 0);
            if !from_before {
                self.words.clear();
                self.words.resize(count.max(1) as usize, w.null());
                self.at.clear();
                self.at.resize(self.words.len(), 0);
                self.records.clear();
                self.records.resize(self.entries.len(), None);
            }
            // What lasted until a count that moved is owed again by a carried
            // entry, as by a standing list's below.
            let emptied = (self.counts.buffers, self.counts.textures) != (now.buffers, now.textures);
            let opened = self.counts.objects != now.objects;
            // Whether a word is another than the list before had there (the
            // draws recorded before read that list where it lies).
            let mut changed = !from_before;
            let (mut carried, mut next_bytes) = (0u64, 0);
            self.found.clear();
            if from_before {
                self.found.resize(self.words.len().div_ceil(64), 0);
            }
            for i in 0..self.entries.len() {
                let e = self.entries[i];
                let k = e & tablefill::INDEX;
                let record = title(k).map(|_| w.record(handle(k)));
                // The entry of the list before, if its word was found from
                // this very record; and whether its word names bytes by their
                // place (the slots of those are in the entries' order).
                let before = (from_before && record.is_some() && self.records[i] == record).then(|| self.before[i]);
                let was_bytes = from_before && self.before_bytes.get(next_bytes) == Some(&k);
                next_bytes += usize::from(was_bytes);
                // Carried: a kept view's slot or the null slot, bytes' place,
                // the place of constants the card reads in place.
                let carries = |old: u32| match Own::of(old) {
                    Own::None => true,
                    Own::Place => was_bytes || self.words[k as usize] & darner_shader::emit::CONSTANTS_IN_HEAP != 0,
                    Own::View | Own::Refused => false,
                };
                let kept = match before {
                    Some(old) if carries(old) => {
                        self.entries[i] = match Lasts::of(old) {
                            Lasts::Counts if emptied => old | OWED,
                            Lasts::Opening if opened => old | OWED,
                            _ => old,
                        };
                        if was_bytes {
                            self.bytes.push(k);
                        }
                        carried += 1;
                        continue;
                    }
                    // A single slot of the list's own with a view of the
                    // record: taken again for the same record, as at a walk
                    // again. (A constant view's bytes are taken anew.)
                    Some(old) if Own::of(old) != Own::Place => Some((Own::of(old), self.words[k as usize])),
                    _ => None,
                };
                if from_before {
                    self.found[k as usize / 64] |= 1 << (k % 64);
                }
                let entry = match title(k).and_then(|_| w.bytes_word(handle(k))) {
                    Some(word) => {
                        self.bytes.push(k);
                        Entry { word, owed: false, lasts: Lasts::List, own: Own::Place }
                    }
                    None => w.list_entry(title(k), handle(k), entry_kind(e), reads.has(k), kept)?,
                };
                changed |= entry.word != self.words[k as usize];
                self.words[k as usize] = entry.word;
                self.at[k as usize] = i as u16 + 1;
                self.records[i] = record;
                self.entries[i] = walked(e, &entry);
            }
            self.owe();
            if changed {
                (self.chunk, self.offset) = w.put(&self.words)?;
            }
            self.stand = at;
            (self.counts, self.count, self.layout, self.made) = (now, count, layout, true);
            tablefill::add(
                if matches!(table.described, Described::Persistent(_)) { N::BuiltPersistent } else { N::BuiltTransient },
                1,
            );
            tablefill::add(N::Entries, self.entries.len() as u64);
            tablefill::add(N::Bytes, self.bytes.len() as u64);
            if !from_before {
                return Some(());
            }
            tablefill::add(N::Carries, 1);
            tablefill::add(N::Carried, carried);
            tablefill::add(N::CarriesInPlace, u64::from(!changed));
            // (The work owed by the carried entries this stage reads: below,
            // as a standing list's; not that of the entries found anew, whose
            // work this build did.)
        }
        if self.counts.moved != now.moved {
            // Taken again: a word that changed (a kept view's slot moved) is
            // written with the rest anew, as the draws recorded before read
            // the list where it lies.
            tablefill::add(N::Retaken, 1);
            let mut changed = false;
            for i in 0..self.entries.len() {
                let e = self.entries[i];
                let k = e & tablefill::INDEX;
                // (Bytes named by their place lie there for the run.)
                if self.bytes.contains(&k) {
                    continue;
                }
                let word = self.words[k as usize];
                let kept = match Own::of(e) {
                    Own::None => None,
                    own => Some((own, word)),
                };
                let Some(entry) = w.list_entry(title(k), handle(k), entry_kind(e), reads.has(k), kept) else {
                    self.made = false;
                    return None;
                };
                changed |= entry.word != word;
                self.words[k as usize] = entry.word;
                self.entries[i] = walked(e, &entry);
            }
            self.owe();
            if changed {
                let Some(place) = w.put(&self.words) else {
                    self.made = false;
                    return None;
                };
                (self.chunk, self.offset) = place;
            }
            self.counts = now;
            return Some(());
        }
        if self.counts != now {
            // What lasted until a count that moved is owed again: bits
            // emptied, a write lock on a buffer object opened.
            let emptied = (self.counts.buffers, self.counts.textures) != (now.buffers, now.textures);
            let opened = self.counts.objects != now.objects;
            if emptied {
                tablefill::add(N::Emptied, 1);
            }
            if opened {
                tablefill::add(N::Opened, 1);
            }
            for e in &mut self.entries {
                match Lasts::of(*e) {
                    Lasts::Counts if emptied => *e |= OWED,
                    Lasts::Opening if opened => *e |= OWED,
                    _ => {}
                }
            }
            self.owe();
            self.counts = now;
        }
        // Nothing owed by any entry: nothing to read.
        if self.owed == 0 {
            self.found.clear();
            if stands {
                tablefill::add(N::Found, 1);
                tablefill::add(N::Skipped, 1);
            }
            return Some(());
        }
        // The work owed by the entries this stage reads: those it names,
        // then those the bind selects beside them.
        let mut worked = 0;
        let mut work = |built: &mut Built, k: u32| {
            let i = usize::from(built.at[k as usize]) - 1;
            let e = built.entries[i];
            worked += 1;
            if let Some(lasts) = w.read_entry(title(k), built.words[k as usize], handle(k), entry_kind(e)) {
                built.entries[i] = e & !(OWED | 3 << LASTS_SHIFT) | (lasts as u32) << LASTS_SHIFT;
                built.owed -= 1;
                built.owing[k as usize / 64] &= !(1 << (k % 64));
            }
        };
        for at in 0..self.owing.len().min(reads.bits.len()) {
            let mut both = self.owing[at] & reads.bits[at] & !self.found.get(at).copied().unwrap_or(0);
            while both != 0 {
                work(self, at as u32 * 64 + both.trailing_zeros());
                both &= both - 1;
            }
        }
        for &k in reads.picks {
            if !reads.names(k) && self.owes(k) && !self.found.get(k as usize / 64).is_some_and(|w| w & 1 << (k % 64) != 0) {
                work(self, k);
            }
        }
        self.found.clear();
        if !stands {
            // (A list just built: not a bind of a standing list.)
        } else if worked == 0 {
            tablefill::add(N::Found, 1);
        } else {
            tablefill::add(N::Worked, 1);
            tablefill::add(N::WorkedEntries, worked);
        }
        Some(())
    }
}

/// The view table a root parameter has, as the title last bound it there:
/// its address, what describes it, and its list (the port source's
/// `SlotTable`).
#[derive(Default)]
pub(crate) struct SlotTable {
    pub(crate) table: u64,
    pub(crate) described: Described,
    pub(crate) built: Box<Built>,
}

impl SlotTable {
    /// The title bound the table at `handle` here: `noted` is the layout of
    /// the binding thread's fill of it, if it just filled it
    /// (`tablefill::noted`); else `unfilled` says what describes it
    /// (`tablefill::unfilled`), asked only for another table or one nothing
    /// described.
    pub(crate) fn bound(&mut self, handle: u64, noted: Option<u64>, unfilled: impl FnOnce(u64) -> Described) {
        if let Some(layout) = noted {
            // (Whether the list of the fill before stands: a build from it.)
            self.built.prior = self.built.made;
            (self.table, self.described, self.built.made) = (handle, Described::Transient(layout), false);
        } else if self.table != handle || self.described == Described::None {
            (self.table, self.described, self.built.made) = (handle, unfilled(handle), false);
        }
    }

    /// Forgotten (the draw state reset).
    pub(crate) fn forget(&mut self) {
        self.table = 0;
        self.described = Described::None;
        self.built.made = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const NULL: u32 = 999;

    /// A draw state as the lists see it: records by handle, the slot each
    /// record's view has, what is made readable and what each call did.
    #[derive(Default)]
    struct Fake {
        records: HashMap<u64, [u64; 4]>,
        slots: HashMap<[u64; 4], u32>,
        /// Records whose view is made in a single slot of the list's own.
        single: Vec<[u64; 4]>,
        next_single: u32,
        /// The answer of a read: how long the work stands.
        lasts: Option<Lasts>,
        list_entries: u32,
        read_entries: Vec<u64>,
        puts: u32,
    }

    impl Walker for Fake {
        fn null(&self) -> u32 {
            NULL
        }
        fn record(&self, handle: u64) -> [u64; 4] {
            self.records.get(&handle).copied().unwrap_or_default()
        }
        fn bytes_word(&mut self, _: u64) -> Option<u32> {
            None
        }
        fn list_entry(&mut self, title: Option<u32>, handle: u64, _: ResourceType, read: bool, kept: Option<(Own, u32)>) -> Option<Entry> {
            self.list_entries += 1;
            if title.is_none() {
                return Some(Entry { word: NULL, owed: false, lasts: Lasts::List, own: Own::None });
            }
            let record = self.record(handle);
            if self.single.contains(&record) {
                let word = match kept {
                    Some((Own::View, word)) => word,
                    _ => {
                        self.next_single += 1;
                        5000 + self.next_single
                    }
                };
                return Some(Entry { word, owed: !read, lasts: Lasts::Counts, own: Own::View });
            }
            let word = self.slots.get(&record).copied().unwrap_or(NULL);
            Some(Entry { word, owed: !read || self.lasts.is_none(), lasts: self.lasts.unwrap_or(Lasts::Counts), own: Own::None })
        }
        fn read_entry(&mut self, _: Option<u32>, _: u32, handle: u64, _: ResourceType) -> Option<Lasts> {
            self.read_entries.push(handle);
            self.lasts
        }
        fn put(&mut self, words: &[u32]) -> Option<(usize, u64)> {
            self.puts += 1;
            Some((1, u64::from(self.puts) * 4096 + words.len() as u64))
        }
    }

    const TABLE: u64 = 0x10_0000;

    fn record(n: u64) -> [u64; 4] {
        [n, n, 0, 0]
    }

    /// A table of `count` slots whose entries `ks` (each an SRV) hold
    /// records `n`, their views at slot 100 + n.
    fn fake(ks: &[(u32, u64)]) -> Fake {
        let mut f = Fake { lasts: Some(Lasts::Counts), ..Fake::default() };
        for &(k, n) in ks {
            f.records.insert(TABLE + u64::from(k) * 32, record(n));
            f.slots.insert(record(n), 100 + n as u32);
        }
        f
    }

    fn table(described: Described, in_heap: u32) -> Table {
        Table { handle: TABLE, first: 40, in_heap, described }
    }

    fn entries(ks: &'static [u32], count: u32) -> impl FnOnce(&mut Vec<u32>) -> Option<u32> {
        move |out| {
            out.extend(ks.iter().map(|&k| k | tablefill::SRV << tablefill::CLASS_SHIFT));
            Some(count)
        }
    }

    const STAND: Stand = Stand { part: 1, list: 2, live: 3, heap: 4, writes: 0 };
    const ALL: [Option<ResourceType>; 4] = [Some(ResourceType::Srv); 4];

    fn reads() -> Reads<'static> {
        Reads { named: &ALL, bits: &[0b1111], picks: &[] }
    }

    #[test]
    fn a_list_names_each_entrys_slot_and_null_past_the_heap() {
        let mut f = fake(&[(0, 1), (2, 3)]);
        let mut b = Built::default();
        b.stand(&mut f, STAND, table(Described::Persistent(0), 2), entries(&[0, 2], 4), Counts::default(), reads())
            .unwrap();
        // Entry 2 lies past the heap's end: the null slot. Slots no entry
        // names hold the null slot too.
        assert_eq!(b.words, vec![101, NULL, NULL, NULL]);
        assert_eq!(f.puts, 1);
        assert_eq!(b.owed(), 0, "the binding stage read them, their work stands");
        assert!(b.made);
    }

    #[test]
    fn a_standing_list_does_nothing_until_a_count_moves() {
        let mut f = fake(&[(0, 1), (1, 2)]);
        let mut b = Built::default();
        let t = table(Described::Persistent(0), 4);
        b.stand(&mut f, STAND, t, entries(&[0, 1], 2), Counts::default(), reads()).unwrap();
        let (walks, puts) = (f.list_entries, f.puts);
        b.stand(&mut f, STAND, t, |_| panic!("a standing list reads no layout"), Counts::default(), reads()).unwrap();
        assert_eq!((f.list_entries, f.puts), (walks, puts));
        assert!(f.read_entries.is_empty());
        // The draw state's texture bits emptied: the work is owed, and done
        // for the entries the stage reads, with no walk and no write.
        let now = Counts { textures: 1, ..Counts::default() };
        b.stand(&mut f, STAND, t, |_| None, now, reads()).unwrap();
        assert_eq!(f.read_entries.len(), 2);
        assert_eq!((f.list_entries, f.puts), (walks, puts));
        // A kept view's slot moved: the entries are taken again, and the
        // list written again only if a word changed.
        f.slots.insert(record(2), 777);
        let now = Counts { moved: 1, ..now };
        b.stand(&mut f, STAND, t, |_| None, now, reads()).unwrap();
        assert_eq!(b.words, vec![101, 777]);
        assert_eq!(f.puts, puts + 1);
        b.stand(&mut f, STAND, t, |_| None, Counts { moved: 2, ..now }, reads()).unwrap();
        assert_eq!(f.puts, puts + 1, "no word changed");
    }

    #[test]
    fn a_fill_builds_from_the_fill_before_where_records_are_the_same() {
        let mut f = fake(&[(0, 1), (1, 2), (2, 3)]);
        f.single.push(record(3));
        let mut slot = SlotTable::default();
        slot.bound(TABLE, Some(0xABC), |_| unreachable!());
        let t = table(slot.described, 4);
        slot.built.stand(&mut f, STAND, t, entries(&[0, 1, 2], 3), Counts::default(), reads()).unwrap();
        let single = slot.built.words[2];
        assert!(single > 5000);
        let walks = f.list_entries;
        // The title fills the table again: entry 1 holds another record.
        f.records.insert(TABLE + 32, record(9));
        f.slots.insert(record(9), 109);
        slot.bound(TABLE, Some(0xABC), |_| unreachable!());
        assert!(!slot.built.made && slot.built.prior);
        slot.built.stand(&mut f, STAND, t, entries(&[0, 1, 2], 3), Counts::default(), reads()).unwrap();
        // Entry 0 carried; entry 1 found anew; entry 2's single slot taken
        // again for the same record (walked, its word kept).
        assert_eq!(slot.built.words, vec![101, 109, single]);
        assert_eq!(f.list_entries, walks + 2);
        // Another layout: built whole.
        slot.bound(TABLE, Some(0xDEF), |_| unreachable!());
        let walks = f.list_entries;
        slot.built.stand(&mut f, STAND, table(slot.described, 4), entries(&[0, 1, 2], 3), Counts::default(), reads())
            .unwrap();
        assert_eq!(f.list_entries, walks + 3);
        assert_ne!(slot.built.words[2], single, "a list built whole makes its single slots anew");
    }

    #[test]
    fn a_list_stands_only_where_it_was_built() {
        let mut f = fake(&[(0, 1)]);
        let mut b = Built::default();
        let t = table(Described::Persistent(0), 4);
        b.stand(&mut f, STAND, t, entries(&[0], 1), Counts::default(), reads()).unwrap();
        for other in [
            Stand { part: 9, ..STAND },
            Stand { list: 9, ..STAND },
            Stand { live: 9, ..STAND },
            Stand { heap: 9, ..STAND },
            Stand { writes: 9, ..STAND },
        ] {
            let walks = f.list_entries;
            b.stand(&mut f, other, t, entries(&[0], 1), Counts::default(), reads()).unwrap();
            assert_eq!(f.list_entries, walks + 1, "{other:?}: built again");
            // (Back where it stood before, for the next.)
            b.stand(&mut f, STAND, t, entries(&[0], 1), Counts::default(), reads()).unwrap();
        }
    }

    #[test]
    fn owed_work_is_done_only_for_entries_the_stage_reads() {
        let mut f = fake(&[(0, 1), (1, 2), (3, 4)]);
        f.lasts = None;
        let mut b = Built::default();
        let t = table(Described::Persistent(0), 4);
        // A stage that reads entry 3 alone: 0 and 1 are walked unread, owed.
        let only_three = Reads { named: &ALL, bits: &[0b1000], picks: &[] };
        b.stand(&mut f, STAND, t, entries(&[0, 1, 3], 4), Counts::default(), only_three).unwrap();
        assert_eq!(b.owed(), 3, "with no steady answer every entry stays owed");
        f.read_entries.clear();
        b.stand(&mut f, STAND, t, |_| None, Counts::default(), only_three).unwrap();
        assert_eq!(f.read_entries, vec![TABLE + 3 * 32]);
        // A pick beside the named ones.
        f.read_entries.clear();
        let picked = Reads { named: &[], bits: &[], picks: &[1] };
        b.stand(&mut f, STAND, t, |_| None, Counts::default(), picked).unwrap();
        assert_eq!(f.read_entries, vec![TABLE + 32]);
    }

    #[test]
    fn entry_words_keep_index_class_and_what_a_walk_found() {
        let e = 7 | tablefill::UAV << tablefill::CLASS_SHIFT;
        let w = walked(e, &Entry { word: 1, owed: true, lasts: Lasts::Opening, own: Own::Refused });
        assert_eq!(w & tablefill::INDEX, 7);
        assert_eq!(entry_kind(w), ResourceType::Uav);
        assert_eq!(Own::of(w), Own::Refused);
        assert_eq!(Lasts::of(w), Lasts::Opening);
        assert!(w & OWED != 0);
        let w = walked(w, &Entry { word: 1, owed: false, lasts: Lasts::List, own: Own::Place });
        assert_eq!((Own::of(w), Lasts::of(w), w & OWED), (Own::Place, Lasts::List, 0));
        assert_eq!(w & tablefill::INDEX, 7);
    }

    #[test]
    fn entries_in_counts_those_below_the_heaps_end() {
        assert_eq!(entries_in(0x1000, 0x1000), 0);
        assert_eq!(entries_in(0x1020, 0x1000), 1);
        assert_eq!(entries_in(0x1021, 0x1000), 2);
        assert_eq!(entries_in(0x1000, 0x2000), 0);
    }
}
