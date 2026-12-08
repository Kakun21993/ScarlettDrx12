//! The machine's processors as one description, read once and aware of processor groups:
//! each core with its efficiency class and its logical processors (group, number, CPU-set
//! id). From it: which kind of processor a thread is on ([`here`], for the list line of
//! `crate::list::thin`) and where the threads that translate lists are asked to run
//! (`DARNER_LIST_CORES`, [`place_list_thread`]).
//!
//! `DARNER_TITLE_CORES=workers` (default `free`, nothing done): each of the game's worker
//! threads alone on an efficiency core of its own ([`place_title_worker`], asked by
//! `darner-hle`'s `SetThreadGroupAffinity` when a thread asks for the workers' console
//! processors). Measured on 8 performance cores with 2 logical processors each and 16
//! efficiency cores: the game's eight workers wake about 6,000 times a second each for jobs of
//! about 100 us, Windows moves them between cores at every wake, 65-91 % of their time is on
//! efficiency cores anyway, at 0.32-0.38 instructions a cycle, and together they need 92-105 ms
//! of processor time a frame, which bounds the frame. A core of its own keeps each worker's
//! cache warm; the core is taken out of the process's default sets, as a single-core
//! selection that is not exclusive would make the worker wait behind whatever sits there.
//!
//! The rest of `crate::cores` reads group 0 only, as tuples; this reads every group.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// A logical processor: its group, its number in the group and its CPU-set id (0: none known).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Logical {
    pub(crate) group: u16,
    pub(crate) number: u8,
    pub(crate) set: u32,
}

/// A core: its efficiency class (higher is faster) and its logical processors in order,
/// the first one first.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct Core {
    pub(crate) class: u8,
    pub(crate) logical: Vec<Logical>,
}

/// The kinds a logical processor is told as ([`Machine::kind`]), as indexes.
pub(crate) const P_FIRST: usize = 0;
pub(crate) const P_SECOND: usize = 1;
pub(crate) const E: usize = 2;
pub(crate) const UNKNOWN: usize = 3;
pub(crate) const KINDS: usize = 4;
pub(crate) const KIND_NAMES: [&str; KINDS] = ["P first", "P second", "E", "unknown"];

/// The machine as read.
pub(crate) struct Machine {
    cores: Vec<Core>,
    /// The performance class: the highest present (on a machine with one class every core is of it).
    best: u8,
    /// The kind of each logical processor, by group then number.
    kinds: Vec<[u8; 64]>,
}

impl Machine {
    /// From its cores, each with its class and logical processors (group, number), and the
    /// system's CPU sets (group, number, id).
    pub(crate) fn new(cores: Vec<(u8, Vec<(u16, u8)>)>, sets: &[(u16, u8, u32)]) -> Self {
        let set_of = |g: u16, n: u8| sets.iter().find(|s| s.0 == g && s.1 == n).map_or(0, |s| s.2);
        let mut cores: Vec<Core> = cores
            .into_iter()
            .filter(|c| !c.1.is_empty())
            .map(|(class, mut lps)| {
                lps.sort_unstable();
                Core { class, logical: lps.into_iter().map(|(group, number)| Logical { group, number, set: set_of(group, number) }).collect() }
            })
            .collect();
        cores.sort_by_key(|c| (c.logical[0].group, c.logical[0].number));
        let best = cores.iter().map(|c| c.class).max().unwrap_or(0);
        let groups = cores.iter().flat_map(|c| &c.logical).map(|l| usize::from(l.group) + 1).max().unwrap_or(0);
        let mut kinds = vec![[UNKNOWN as u8; 64]; groups];
        for c in &cores {
            for (i, l) in c.logical.iter().enumerate() {
                let kind = match (c.class == best, i) {
                    (true, 0) => P_FIRST,
                    (true, _) => P_SECOND,
                    (false, _) => E,
                };
                if let Some(at) = kinds[usize::from(l.group)].get_mut(usize::from(l.number)) {
                    *at = kind as u8;
                }
            }
        }
        Machine { cores, best, kinds }
    }

    /// The kind of logical processor `number` of `group`.
    #[inline]
    pub(crate) fn kind(&self, group: u16, number: u8) -> usize {
        self.kinds.get(usize::from(group)).and_then(|g| g.get(usize::from(number))).map_or(UNKNOWN, |&k| usize::from(k))
    }

    /// The performance cores, in order of their first logical processor.
    pub(crate) fn performance(&self) -> impl Iterator<Item = &Core> {
        self.cores.iter().filter(|c| c.class == self.best)
    }

    /// The logical processors of the other cores.
    pub(crate) fn efficiency(&self) -> impl Iterator<Item = &Logical> {
        self.cores.iter().filter(|c| c.class != self.best).flat_map(|c| &c.logical)
    }

    /// Performance cores, logical processors on them, efficiency cores, logical processors on those.
    pub(crate) fn counts(&self) -> [usize; 4] {
        let e = self.cores.iter().filter(|c| c.class != self.best).count();
        [self.performance().count(), self.performance().map(|c| c.logical.len()).sum(), e, self.efficiency().count()]
    }

    /// The cores of which the process may use a logical processor: those in `allowed` (a
    /// group and its affinity mask; `None`: all). The idea of sizing pools by the cores inside
    /// the process's mask and by their kind is Gimzzy-Larp 2.0.0's (`larp-gpu/src/cpus.rs`,
    /// GPL-3.0-or-later); the rule ([`Usable::units`]) is ours.
    pub(crate) fn usable(&self, allowed: Option<(u16, usize)>) -> Usable {
        let ok = |l: &Logical| allowed.is_none_or(|(g, mask)| l.group == g && mask >> l.number & 1 != 0);
        let mut usable = Usable { p: 0, e: 0, logical: 0 };
        for c in self.cores.iter().filter(|c| c.logical.iter().any(ok)) {
            usable.logical += c.logical.iter().filter(|l| ok(l)).count();
            if c.class == self.best {
                usable.p += 1;
            } else {
                usable.e += 1;
            }
        }
        usable
    }

    /// The CPU sets a list thread is given under `how`: `None` for [`Placement::Free`], or where
    /// a set id is not known or there is none.
    pub(crate) fn selection(&self, how: Placement) -> Option<Vec<u32>> {
        let ids: Vec<u32> = match how {
            Placement::Free => return None,
            Placement::P | Placement::Spread => self.performance().flat_map(|c| &c.logical).map(|l| l.set).collect(),
            Placement::P1 => self.performance().map(|c| c.logical[0].set).collect(),
        };
        (!ids.is_empty() && ids.iter().all(|&id| id != 0)).then_some(ids)
    }

    /// The logical processor list thread `k` prefers under [`Placement::Spread`]: the first of
    /// performance core `k` modulo their number, among those of the thread's own `group` where
    /// it has any (an ideal processor outside the thread's group is refused).
    pub(crate) fn ideal(&self, k: usize, group: Option<u16>) -> Option<Logical> {
        let mut cores: Vec<&Core> = self.performance().filter(|c| Some(c.logical[0].group) == group).collect();
        if cores.is_empty() {
            cores = self.performance().collect();
        }
        cores.get(k % cores.len().max(1)).map(|c| c.logical[0])
    }

    /// The process's default CPU sets under `how`: `None` for [`ProcessCores::Free`], or where a
    /// set id is not known or there is none.
    pub(crate) fn process_selection(&self, how: ProcessCores) -> Option<Vec<u32>> {
        let first = self.performance().map(|c| c.logical[0].set);
        let ids: Vec<u32> = match how {
            ProcessCores::Free | ProcessCores::Reserve => return None,
            ProcessCores::NoSmt => first.chain(self.efficiency().map(|l| l.set)).collect(),
            ProcessCores::P1Only => first.collect(),
        };
        (!ids.is_empty() && ids.iter().all(|&id| id != 0)).then_some(ids)
    }

    /// How many performance cores [`ProcessCores::Reserve`] keeps for `threads` list threads:
    /// `asked` (`DARNER_RESERVE_CORES`) up to all but one; else none on a machine of one class
    /// or with fewer than 4 performance cores, and otherwise as many as there are threads, with
    /// `max(2, performance cores / 4)` left to the rest of the process.
    pub(crate) fn reserved_count(&self, threads: usize, asked: Option<usize>) -> usize {
        let [p, _, e, _] = self.counts();
        match asked {
            Some(n) => n.min(p.saturating_sub(1)),
            None if e == 0 || p < 4 => 0,
            None => threads.min(p - (p / 4).max(2)),
        }
    }

    /// The `count` performance cores reserved for the list threads: the last ones, less the
    /// core whose logical processor has set id `avoid` (the submitting thread's own), in the
    /// machine's order; and the process's default sets, every logical processor but theirs.
    /// `None` for no core, or where a set id is not known.
    pub(crate) fn reserve(&self, count: usize, avoid: Option<u32>) -> Option<Reserved> {
        let mut cores: Vec<&Core> =
            self.performance().filter(|c| avoid.is_none_or(|a| c.logical.iter().all(|l| l.set != a))).collect();
        let cores = cores.split_off(cores.len().saturating_sub(count));
        let firsts: Vec<Logical> = cores.iter().map(|c| c.logical[0]).collect();
        let process: Vec<u32> = self
            .cores
            .iter()
            .filter(|c| !cores.iter().any(|r| std::ptr::eq(*r, *c)))
            .flat_map(|c| &c.logical)
            .map(|l| l.set)
            .collect();
        let known = self.cores.iter().flat_map(|c| &c.logical).all(|l| l.set != 0);
        (!firsts.is_empty() && !process.is_empty() && known).then_some(Reserved { firsts, process })
    }

    /// The logical processors the game's worker threads are given, one each
    /// (`DARNER_TITLE_CORES=workers`, [`place_title_worker`]): of the efficiency cores with a
    /// logical processor in `allowed` (a group and its affinity mask; `None`: all), the last
    /// ones, `asked` of them (`DARNER_TITLE_WORKER_CORES`, up to all) or else `E - max(2, E / 4)`
    /// of the `E` usable, the first ones left to the rest of the process. `None` on a machine of
    /// one class, with fewer than 4 usable efficiency cores, with a set id not known or with
    /// several processor groups ([`Machine::why_no_workers`] says which).
    pub(crate) fn worker_cores(&self, allowed: Option<(u16, usize)>, asked: Option<usize>) -> Option<Vec<Logical>> {
        if self.why_no_workers(allowed).is_some() {
            return None;
        }
        let mut e = self.usable_efficiency(allowed);
        let n = asked.map_or(e.len() - (e.len() / 4).max(2), |n| n.min(e.len()));
        let workers = e.split_off(e.len() - n);
        (!workers.is_empty()).then_some(workers)
    }

    /// The first logical processor in `allowed` of each efficiency core that has one.
    fn usable_efficiency(&self, allowed: Option<(u16, usize)>) -> Vec<Logical> {
        let ok = |l: &&Logical| allowed.is_none_or(|(g, mask)| l.group == g && mask >> l.number & 1 != 0);
        self.cores.iter().filter(|c| c.class != self.best).filter_map(|c| c.logical.iter().find(ok).copied()).collect()
    }

    /// Why [`Machine::worker_cores`] gives none for `allowed`; `None` where it gives some
    /// (unless asked for none).
    pub(crate) fn why_no_workers(&self, allowed: Option<(u16, usize)>) -> Option<&'static str> {
        if self.kinds.len() > 1 {
            Some("the machine has several processor groups")
        } else if self.cores.iter().flat_map(|c| &c.logical).any(|l| l.set == 0) {
            Some("a CPU-set id is not known")
        } else if self.cores.iter().all(|c| c.class == self.best) {
            Some("the machine has one class of core")
        } else if self.usable_efficiency(allowed).len() < 4 {
            Some("fewer than 4 efficiency cores are inside the process's affinity mask")
        } else {
            None
        }
    }

    /// The set ids of the logical processors in `allowed` (a group and its mask; `None`: all).
    pub(crate) fn allowed_sets(&self, allowed: Option<(u16, usize)>) -> Vec<u32> {
        let ok = |l: &&Logical| allowed.is_none_or(|(g, mask)| l.group == g && mask >> l.number & 1 != 0);
        self.cores.iter().flat_map(|c| &c.logical).filter(ok).map(|l| l.set).collect()
    }

    /// For each logical processor, by group then number: whether another logical processor of
    /// its core is in `allowed` (set ids; `None`: all are).
    pub(crate) fn siblings_allowed(&self, allowed: Option<&[u32]>) -> Vec<[bool; 64]> {
        let mut table = vec![[false; 64]; self.kinds.len()];
        for c in &self.cores {
            for l in &c.logical {
                let beside = c.logical.iter().any(|o| o != l && allowed.is_none_or(|a| a.contains(&o.set)));
                if let Some(at) = table[usize::from(l.group)].get_mut(usize::from(l.number)) {
                    *at = beside;
                }
            }
        }
        table
    }
}

/// The cores the process may use ([`Machine::usable`]): performance cores with a usable
/// logical processor, and usable efficiency cores (on a machine of one class every core is a
/// performance core), and the usable logical processors on all of them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Usable {
    pub(crate) p: usize,
    pub(crate) e: usize,
    pub(crate) logical: usize,
}

impl Usable {
    /// Work units: `p + e / 4`, four efficiency cores counted as one performance core.
    pub(crate) fn units(self) -> usize {
        self.p + self.e / 4
    }

    /// A pool's default count: the work units within the pool's `bounds`.
    pub(crate) fn threads(self, bounds: std::ops::RangeInclusive<usize>) -> usize {
        self.units().clamp(*bounds.start(), *bounds.end())
    }

    /// [`Usable::threads`], never more than `old` (a pool's rule from the logical processors,
    /// as before the work units) gives for the usable logical processors.
    pub(crate) fn capped(self, bounds: std::ops::RangeInclusive<usize>, old: fn(usize) -> usize) -> usize {
        self.threads(bounds).min(old(self.logical))
    }

    /// The game's recording threads a rule from the machine would run: 8 from 8 work units,
    /// 6 from 6, else `None` (the game's own count). Applied where `DARNER_RECORDING_THREADS` is
    /// unset (apps/darner `subrender`); set, it decides.
    pub(crate) fn recording(self) -> Option<usize> {
        match self.units() {
            8.. => Some(8),
            6.. => Some(6),
            _ => None,
        }
    }
}

/// The process's affinity mask at start and its group, or `None` where it allows every
/// logical processor or is not told.
fn affinity() -> Option<(u16, usize)> {
    use windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentThread, GetProcessAffinityMask, GetThreadGroupAffinity};
    let (mut ours, mut all) = (0usize, 0usize);
    // SAFETY: this process's own masks into locals.
    if unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut ours, &mut all) } == 0 || ours == 0 || ours == all {
        return None;
    }
    let mut group = GROUP_AFFINITY::default();
    // SAFETY: our own thread and a valid out pointer; the mask names the thread's group.
    let told = unsafe { GetThreadGroupAffinity(GetCurrentThread(), &mut group) } != 0;
    Some((if told { group.Group } else { 0 }, ours))
}

/// The cores this process may use, read once at the first call; `None` where the machine is not known.
pub(crate) fn usable() -> Option<Usable> {
    static USABLE: OnceLock<Option<Usable>> = OnceLock::new();
    *USABLE.get_or_init(|| machine().map(|m| m.usable(affinity())))
}

/// A pool's default count within `bounds`, and why: from the machine's work units, no more
/// than `cap` (the pool's old rule from the logical processors and its name) gives for the
/// usable logical processors; or, where the machine is not known, `fallback()` (the old rule
/// from `available_parallelism`).
pub(crate) fn pool_default(
    bounds: std::ops::RangeInclusive<usize>,
    cap: Option<(fn(usize) -> usize, &str)>,
    fallback: impl FnOnce() -> (usize, String),
) -> (usize, String) {
    let Some(u) = usable() else {
        let (n, why) = fallback();
        return (n, format!("the machine not known: {why}"));
    };
    let from_units = u.threads(bounds.clone());
    let mut why = format!(
        "from the machine: {} performance cores + {} efficiency cores usable, {} work units, {}..={}",
        u.p,
        u.e,
        u.units(),
        bounds.start(),
        bounds.end()
    );
    let Some((old, name)) = cap else { return (from_units, why) };
    let capped = u.capped(bounds, old);
    if capped < from_units {
        why += &format!(" would give {from_units}; {capped} from {name} of the {} usable logical processors, the smaller", u.logical);
    }
    (capped, why)
}

/// What the process's default CPU sets are (`DARNER_PROCESS_CORES`): threads without a
/// selection of their own run there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ProcessCores {
    /// As without the switch: nothing set.
    Free,
    /// The first logical processor of each performance core and every efficiency one: no
    /// second logical processor of a performance core.
    NoSmt,
    /// Only the first logical processor of each performance core.
    P1Only,
    /// Whole performance cores reserved for the list threads ([`Machine::reserved_count`],
    /// [`Machine::reserve`]): list thread `k` on the first logical processor of reserved core
    /// `k`, its sibling left idle; every other thread of the process on the other cores.
    Reserve,
}

/// The cores [`ProcessCores::Reserve`] keeps for the list threads.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct Reserved {
    /// The first logical processor of each reserved core, in the machine's order: list thread `k` takes the `k`-th.
    pub(crate) firsts: Vec<Logical>,
    /// The process's default sets: every logical processor but those of the reserved cores.
    pub(crate) process: Vec<u32>,
}

fn parse_process(v: Option<&str>) -> Option<ProcessCores> {
    match v.map(str::trim) {
        None | Some("") | Some("free") => Some(ProcessCores::Free),
        Some("nosmt") => Some(ProcessCores::NoSmt),
        Some("p1only") => Some(ProcessCores::P1Only),
        Some("reserve") => Some(ProcessCores::Reserve),
        Some(_) => None,
    }
}

/// `DARNER_PROCESS_CORES`, read once: `free` (the default), `nosmt`, `p1only` or `reserve`;
/// another value is warned of and means `free`.
pub(crate) fn process_cores() -> ProcessCores {
    static HOW: OnceLock<ProcessCores> = OnceLock::new();
    *HOW.get_or_init(|| {
        let v = std::env::var("DARNER_PROCESS_CORES").ok();
        parse_process(v.as_deref()).unwrap_or_else(|| {
            tracing::warn!("DARNER_PROCESS_CORES={} is none of free, nosmt, p1only and reserve; free", v.unwrap_or_default());
            ProcessCores::Free
        })
    })
}

/// The first logical processor of each core reserved for the list threads, once
/// [`place_process_cores`] applied `DARNER_PROCESS_CORES=reserve`.
static RESERVED: OnceLock<Vec<Logical>> = OnceLock::new();

/// The cores to reserve on `m` (`DARNER_PROCESS_CORES=reserve`), or `None` (said why) to run as `free`.
fn reserve_on(m: &Machine) -> Option<Reserved> {
    let (threads, _) = crate::list::thin::threads();
    let asked = std::env::var("DARNER_RESERVE_CORES").ok().and_then(|v| v.trim().parse::<usize>().ok());
    let count = m.reserved_count(threads, asked);
    if count == 0 {
        let [p, _, e, _] = m.counts();
        tracing::info!("no performance core reserved for the {threads} list threads ({p} performance cores, {e} efficiency cores, DARNER_RESERVE_CORES={asked:?}): as free (DARNER_PROCESS_CORES=reserve)");
        return None;
    }
    let submit = super::SUBMIT_SET.load(std::sync::atomic::Ordering::Acquire);
    let reserved = m.reserve(count, (submit != 0).then_some(submit));
    if reserved.is_none() {
        tracing::warn!("DARNER_PROCESS_CORES=reserve not applied: no CPU sets known for the cores; as free");
    }
    reserved
}

/// The process's default CPU sets as `DARNER_PROCESS_CORES` says, before the title's threads
/// start (threads with a selection of their own, as the list threads under `DARNER_LIST_CORES`,
/// keep it); nothing under `free` (the default), nor where `crate::cores` set them already.
pub(crate) fn place_process_cores() {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessDefaultCpuSets};
    let how = process_cores();
    if how == ProcessCores::Free {
        return;
    }
    if super::PROCESS_SETS.get().is_some() {
        tracing::warn!(?how, "DARNER_PROCESS_CORES not applied: the process's sets are set already (DARNER_CACHE_CORES or DARNER_SUBMIT_CORE_ALONE)");
        return;
    }
    let Some(m) = machine() else {
        tracing::warn!(?how, "DARNER_PROCESS_CORES not applied: the machine is not known");
        return;
    };
    let (ids, firsts) = if how == ProcessCores::Reserve {
        let Some(r) = reserve_on(m) else { return };
        (r.process, r.firsts)
    } else {
        let Some(ids) = m.process_selection(how) else {
            tracing::warn!(?how, "DARNER_PROCESS_CORES not applied: no CPU sets known for the cores");
            return;
        };
        (ids, Vec::new())
    };
    // SAFETY: our own process and a list of the system's own set ids.
    if unsafe { SetProcessDefaultCpuSets(GetCurrentProcess(), ids.as_ptr(), ids.len() as u32) } == 0 {
        tracing::warn!(?how, error = %std::io::Error::last_os_error(), "DARNER_PROCESS_CORES not applied: the process's sets were refused");
        return;
    }
    let all = m.cores.iter().map(|c| c.logical.len()).sum::<usize>();
    if firsts.is_empty() {
        tracing::info!("the process's threads without a selection of their own run on {} of {all} logical processors (DARNER_PROCESS_CORES={how:?})", ids.len());
    } else {
        let at: Vec<String> =
            firsts.iter().map(|l| if l.group == 0 { l.number.to_string() } else { format!("{}:{}", l.group, l.number) }).collect();
        tracing::info!(
            "performance cores at logical processors {} reserved for {} list threads, a logical processor each with its sibling left idle; the process's other threads run on {} of {all} logical processors (DARNER_PROCESS_CORES=reserve)",
            at.join(", "),
            firsts.len(),
            ids.len()
        );
        if placement() != Placement::Free {
            tracing::info!("DARNER_LIST_CORES={:?} ignored for the list threads: DARNER_PROCESS_CORES=reserve places them", placement());
        }
    }
    let _ = super::PROCESS_SETS.set(ids);
    if !firsts.is_empty() {
        let _ = RESERVED.set(firsts);
        super::LISTS_RESERVED.store(true, std::sync::atomic::Ordering::Release);
    }
}

/// Under `DARNER_PROCESS_CORES=reserve`: list thread `k` on the first logical processor of
/// reserved core `k`; the threads past the reserved cores keep the process's sets.
fn place_on_reserved(k: usize, firsts: &[Logical]) {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadSelectedCpuSets};
    let Some(l) = firsts.get(k) else { return };
    let ids = [l.set];
    // SAFETY: our own thread and a system set id.
    if unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), 1) } == 0 {
        tracing::warn!(k, error = %std::io::Error::last_os_error(), "list thread not placed on its reserved core (DARNER_PROCESS_CORES=reserve)");
        return;
    }
    tracing::debug!(k, group = l.group, number = l.number, "list thread placed on its reserved core (DARNER_PROCESS_CORES=reserve)");
}

/// Whether another logical processor of the calling thread's core is one the process's
/// threads may run on (its default sets; all where none are set), for the processor `here`
/// told: by group and number.
fn sibling_allowed(group: u16, number: u8) -> bool {
    static TABLE: OnceLock<Vec<[bool; 64]>> = OnceLock::new();
    let table = TABLE.get_or_init(|| machine().map_or_else(Vec::new, |m| m.siblings_allowed(super::PROCESS_SETS.get().map(Vec::as_slice))));
    table.get(usize::from(group)).and_then(|g| g.get(usize::from(number))).copied().unwrap_or(false)
}

/// Where the list threads are asked to run (`DARNER_LIST_CORES`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Placement {
    /// As without the switch: nothing asked.
    Free,
    /// A CPU-set selection of the performance cores' logical processors (soft, unlike an affinity mask).
    P,
    /// Only the first logical processor of each performance core.
    P1,
    /// [`Placement::P`], and list thread `k` prefers performance core `k` ([`Machine::ideal`]).
    Spread,
}

/// `DARNER_LIST_CORES` as text: `None` for a value that is none of the four.
fn parse(v: Option<&str>) -> Option<Placement> {
    match v.map(str::trim) {
        None | Some("") | Some("free") => Some(Placement::Free),
        Some("p") => Some(Placement::P),
        Some("p1") => Some(Placement::P1),
        Some("spread") => Some(Placement::Spread),
        Some(_) => None,
    }
}

/// `DARNER_LIST_CORES`, read once: `free` (the default), `p`, `p1` or `spread`; another value
/// is warned of and means `free`.
pub(crate) fn placement() -> Placement {
    static HOW: OnceLock<Placement> = OnceLock::new();
    *HOW.get_or_init(|| {
        let v = std::env::var("DARNER_LIST_CORES").ok();
        parse(v.as_deref()).unwrap_or_else(|| {
            tracing::warn!("list threads: DARNER_LIST_CORES={} is none of free, p, p1 and spread; free", v.unwrap_or_default());
            Placement::Free
        })
    })
}

/// This machine, read once; `None` (warned of once) where the system's answers could not be read.
pub(crate) fn machine() -> Option<&'static Machine> {
    static MACHINE: OnceLock<Option<Machine>> = OnceLock::new();
    MACHINE
        .get_or_init(|| match (cores(), sets()) {
            (Some(cores), Some(sets)) if !cores.is_empty() => Some(Machine::new(cores, &sets)),
            _ => {
                tracing::warn!(error = %std::io::Error::last_os_error(), "the machine's processors could not be read: list threads not told by kind nor placed");
                None
            }
        })
        .as_ref()
}

/// The kind of logical processor the calling thread is on now, and whether another logical
/// processor of its core is one the process's threads may run on (one `GetCurrentProcessorNumberEx`).
#[inline]
pub(crate) fn here() -> (usize, bool) {
    use windows_sys::Win32::System::Kernel::PROCESSOR_NUMBER;
    use windows_sys::Win32::System::Threading::GetCurrentProcessorNumberEx;
    let Some(m) = machine() else { return (UNKNOWN, false) };
    let mut n = PROCESSOR_NUMBER::default();
    // SAFETY: a valid out pointer.
    unsafe { GetCurrentProcessorNumberEx(&mut n) };
    (m.kind(n.Group, n.Number), sibling_allowed(n.Group, n.Number))
}

/// The cores: each one's efficiency class and logical processors (`GetLogicalProcessorInformationEx`,
/// `RelationProcessorCore`, every group).
fn cores() -> Option<Vec<(u8, Vec<(u16, u8)>)>> {
    use windows_sys::Win32::System::SystemInformation::{
        GROUP_AFFINITY, GetLogicalProcessorInformationEx, PROCESSOR_RELATIONSHIP, RelationProcessorCore,
        SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
    };
    let mut bytes = 0u32;
    // SAFETY: a size query, then the call into a buffer of that size.
    unsafe { GetLogicalProcessorInformationEx(RelationProcessorCore, std::ptr::null_mut(), &mut bytes) };
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
    // SAFETY: as above; the buffer holds `bytes` bytes, aligned for the records.
    if unsafe { GetLogicalProcessorInformationEx(RelationProcessorCore, buffer.as_mut_ptr().cast(), &mut bytes) } == 0 {
        return None;
    }
    let (start, bytes) = (buffer.as_ptr().cast::<u8>(), bytes as usize);
    // A record is shorter than its type (a union of the kinds): its fields are read one by one.
    let body = std::mem::offset_of!(SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX, Anonymous);
    let class_at = body + std::mem::offset_of!(PROCESSOR_RELATIONSHIP, EfficiencyClass);
    let count_at = body + std::mem::offset_of!(PROCESSOR_RELATIONSHIP, GroupCount);
    let masks_at = body + std::mem::offset_of!(PROCESSOR_RELATIONSHIP, GroupMask);
    let mut cores = Vec::new();
    let mut at = 0usize;
    while at + masks_at <= bytes {
        // SAFETY: a record's relationship and size, inside the buffer.
        let (relationship, size) = unsafe { (start.add(at).cast::<i32>().read_unaligned(), start.add(at + 4).cast::<u32>().read_unaligned() as usize) };
        if size == 0 || at + size > bytes {
            break;
        }
        if relationship == RelationProcessorCore {
            // SAFETY: a core's record, whole inside the buffer: its class, its masks' count and each mask within its size.
            unsafe {
                let class = start.add(at + class_at).read();
                let count = usize::from(start.add(at + count_at).cast::<u16>().read_unaligned());
                let mut lps = Vec::new();
                for i in 0..count {
                    let off = at + masks_at + i * size_of::<GROUP_AFFINITY>();
                    if off + size_of::<GROUP_AFFINITY>() > at + size {
                        break;
                    }
                    let mask = start.add(off).cast::<GROUP_AFFINITY>().read_unaligned();
                    lps.extend((0..usize::BITS as u8).filter(|&n| mask.Mask >> n & 1 != 0).map(|n| (mask.Group, n)));
                }
                cores.push((class, lps));
            }
        }
        at += size;
    }
    Some(cores)
}

/// The system's CPU sets: group, logical processor and id of each (`GetSystemCpuSetInformation`, every group).
fn sets() -> Option<Vec<(u16, u8, u32)>> {
    use windows_sys::Win32::System::SystemInformation::{GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut bytes = 0u32;
    // SAFETY: a size query, then the call into a buffer of that size.
    unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut bytes, GetCurrentProcess(), 0) };
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
    // SAFETY: as above; the buffer holds `bytes` bytes, aligned for the records.
    if unsafe { GetSystemCpuSetInformation(buffer.as_mut_ptr().cast(), bytes, &mut bytes, GetCurrentProcess(), 0) } == 0 {
        return None;
    }
    let mut sets = Vec::new();
    let mut at = 0usize;
    while at + size_of::<SYSTEM_CPU_SET_INFORMATION>() <= bytes as usize {
        // SAFETY: a record inside the buffer; each says its own size.
        let info = unsafe { &*(buffer.as_ptr().cast::<u8>().add(at).cast::<SYSTEM_CPU_SET_INFORMATION>()) };
        if info.Size == 0 {
            break;
        }
        // SAFETY: the record's type is CpuSet (the only one there is).
        let set = unsafe { &info.Anonymous.CpuSet };
        sets.push((set.Group, set.LogicalProcessorIndex, set.Id));
        at += info.Size as usize;
    }
    Some(sets)
}

/// The startup line: the machine as read (counts only), the list threads started and why,
/// and the placement; and once, what a rule from the machine gives the game's recording threads.
pub(crate) fn list_threads_line(threads: usize, why: &str) {
    let how = placement();
    match machine() {
        Some(m) => {
            let [p, p_lps, e, e_lps] = m.counts();
            tracing::info!(
                "list threads: the machine has {p} performance cores ({p_lps} logical processors on them) and {e} efficiency cores ({e_lps} logical processors); {threads} list threads started ({why}); placement DARNER_LIST_CORES={how:?}, DARNER_PROCESS_CORES={:?}",
                process_cores()
            );
            if let Some(u) = usable() {
                let rule = u.recording().map_or_else(|| "the game's own count".to_owned(), |n| n.to_string());
                tracing::info!(
                    "recording threads: a rule from the machine (8 from 8 work units, 6 from 6, else the game's own) gives {rule} ({} work units); applied where DARNER_RECORDING_THREADS is unset (the hook's own line says what was placed)",
                    u.units()
                );
            }
        }
        None => tracing::info!("list threads: the machine's processors are not known; {threads} list threads started ({why}); placement DARNER_LIST_CORES={how:?}"),
    }
}

/// Set once any list thread could not be placed: the rest are left free.
static GAVE_UP: AtomicBool = AtomicBool::new(false);

fn give_up(why: &str) {
    if !GAVE_UP.swap(true, Relaxed) {
        tracing::warn!(why, error = %std::io::Error::last_os_error(), "list threads: DARNER_LIST_CORES not applied, free from here on");
    }
}

/// Asks the system to run the calling list thread, number `k`, as `DARNER_LIST_CORES` says;
/// nothing under `free` (the default). Where cores are reserved for the list threads
/// (`DARNER_PROCESS_CORES=reserve`) on its own instead, whatever `DARNER_LIST_CORES` says.
pub(crate) fn place_list_thread(k: usize) {
    use windows_sys::Win32::System::Kernel::PROCESSOR_NUMBER;
    use windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadGroupAffinity, SetThreadIdealProcessorEx, SetThreadSelectedCpuSets};
    if let Some(firsts) = RESERVED.get() {
        return place_on_reserved(k, firsts);
    }
    let how = placement();
    if how == Placement::Free || GAVE_UP.load(Relaxed) {
        return;
    }
    let Some(m) = machine() else { return give_up("the machine is not known") };
    let Some(ids) = m.selection(how) else { return give_up("no CPU sets known for the performance cores") };
    // SAFETY: our own thread and a list of the system's own set ids.
    if unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) } == 0 {
        return give_up("the CPU-set selection was refused");
    }
    let mut ideal_at = None;
    if how == Placement::Spread {
        let mut affinity = GROUP_AFFINITY::default();
        // SAFETY: our own thread and a valid out pointer.
        let group = (unsafe { GetThreadGroupAffinity(GetCurrentThread(), &mut affinity) } != 0).then_some(affinity.Group);
        let Some(l) = m.ideal(k, group) else { return give_up("no performance core to prefer") };
        let ideal = PROCESSOR_NUMBER { Group: l.group, Number: l.number, Reserved: 0 };
        // SAFETY: our own thread and a valid processor number; the previous one is not asked for.
        if unsafe { SetThreadIdealProcessorEx(GetCurrentThread(), &ideal, std::ptr::null_mut()) } == 0 {
            // SAFETY: our own thread; no ids clears the selection.
            unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), std::ptr::null(), 0) };
            return give_up("the ideal processor was refused");
        }
        ideal_at = Some((l.group, l.number));
    }
    tracing::debug!(k, ?how, sets = ids.len(), ?ideal_at, "list thread placed (DARNER_LIST_CORES)");
}

/// The process's default sets less the `taken` ones ([`place_title_worker`]).
fn without(base: &[u32], taken: &[u32]) -> Vec<u32> {
    base.iter().copied().filter(|id| !taken.contains(id)).collect()
}

/// `DARNER_TITLE_CORES=workers`: the worker cores, the process's default sets they are taken
/// out of (read at the first worker, after `DARNER_PROCESS_CORES` set its own), and the id of
/// the thread that holds each.
struct Workers {
    cores: Vec<Logical>,
    base: Option<Vec<u32>>,
    held: Vec<Option<u32>>,
}

static WORKERS: std::sync::Mutex<Option<Workers>> = std::sync::Mutex::new(None);

/// What became of a game thread asking for the worker mask ([`place_title_worker`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TitleWorker {
    /// On worker core `k`, logical processor `number` of `group` with set id `set`, alone:
    /// the process's default sets now hold `process` logical processors.
    Placed { k: usize, group: u16, number: u8, set: u32, process: usize },
    /// The thread holds worker core `k` already.
    Again(usize),
    /// Every worker core is held: left as before.
    Full,
    /// Not placed (worker cores not read, or the system refused): left as before.
    Refused(String),
}

/// Reads the worker cores once and says so in one line (the usable cores, the candidates and
/// the cap, or why nothing will be placed); `mask` is the console processors a worker asks
/// for, as text. Whether any worker will be placed.
pub(crate) fn title_workers_start(mask: &str) -> bool {
    static STARTED: OnceLock<bool> = OnceLock::new();
    *STARTED.get_or_init(|| {
        let asked = std::env::var("DARNER_TITLE_WORKER_CORES").ok().and_then(|v| v.trim().parse::<usize>().ok());
        let Some(m) = machine() else {
            tracing::info!("title workers: the machine's processors are not known; no worker is placed (DARNER_TITLE_CORES=workers)");
            return false;
        };
        let allowed = affinity();
        let u = m.usable(allowed);
        let Some(cores) = m.worker_cores(allowed, asked) else {
            let why = m.why_no_workers(allowed).unwrap_or("DARNER_TITLE_WORKER_CORES=0");
            tracing::info!(
                "title workers: {} performance and {} efficiency cores usable; no worker is placed: {why} (DARNER_TITLE_CORES=workers)",
                u.p,
                u.e
            );
            return false;
        };
        let at: Vec<String> = cores.iter().map(|l| l.number.to_string()).collect();
        tracing::info!(
            "title workers: {} performance and {} efficiency cores usable; {} worker cores at logical processors {} (the last efficiency cores; cap {}, DARNER_TITLE_WORKER_CORES={asked:?}), one each to the threads that ask for console processors {mask} in order of arrival, each core taken out of the process's default CPU sets (DARNER_TITLE_CORES=workers)",
            u.p,
            u.e,
            cores.len(),
            at.join(", "),
            asked.map_or_else(|| "E - max(2, E/4)".to_owned(), |n| n.to_string())
        );
        let held = vec![None; cores.len()];
        *WORKERS.lock().unwrap_or_else(|e| e.into_inner()) = Some(Workers { cores, base: None, held });
        true
    })
}

/// Places the game's thread `thread` (id `tid`), which asked for the worker mask, alone on
/// the next free worker core: its CPU-set selection is that core's logical processor, and the
/// process's default sets are re-issued without every held worker core, so that no other
/// thread of the process runs there. On a failure the thread is left as before and the core
/// stays free. Under a lock.
pub(crate) fn place_title_worker(thread: windows_sys::Win32::Foundation::HANDLE, tid: u32) -> TitleWorker {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessDefaultCpuSets, SetThreadSelectedCpuSets};
    let mut guard = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(w) = guard.as_mut() else { return TitleWorker::Refused("no worker cores".to_owned()) };
    if let Some(k) = w.held.iter().position(|&h| h == Some(tid)) {
        return TitleWorker::Again(k);
    }
    let Some(k) = w.held.iter().position(Option::is_none) else { return TitleWorker::Full };
    let base = w.base.get_or_insert_with(|| {
        super::PROCESS_SETS.get().cloned().unwrap_or_else(|| machine().map_or_else(Vec::new, |m| m.allowed_sets(affinity())))
    });
    let core = w.cores[k];
    let taken: Vec<u32> =
        w.held.iter().zip(&w.cores).filter(|(h, _)| h.is_some()).map(|(_, l)| l.set).chain([core.set]).collect();
    let process = without(base, &taken);
    if process.is_empty() {
        return TitleWorker::Refused("no logical processor would be left to the process".to_owned());
    }
    let ids = [core.set];
    // SAFETY: the game's thread handle, as it passed it, and a system set id.
    if unsafe { SetThreadSelectedCpuSets(thread, ids.as_ptr(), 1) } == 0 {
        return TitleWorker::Refused(format!("the thread's selection was refused: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: our own process and a list of the system's own set ids.
    if unsafe { SetProcessDefaultCpuSets(GetCurrentProcess(), process.as_ptr(), process.len() as u32) } == 0 {
        let error = std::io::Error::last_os_error();
        // SAFETY: as above; no ids clears the selection.
        unsafe { SetThreadSelectedCpuSets(thread, std::ptr::null(), 0) };
        return TitleWorker::Refused(format!("the process's default sets were refused: {error}"));
    }
    w.held[k] = Some(tid);
    TitleWorker::Placed { k, group: core.group, number: core.number, set: core.set, process: process.len() }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cores` cores of `smt` logical processors each from logical processor `from` of `group`,
    /// of class `class`.
    fn run(class: u8, group: u16, from: u8, cores: u8, smt: u8) -> Vec<(u8, Vec<(u16, u8)>)> {
        (0..cores).map(|c| (class, (0..smt).map(|t| (group, from + c * smt + t)).collect())).collect()
    }

    /// CPU-set ids as the system numbers them: 256 on, across groups.
    fn ids(cores: &[(u8, Vec<(u16, u8)>)]) -> Vec<(u16, u8, u32)> {
        let mut lps: Vec<(u16, u8)> = cores.iter().flat_map(|c| c.1.iter().copied()).collect();
        lps.sort_unstable();
        lps.iter().enumerate().map(|(i, &(g, n))| (g, n, 256 + i as u32)).collect()
    }

    fn machine_of(cores: Vec<(u8, Vec<(u16, u8)>)>) -> Machine {
        let sets = ids(&cores);
        Machine::new(cores, &sets)
    }

    #[test]
    fn cores_two_without_smt() {
        let m = machine_of(run(0, 0, 0, 2, 1));
        assert_eq!(m.counts(), [2, 2, 0, 0]);
        assert_eq!((m.kind(0, 0), m.kind(0, 1), m.kind(0, 2), m.kind(1, 0)), (P_FIRST, P_FIRST, UNKNOWN, UNKNOWN));
        assert_eq!(m.selection(Placement::P), Some(vec![256, 257]));
        assert_eq!(m.selection(Placement::P1), Some(vec![256, 257]));
        assert_eq!(m.selection(Placement::Free), None);
        assert_eq!(m.usable(None).units(), 2);
        assert_eq!(m.ideal(3, Some(0)).map(|l| l.number), Some(1));
    }

    #[test]
    fn cores_four_with_smt() {
        let m = machine_of(run(0, 0, 0, 4, 2));
        assert_eq!(m.counts(), [4, 8, 0, 0]);
        assert_eq!((m.kind(0, 0), m.kind(0, 1), m.kind(0, 6), m.kind(0, 7)), (P_FIRST, P_SECOND, P_FIRST, P_SECOND));
        assert_eq!(m.selection(Placement::P).map(|s| s.len()), Some(8));
        assert_eq!(m.selection(Placement::P1), Some(vec![256, 258, 260, 262]));
        assert_eq!(m.selection(Placement::Spread), m.selection(Placement::P));
        assert_eq!(m.usable(None).units(), 4);
        let spread: Vec<u8> = (0..6).filter_map(|k| m.ideal(k, Some(0))).map(|l| l.number).collect();
        assert_eq!(spread, [0, 2, 4, 6, 0, 2]);
    }

    #[test]
    fn cores_eight_performance_with_smt_and_sixteen_efficiency() {
        let mut cores = run(1, 0, 0, 8, 2);
        cores.extend(run(0, 0, 16, 16, 1));
        let m = machine_of(cores);
        assert_eq!(m.counts(), [8, 16, 16, 16]);
        assert_eq!((m.kind(0, 0), m.kind(0, 15), m.kind(0, 16), m.kind(0, 31)), (P_FIRST, P_SECOND, E, E));
        let p = m.selection(Placement::P).unwrap();
        assert_eq!(p, (256..272).collect::<Vec<_>>());
        assert_eq!(m.selection(Placement::P1).unwrap(), (256..272).step_by(2).collect::<Vec<_>>());
        assert_eq!(m.efficiency().count(), 16);
        assert_eq!(m.usable(None).units(), 12);
        assert_eq!(m.ideal(9, Some(0)).map(|l| l.number), Some(2));
        // A set id not known: no selection (the policy then gives up).
        let mut cores = run(1, 0, 0, 2, 2);
        cores.extend(run(0, 0, 4, 2, 1));
        let m = Machine::new(cores, &[(0, 0, 256), (0, 1, 257), (0, 2, 258)]);
        assert_eq!(m.selection(Placement::P), None);
        assert_eq!(m.selection(Placement::P1), Some(vec![256, 258]));
    }

    #[test]
    fn cores_in_two_processor_groups() {
        let mut cores = run(0, 0, 0, 32, 2);
        cores.extend(run(0, 1, 0, 16, 2));
        let m = machine_of(cores);
        assert_eq!(m.counts(), [48, 96, 0, 0]);
        assert_eq!((m.kind(0, 63), m.kind(1, 0), m.kind(1, 31), m.kind(1, 32), m.kind(2, 0)), (P_SECOND, P_FIRST, P_SECOND, UNKNOWN, UNKNOWN));
        assert_eq!(m.selection(Placement::P).map(|s| s.len()), Some(96));
        let p1 = m.selection(Placement::P1).unwrap();
        assert_eq!((p1.len(), p1[32]), (48, 256 + 64));
        assert_eq!(m.usable(None), Usable { p: 48, e: 0, logical: 96 });
        // Spread stays in the thread's own group; with none known, across all.
        assert_eq!(m.ideal(17, Some(1)), Some(Logical { group: 1, number: 2, set: 256 + 66 }));
        assert_eq!(m.ideal(33, Some(0)).map(|l| (l.group, l.number)), Some((0, 2)));
        assert_eq!(m.ideal(40, None).map(|l| (l.group, l.number)), Some((1, 16)));
    }

    #[test]
    fn cores_switch_values() {
        assert_eq!(parse(None), Some(Placement::Free));
        assert_eq!(parse(Some("free")), Some(Placement::Free));
        assert_eq!(parse(Some(" p ")), Some(Placement::P));
        assert_eq!(parse(Some("p1")), Some(Placement::P1));
        assert_eq!(parse(Some("spread")), Some(Placement::Spread));
        assert_eq!(parse(Some("fast")), None);
    }

    #[test]
    fn cores_of_this_machine_are_read() {
        let m = machine().expect("this machine's processors");
        let [p, p_lps, e, e_lps] = m.counts();
        assert!(p >= 1 && p_lps >= p && e_lps >= e);
        assert!(m.selection(Placement::P).is_some());
        assert_ne!(here().0, UNKNOWN);
    }

    #[test]
    fn cores_of_the_process_without_second_logical_processors() {
        let two = machine_of(run(0, 0, 0, 2, 1));
        assert_eq!(two.process_selection(ProcessCores::NoSmt), Some(vec![256, 257]));
        assert_eq!(two.process_selection(ProcessCores::P1Only), Some(vec![256, 257]));
        assert_eq!(two.process_selection(ProcessCores::Free), None);
        assert!(two.siblings_allowed(None)[0][..2].iter().all(|&b| !b));

        let four = machine_of(run(0, 0, 0, 4, 2));
        let nosmt = four.process_selection(ProcessCores::NoSmt).unwrap();
        assert_eq!(nosmt, [256, 258, 260, 262]);
        assert_eq!(four.process_selection(ProcessCores::P1Only).unwrap(), nosmt);
        assert!(four.siblings_allowed(None)[0][..8].iter().all(|&b| b));
        assert!(four.siblings_allowed(Some(&nosmt))[0][..8].iter().enumerate().all(|(i, &b)| b == (i % 2 == 1)));

        let mut cores = run(1, 0, 0, 8, 2);
        cores.extend(run(0, 0, 16, 16, 1));
        let hybrid = machine_of(cores);
        let nosmt = hybrid.process_selection(ProcessCores::NoSmt).unwrap();
        assert_eq!(nosmt, (256..272).step_by(2).chain(272..288).collect::<Vec<_>>());
        assert_eq!(hybrid.process_selection(ProcessCores::P1Only).unwrap(), (256..272).step_by(2).collect::<Vec<_>>());
        let beside = hybrid.siblings_allowed(Some(&nosmt));
        // A first logical processor's sibling is out; a second's (the first) is in; E cores have none.
        assert_eq!((beside[0][0], beside[0][1], beside[0][16]), (false, true, false));

        let mut cores = run(0, 0, 0, 32, 2);
        cores.extend(run(0, 1, 0, 16, 2));
        let groups = machine_of(cores);
        let p1 = groups.process_selection(ProcessCores::NoSmt).unwrap();
        assert_eq!((p1.len(), p1[31], p1[32]), (48, 256 + 62, 256 + 64));
        let beside = groups.siblings_allowed(Some(&p1));
        assert_eq!((beside[1][0], beside[1][1], beside[1][31]), (false, true, true));
        assert_eq!(parse_process(Some("nosmt")), Some(ProcessCores::NoSmt));
        assert_eq!(parse_process(Some("p1only")), Some(ProcessCores::P1Only));
        assert_eq!(parse_process(None), Some(ProcessCores::Free));
        assert_eq!(parse_process(Some("p1")), None);
    }

    #[test]
    fn cores_reserved_for_the_list_threads() {
        assert_eq!(parse_process(Some("reserve")), Some(ProcessCores::Reserve));
        let mut cores = run(1, 0, 0, 8, 2);
        cores.extend(run(0, 0, 16, 16, 1));
        let hybrid = machine_of(cores);
        assert_eq!(hybrid.process_selection(ProcessCores::Reserve), None);
        // 8 list threads: 2 performance cores kept for the rest, the last six reserved.
        assert_eq!(hybrid.reserved_count(8, None), 6);
        let r = hybrid.reserve(6, None).unwrap();
        assert_eq!(r.firsts.iter().map(|l| l.number).collect::<Vec<_>>(), [4, 6, 8, 10, 12, 14]);
        assert_eq!(r.firsts.iter().map(|l| l.set).collect::<Vec<_>>(), (260..272).step_by(2).collect::<Vec<_>>());
        assert_eq!(r.process, (256..260).chain(272..288).collect::<Vec<_>>());
        // Threads 6 and 7 have no reserved core: they stay in the process's sets.
        assert!(r.firsts.get(6).is_none() && r.firsts.get(7).is_none());
        // A list thread on a reserved core has no sibling the process may run on; the kept cores' do.
        let beside = hybrid.siblings_allowed(Some(&r.process));
        assert_eq!((beside[0][4], beside[0][5], beside[0][0], beside[0][3], beside[0][16]), (false, false, true, true, false));
        // Fewer threads, and the override up to all but one core.
        assert_eq!(hybrid.reserved_count(4, None), 4);
        assert_eq!(hybrid.reserved_count(8, Some(7)), 7);
        assert_eq!(hybrid.reserved_count(8, Some(20)), 7);
        assert_eq!(hybrid.reserved_count(8, Some(0)), 0);
        let all_but_one = hybrid.reserve(7, None).unwrap();
        assert_eq!((all_but_one.firsts[0].number, all_but_one.process.len()), (2, 2 + 16));
        // The submitting thread's own core (here the last, by its second logical processor) is skipped.
        let r = hybrid.reserve(6, Some(256 + 15)).unwrap();
        assert_eq!(r.firsts.iter().map(|l| l.number).collect::<Vec<_>>(), [2, 4, 6, 8, 10, 12]);
        assert!(r.process.contains(&(256 + 14)) && r.process.contains(&(256 + 15)) && !r.process.contains(&258));
        assert_eq!(hybrid.reserve(0, None), None);

        // No efficiency cores, or a small machine: none without the override.
        let four = machine_of(run(0, 0, 0, 4, 2));
        assert_eq!(four.reserved_count(8, None), 0);
        assert_eq!(four.reserved_count(8, Some(2)), 2);
        let two = machine_of(run(0, 0, 0, 2, 1));
        assert_eq!(two.reserved_count(8, None), 0);
        assert_eq!(two.reserved_count(8, Some(5)), 1);
        let mut cores = run(1, 0, 0, 2, 2);
        cores.extend(run(0, 0, 4, 8, 1));
        assert_eq!(machine_of(cores).reserved_count(8, None), 0);
        // 6 performance and 8 efficiency cores: 2 kept, 4 reserved.
        let mut cores = run(1, 0, 0, 6, 2);
        cores.extend(run(0, 0, 12, 8, 1));
        let six = machine_of(cores);
        assert_eq!(six.reserved_count(8, None), 4);
        let r = six.reserve(4, None).unwrap();
        assert_eq!((r.firsts[0].number, r.process.len()), (4, 4 + 8));
        // A set id not known: nothing reserved.
        let mut cores = run(1, 0, 0, 4, 2);
        cores.extend(run(0, 0, 8, 4, 1));
        assert_eq!(Machine::new(cores, &[(0, 0, 256)]).reserve(2, None), None);
    }

    #[test]
    fn cores_for_the_title_workers() {
        let numbers = |cores: Option<Vec<Logical>>| cores.map(|c| c.iter().map(|l| l.number).collect::<Vec<_>>());
        // 8P (16 logical) + 16E: 12 cores, the last efficiency ones.
        let m = hybrid(8, 2, 16);
        assert_eq!(numbers(m.worker_cores(None, None)), Some((20..32).collect()));
        assert_eq!(m.worker_cores(None, None).unwrap()[0].set, 256 + 20);
        // 6P+8E and 4P+8E: 6 each.
        assert_eq!(numbers(hybrid(6, 2, 8).worker_cores(None, None)), Some((14..20).collect()));
        assert_eq!(numbers(hybrid(4, 2, 8).worker_cores(None, None)), Some((10..16).collect()));
        // One class of core: none.
        let eight = machine_of(run(0, 0, 0, 8, 2));
        assert_eq!(eight.worker_cores(None, None), None);
        assert_eq!(eight.why_no_workers(None), Some("the machine has one class of core"));
        assert_eq!(machine_of(run(0, 0, 0, 6, 2)).worker_cores(None, None), None);
        // An affinity mask without the efficiency cores: none; with 3 of them: none; with 4: 2.
        assert_eq!(m.worker_cores(Some((0, 0xffff)), None), None);
        assert_eq!(m.worker_cores(Some((0, 0x7_ffff)), None), None);
        assert_eq!(numbers(m.worker_cores(Some((0, 0xf_ffff)), None)), Some(vec![18, 19]));
        // Fewer than 4 efficiency cores; a set id not known; two groups.
        assert_eq!(hybrid(4, 2, 3).worker_cores(None, None), None);
        let mut cores = run(1, 0, 0, 2, 2);
        cores.extend(run(0, 0, 4, 8, 1));
        assert_eq!(Machine::new(cores, &[(0, 0, 256)]).worker_cores(None, None), None);
        let mut cores = run(1, 0, 0, 8, 2);
        cores.extend(run(0, 1, 0, 16, 1));
        assert_eq!(machine_of(cores).why_no_workers(None), Some("the machine has several processor groups"));
        // The cap's override: fewer, up to all, none.
        assert_eq!(numbers(m.worker_cores(None, Some(4))), Some((28..32).collect()));
        assert_eq!(numbers(m.worker_cores(None, Some(40))), Some((16..32).collect()));
        assert_eq!(m.worker_cores(None, Some(0)), None);
        // The process's default sets less the worker cores held.
        let all = m.allowed_sets(None);
        assert_eq!(all, (256..288).collect::<Vec<_>>());
        assert_eq!(m.allowed_sets(Some((0, 0xff))), (256..264).collect::<Vec<_>>());
        let held = [256 + 20, 256 + 21];
        let left = without(&all, &held);
        assert_eq!((left.len(), left.contains(&276), left.contains(&278)), (30, false, true));
        // Under DARNER_PROCESS_CORES=reserve the base is what it left.
        let reserved = m.reserve(6, None).unwrap().process;
        assert_eq!(without(&reserved, &held).len(), reserved.len() - 2);
    }

    /// `p` performance cores (`smt` logical processors each), then `e` efficiency cores of one.
    fn hybrid(p: u8, smt: u8, e: u8) -> Machine {
        let mut cores = run(1, 0, 0, p, smt);
        cores.extend(run(0, 0, p * smt, e, 1));
        machine_of(cores)
    }

    /// Work units, then the list, wide and landing threads' defaults, and the recording threads
    /// a rule would give; checked that wide and landing never exceed their old rules.
    fn counts_of(u: Usable) -> (usize, usize, usize, usize, Option<usize>) {
        use crate::{land, list::thin, shadow};
        let (wide, land) = (u.capped(shadow::WIDE_DEFAULT, shadow::wide_old), u.capped(land::DEFAULT_THREADS, land::old_threads));
        assert!(wide <= shadow::wide_old(u.logical) && land <= land::old_threads(u.logical));
        (u.units(), u.threads(thin::DEFAULT_THREADS), wide, land, u.recording())
    }

    #[test]
    fn cores_usable_and_the_pools_sized_by_them() {
        // One class: every core a performance core, its logical processors not counted.
        let one = |cores, smt| machine_of(run(0, 0, 0, cores, smt)).usable(None);
        assert_eq!(one(2, 1), Usable { p: 2, e: 0, logical: 2 });
        assert_eq!(counts_of(one(2, 1)), (2, 2, 2, 1, None));
        assert_eq!(counts_of(one(2, 2)), (2, 2, 2, 1, None));
        assert_eq!(counts_of(one(4, 2)), (4, 4, 3, 2, None));
        assert_eq!(counts_of(one(6, 2)), (6, 6, 4, 3, Some(6)));
        assert_eq!(counts_of(one(8, 2)), (8, 8, 6, 4, Some(8)));
        // Hybrid: four efficiency cores count as one performance core.
        assert_eq!(hybrid(8, 2, 16).usable(None), Usable { p: 8, e: 16, logical: 32 });
        assert_eq!(counts_of(hybrid(8, 2, 16).usable(None)), (12, 8, 8, 4, Some(8)));
        assert_eq!(counts_of(hybrid(2, 2, 8).usable(None)), (4, 4, 4, 3, None));
        assert_eq!(counts_of(hybrid(4, 2, 8).usable(None)), (6, 6, 6, 4, Some(6)));
        assert_eq!(counts_of(hybrid(6, 2, 8).usable(None)), (8, 8, 7, 4, Some(8)));
        assert_eq!(counts_of(hybrid(8, 2, 8).usable(None)), (10, 8, 8, 4, Some(8)));
        assert_eq!(counts_of(hybrid(2, 2, 3).usable(None)), (2, 2, 2, 1, None));
        // An affinity mask of the first 4 performance cores (logical processors 0 to 7), no efficiency core.
        let m = hybrid(8, 2, 16);
        assert_eq!(m.usable(Some((0, 0xff))), Usable { p: 4, e: 0, logical: 8 });
        assert_eq!(counts_of(m.usable(Some((0, 0xff)))), (4, 4, 3, 2, None));
        // One logical processor of a core is enough for the core; another group's mask allows none here.
        assert_eq!(m.usable(Some((0, 0b1 | 1 << 3 | 1 << 16 | 1 << 31))), Usable { p: 2, e: 2, logical: 4 });
        assert_eq!(m.usable(Some((1, usize::MAX))), Usable { p: 0, e: 0, logical: 0 });
        assert_eq!(counts_of(Usable { p: 0, e: 0, logical: 0 }), (0, 2, 2, 1, None));
        // Across processor groups: the mask names one.
        let mut cores = run(0, 0, 0, 32, 2);
        cores.extend(run(0, 1, 0, 16, 2));
        let groups = machine_of(cores);
        assert_eq!(groups.usable(Some((1, 0xffff_ffff))), Usable { p: 16, e: 0, logical: 32 });
        assert_eq!(groups.usable(Some((0, 0xf))), Usable { p: 2, e: 0, logical: 4 });
    }
}
