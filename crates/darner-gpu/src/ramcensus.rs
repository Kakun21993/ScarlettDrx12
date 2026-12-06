//! What holds the process's RAM, by owner (`DARNER_RAM_CENSUS=1`; off by
//! default, read once; a measurement, it changes nothing).
//!
//! Every 30 seconds (from the first sweep that sees the switch) a thread of
//! its own at the lowest priority walks the address space with
//! `VirtualQuery`, gives each committed byte to the first owner that claims
//! it ([`Table`]: claims in priority order, overlaps counted once), and asks
//! `QueryWorkingSetEx` about one 4 KiB page in every
//! `DARNER_RAM_CENSUS_STRIDE` (16 unset: one a 64 KiB page; 1 asks about
//! every page), each sample standing for the pages up to the next. Owners,
//! as far as Darner can tell them by address:
//!
//! - the game's memory by pool (`crate::poolcensus`'s list, which the pool
//!   hooks fill with this switch too): pools of 256 MiB or more each, the
//!   rest by kind; within the pager's CPU window, with the chunk registry on
//!   (`crate::streamed`), live virtual chunks, live physical chunks and the
//!   rest first;
//! - the physical pages behind the views (`xmem`'s list) once each, however
//!   many views show them (a line of their own: the walk counts views by
//!   address);
//! - Darner's CPU-side copies of title buffers (`crate::shadow::ram_ranges`):
//!   registered buffers, windows, piece buffers, before-images;
//! - D3D12 resources mapped for the CPU ([`maps`], fed by `crate::memhook`'s
//!   `Map` and `Unmap` patches with this switch), by heap kind and the
//!   call's return addresses (darner.exe offsets, resolved afterwards
//!   against darner.pdb, or another module's name and offset);
//! - mimalloc's arenas ([`heap`]: the layer's heap), and within them the
//!   live blocks by allocation site, sampled ([`heapprof`]);
//! - mapped files and images, the ten largest by file name;
//! - private regions of 16 MiB or more that the allocation hook ([`allocs`],
//!   placed by the launcher with this switch) saw reserved: by the module
//!   that asked (the first return address outside the system's memory
//!   functions), darner.exe's by its first two return addresses;
//! - the rest of the private memory by region size, write-combined apart,
//!   with its ten largest regions.
//!
//! Beside them, without addresses: the D3D12 heaps on the CPU side
//! (`crate::memhook`, with `DARNER_MEM_OWNERS=1`), mimalloc's own reserved
//! and committed bytes ([`heap::figures`]), and the process's own
//! `PrivateUsage` and working set, to show what stays unexplained.
//!
//! Each `VirtualQuery` and working-set ask takes the address space's lock a
//! moment; the walk yields after every 256 of the one and every batch of
//! the other, so the submitting thread's own calls are not held behind a
//! whole walk (`crate::procmem` held it 0.3-1.1 s in one go). Lines begin
//! `ram census`.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

mod allocs;
mod heap;
mod heapprof;
pub(crate) mod maps;

pub use allocs::{AllocHook, alloc_hook_placed, alloc_hooks};
pub(crate) use heap::collect_start;
pub use heapprof::{Heap, heap_profile_start};

const PAGE: usize = 4 << 10;
const VIEW_PAGE: usize = 64 << 10;
const MIB: usize = 1 << 20;
/// Pools at least this big are owners of their own.
const BIG_POOL: usize = 256 << 20;
/// Entries per working-set ask.
const BATCH: usize = 4096;
/// Seconds between walks.
const EVERY_S: u64 = 30;
/// Owners named in a group's line before the rest is summed.
const NAMED: usize = 12;

/// Whether the census is on (`DARNER_RAM_CENSUS=1`), read once.
#[inline]
pub fn on() -> bool {
    crate::asked_for!("DARNER_RAM_CENSUS")
}

/// Pages of 4 KiB per working-set sample (`DARNER_RAM_CENSUS_STRIDE`, 16
/// unset, at least 1).
fn stride() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("DARNER_RAM_CENSUS_STRIDE").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(16).max(1))
}

/// Address ranges given to owners: the first claim that covers a byte owns
/// it, so overlapping claims count each byte once.
pub(crate) struct Table {
    /// Apart, sorted: start, end, owner.
    spans: Vec<(usize, usize, u32)>,
}

impl Table {
    /// From `claims` (start, end, owner) in priority order, the first
    /// highest.
    pub(crate) fn build(claims: &[(usize, usize, u32)]) -> Table {
        let mut ev: Vec<(usize, bool, usize)> = Vec::with_capacity(claims.len() * 2);
        for (i, &(a, b, _)) in claims.iter().enumerate() {
            if a < b {
                ev.push((a, true, i));
                ev.push((b, false, i));
            }
        }
        ev.sort_unstable_by_key(|e| e.0);
        let mut active: BTreeSet<usize> = BTreeSet::new();
        let mut spans: Vec<(usize, usize, u32)> = Vec::new();
        let mut k = 0;
        while k < ev.len() {
            let at = ev[k].0;
            while k < ev.len() && ev[k].0 == at {
                if ev[k].1 {
                    active.insert(ev[k].2);
                } else {
                    active.remove(&ev[k].2);
                }
                k += 1;
            }
            if let (Some(&first), Some(next)) = (active.first(), ev.get(k)) {
                let owner = claims[first].2;
                match spans.last_mut() {
                    Some(last) if last.1 == at && last.2 == owner => last.1 = next.0,
                    _ => spans.push((at, next.0, owner)),
                }
            }
        }
        Table { spans }
    }

    /// The owner of the byte at `at`.
    pub(crate) fn owner_at(&self, at: usize) -> Option<u32> {
        let i = self.spans.partition_point(|s| s.1 <= at);
        self.spans.get(i).filter(|s| s.0 <= at).map(|s| s.2)
    }

    /// Calls `f` for the parts of `[from, to)` in order, each with its owner
    /// or none.
    pub(crate) fn split(&self, from: usize, to: usize, mut f: impl FnMut(usize, usize, Option<u32>)) {
        let mut at = from;
        let mut i = self.spans.partition_point(|s| s.1 <= from);
        while at < to {
            match self.spans.get(i) {
                Some(&(a, b, o)) if a < to => {
                    if at < a {
                        f(at, a, None);
                        at = a;
                    }
                    let end = b.min(to);
                    f(at, end, Some(o));
                    at = end;
                    i += 1;
                }
                _ => {
                    f(at, to, None);
                    at = to;
                }
            }
        }
    }
}

/// What a committed region is.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Kind {
    Private = 0,
    Mapped = 1,
    Image = 2,
}

const KINDS: [&str; 3] = ["private", "mapped", "image"];

#[derive(Clone, Copy)]
struct Region {
    base: usize,
    size: usize,
    kind: Kind,
    protect: u32,
    alloc_base: usize,
}

/// One owner's sums.
struct Bucket {
    group: &'static str,
    name: String,
    committed: [u64; 3],
    resident: [u64; 3],
    /// The first region it was seen in: its kind and protection.
    seen: Option<(Kind, u32)>,
}

impl Bucket {
    fn new(group: &'static str, name: String) -> Bucket {
        Bucket { group, name, committed: [0; 3], resident: [0; 3], seen: None }
    }

    fn total(&self) -> (u64, u64) {
        (self.committed.iter().sum(), self.resident.iter().sum())
    }
}

/// Where an unclaimed byte goes.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Rest {
    /// Private, by its region's size class (0: under 1 MiB, 1: to 16 MiB,
    /// 2: to 256 MiB, 3: more), write-combined or not.
    Private(u8, bool),
    /// A mapped file's or an image's allocation.
    Mapped(usize),
    Image(usize),
    /// Private, in an allocation of [`MADE_LEAST`] or more the allocation
    /// hook saw reserved: by the name of who reserved it.
    Made(u32),
}

/// Allocations at least this big are named by who reserved them.
const MADE_LEAST: usize = 16 * MIB;
const MADE_GROUP: &str = "unnamed private by who reserved it (allocations of 16 MiB or more)";

/// Modules that only pass a reservation on: a record's maker is the first
/// return address outside them.
const PASSERS: [&str; 7] = ["ntdll.dll", "kernelbase.dll", "kernel32.dll", "ucrtbase.dll", "msvcrt.dll", "vcruntime140.dll", "vcruntime140_1.dll"];

/// Module names by address, asked of the loader on the census's thread.
#[derive(Default)]
pub(crate) struct Modules {
    /// (start, end, file name), as found.
    known: Vec<(usize, usize, String)>,
    exe: usize,
}

impl Modules {
    pub(crate) fn new() -> Modules {
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        // SAFETY: the exe's own module.
        Modules { known: Vec::new(), exe: unsafe { GetModuleHandleW(std::ptr::null()) } as usize }
    }

    /// The module holding `at`: its start and file name (lower case).
    fn of(&mut self, at: usize) -> Option<(usize, String)> {
        use windows_sys::Win32::System::LibraryLoader::{GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW, GetModuleHandleExW};
        use windows_sys::Win32::System::ProcessStatus::{K32GetModuleInformation, MODULEINFO};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        if let Some(k) = self.known.iter().find(|k| at >= k.0 && at < k.1) {
            return Some((k.0, k.2.clone()));
        }
        let mut module = std::ptr::null_mut();
        let mut path = [0u16; 260];
        let mut info = MODULEINFO { lpBaseOfDll: std::ptr::null_mut(), SizeOfImage: 0, EntryPoint: std::ptr::null_mut() };
        // SAFETY: an address, no name; plain queries of our own process.
        let name = unsafe {
            if GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, at as *const u16, &mut module) == 0 {
                return None;
            }
            K32GetModuleInformation(GetCurrentProcess(), module, &mut info, size_of::<MODULEINFO>() as u32);
            let n = GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) as usize;
            let full = String::from_utf16_lossy(&path[..n.min(path.len())]);
            full.rsplit('\\').next().unwrap_or(&full).to_ascii_lowercase()
        };
        let start = module as usize;
        self.known.push((start, start + (info.SizeOfImage as usize).max(1), name.clone()));
        Some((start, name))
    }

    /// `module+0xoffset`, darner.exe's as `darner.exe+0x...`, or the raw
    /// address in no module.
    pub(crate) fn place(&mut self, at: usize) -> String {
        match self.of(at) {
            Some((start, name)) => format!("{name}+{:#x}", at - start),
            None => format!("{at:#x}"),
        }
    }

    /// Who a record's return addresses say reserved it: the first module
    /// outside [`PASSERS`]; for darner.exe its first two addresses there.
    pub(crate) fn maker(&mut self, frames: &[usize]) -> String {
        let frames: Vec<usize> = frames.iter().copied().filter(|&f| f != 0).collect();
        let Some(k) = frames.iter().position(|&f| !self.of(f).is_some_and(|(_, n)| PASSERS.contains(&n.as_str()))) else { return "system modules only".into() };
        let first = frames[k];
        let exe = self.exe;
        match self.of(first) {
            Some((start, _)) if start == exe => match frames.get(k + 1).copied().filter(|&f| self.of(f).is_some_and(|(s, _)| s == exe)) {
                Some(second) => format!("darner.exe+{:#x} < +{:#x}", first - start, second - start),
                None => format!("darner.exe+{:#x}", first - start),
            },
            Some((_, name)) => name,
            None => format!("{first:#x} (no module)"),
        }
    }

    /// A D3D12 mapping's call site: its first return address, and the
    /// second when both are darner.exe's.
    fn site(&mut self, frames: &[usize]) -> String {
        let first = frames.first().copied().unwrap_or(0);
        if first == 0 {
            return "no return address".into();
        }
        let place = self.place(first);
        match (self.of(first), frames.get(1).copied().filter(|&f| f != 0)) {
            (Some((start, _)), Some(second)) if start == self.exe && self.of(second).is_some_and(|(s, _)| s == self.exe) => format!("{place} < +{:#x}", second - start),
            _ => place,
        }
    }
}

fn class(size: usize) -> u8 {
    match size {
        s if s < MIB => 0,
        s if s < 16 * MIB => 1,
        s if s < 256 * MIB => 2,
        _ => 3,
    }
}

const CLASSES: [&str; 4] = ["regions under 1 MiB", "regions of 1 to 16 MiB", "regions of 16 to 256 MiB", "regions of 256 MiB or more"];

fn mb(bytes: u64) -> f64 {
    bytes as f64 / MIB as f64
}

/// The committed regions, by a walk that yields every 256 asks.
fn regions() -> (Vec<Region>, u64) {
    use crate::memcalls::sys::{MEM_COMMIT, MEM_IMAGE, MEM_MAPPED, MEM_PRIVATE, MEMORY_BASIC_INFORMATION, VirtualQuery};
    let mut out = Vec::new();
    let mut at = 0usize;
    let mut asks = 0u64;
    loop {
        // SAFETY: plain data the call fills in; it reads the address space's
        // bookkeeping, not the memory at `at`.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let read = unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
        asks += 1;
        if asks % 256 == 0 {
            std::thread::yield_now();
        }
        if read == 0 || info.RegionSize == 0 {
            break;
        }
        if info.State == MEM_COMMIT {
            let kind = match info.Type {
                MEM_PRIVATE => Some(Kind::Private),
                MEM_MAPPED => Some(Kind::Mapped),
                MEM_IMAGE => Some(Kind::Image),
                _ => None,
            };
            if let Some(kind) = kind {
                out.push(Region { base: info.BaseAddress as usize, size: info.RegionSize, kind, protect: info.Protect, alloc_base: info.AllocationBase as usize });
            }
        }
        match (info.BaseAddress as usize).checked_add(info.RegionSize) {
            Some(next) if next > at => at = next,
            _ => break,
        }
    }
    (out, asks)
}

/// Whether each of `addresses` is in the working set, asked in batches with
/// a yield between them.
fn resident(addresses: &[usize]) -> Vec<bool> {
    use crate::memcalls::ps::{K32QueryWorkingSetEx, PSAPI_WORKING_SET_EX_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut out = Vec::with_capacity(addresses.len());
    let mut info: Vec<PSAPI_WORKING_SET_EX_INFORMATION> = Vec::with_capacity(BATCH);
    for chunk in addresses.chunks(BATCH) {
        info.clear();
        info.extend(chunk.iter().map(|&a| PSAPI_WORKING_SET_EX_INFORMATION { VirtualAddress: a as *mut _, ..Default::default() }));
        // SAFETY: a sized buffer of the structures the query fills, our own
        // process; it reads nothing of the pages.
        let asked = unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), info.as_mut_ptr().cast(), (info.len() * size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32) } != 0;
        // SAFETY: the union's plain-integer view; bit 0 is "valid" (resident).
        out.extend(info.iter().map(|e| asked && unsafe { e.VirtualAttributes.Flags } & 1 != 0));
        std::thread::yield_now();
    }
    out
}

/// The file name (last part) of what is mapped at `at`.
fn file_name(at: usize) -> String {
    use crate::memcalls::ps::K32GetMappedFileNameW;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut buf = [0u16; 520];
    // SAFETY: our own process and a sized buffer.
    let n = unsafe { K32GetMappedFileNameW(GetCurrentProcess(), at as *const _, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 {
        return format!("{at:#x} (no name)");
    }
    let path = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
    path.rsplit('\\').next().unwrap_or(&path).to_string()
}

/// The name of a pool by what it is.
fn pool_kind(base: usize, size: usize, how: crate::poolcensus::How, windows: Option<crate::streamed::Windows>) -> &'static str {
    use crate::poolcensus::How;
    let holds = |x: usize| x >= base && x - base < size;
    if crate::rebar_pool::contains(base as u64, 1) {
        return "write-combined pool in card memory (ReBAR)";
    }
    if let Some(w) = windows {
        if holds(w.cpu) {
            return "pager CPU window";
        }
        if holds(w.gpu) {
            return "pager GPU window";
        }
    }
    if crate::alias_pool::in_pool(base, 1) {
        return "alias pool";
    }
    if let Some((a, b)) = crate::heap_twin::range()
        && (a as usize) < base + size
        && base < b as usize
    {
        return "graphics heap (twin's range)";
    }
    match how {
        How::Committed => "reserved+committed pool",
        How::Reserved => "reserved pool",
        How::Placeholder => "placeholder for physical pages",
        How::Graphics32 => "32-bit graphics reservation",
        How::GraphicsHeap => "graphics heap (private)",
        How::HostBlock => "host block (XMemAlloc)",
    }
}

const COPY_FORMS: [&str; 4] = ["copies of registered buffers", "copies of windows outside buffers", "copies of piece buffers", "copies' before-images"];

/// The process's private usage and working set, in bytes.
fn process_counters() -> (u64, u64) {
    use crate::memcalls::ps::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS_EX { cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
    // SAFETY: our own process and a sized structure (the EX form begins with the plain one).
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), (&mut c as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(), c.cb) };
    (c.PrivateUsage as u64, c.WorkingSetSize as u64)
}

fn walk(n: u64) {
    let began = std::time::Instant::now();
    let stride = stride();
    let step = stride * PAGE;
    // Owners claimed by address, in priority order.
    let mut buckets: Vec<Bucket> = Vec::new();
    let mut claims: Vec<(usize, usize, u32)> = Vec::new();
    let owner = |buckets: &mut Vec<Bucket>, group: &'static str, name: String| -> u32 {
        if let Some(i) = buckets.iter().position(|b| b.group == group && b.name == name) {
            return i as u32;
        }
        buckets.push(Bucket::new(group, name));
        (buckets.len() - 1) as u32
    };
    let window_parts = crate::streamed::window_parts();
    let windows = window_parts.as_ref().map(|w| w.0);
    let mut chunked = false;
    if let Some((_, parts)) = &window_parts {
        chunked = parts.iter().any(|p| p.2.is_some());
        if chunked {
            for &(a, b, kind) in parts {
                let name = match kind {
                    Some(crate::streamed::ChunkKind::Virtual) => "pager CPU window: live virtual chunks",
                    Some(crate::streamed::ChunkKind::Physical) => "pager CPU window: live physical chunks",
                    None => "pager CPU window: in no live chunk",
                };
                let o = owner(&mut buckets, "game memory", name.into());
                claims.push((a, b, o));
            }
        }
    }
    let pools = crate::poolcensus::pool_list();
    for &(base, size, how) in &pools {
        let kind = pool_kind(base, size, how, windows);
        let name = if size >= BIG_POOL { format!("{kind} {base:#x} ({:.0} MB reserved)", mb(size as u64)) } else { format!("other pools: {kind}") };
        let o = owner(&mut buckets, "game memory", name);
        claims.push((base, base.saturating_add(size), o));
    }
    let copy_owners: [u32; 4] = std::array::from_fn(|i| owner(&mut buckets, "Darner copies", COPY_FORMS[i].into()));
    let skipped = crate::shadow::ram_ranges(|at, len, form| claims.push((at, at.saturating_add(len), copy_owners[form as usize & 3])));
    // D3D12 mappings by heap kind and call site, then mimalloc's arenas.
    let mut modules = Modules::new();
    let mut mappings: Vec<(usize, usize, u8, [usize; maps::FRAMES])> = Vec::new();
    maps::each(|at, len, kind, site| mappings.push((at, len, kind, site)));
    for &(at, len, kind, site) in &mappings {
        let name = format!("{} {}", maps::KINDS[kind as usize % maps::KINDS.len()], modules.site(&site));
        let o = owner(&mut buckets, "D3D12 maps", name);
        claims.push((at, at.saturating_add(len), o));
    }
    let arenas = heap::arenas();
    let arena_owner = owner(&mut buckets, "the layer's heap", "mimalloc arenas".into());
    for &(at, len) in &arenas {
        claims.push((at, at.saturating_add(len), arena_owner));
    }
    let claimed = buckets.len();
    let table = Table::build(&claims);
    drop(claims);
    let (regions, asks) = regions();

    // The allocation hook's records: the newest of each base.
    let (records, lost) = allocs::records();
    let mut newest: HashMap<usize, allocs::Made> = HashMap::new();
    for m in records {
        match newest.get(&m.base) {
            Some(old) if old.seq > m.seq => {}
            _ => {
                newest.insert(m.base, m);
            }
        }
    }
    // Who reserved an allocation base, by name id; names in `made_names`.
    let mut made_names: Vec<String> = Vec::new();
    let mut made_of: HashMap<usize, Option<u32>> = HashMap::new();
    let mut made = |alloc_base: usize, made_names: &mut Vec<String>| -> Option<u32> {
        *made_of.entry(alloc_base).or_insert_with(|| {
            let m = newest.get(&alloc_base).filter(|m| m.size >= MADE_LEAST)?;
            let name = modules.maker(&m.frames);
            Some(match made_names.iter().position(|n| *n == name) {
                Some(i) => i as u32,
                None => {
                    made_names.push(name);
                    (made_names.len() - 1) as u32
                }
            })
        })
    };
    // Unclaimed bytes go to a bucket by `Rest`, made on first use.
    let mut rest: HashMap<Rest, u32> = HashMap::new();
    let mut rest_of = |buckets: &mut Vec<Bucket>, key: Rest, made_names: &[String]| -> u32 {
        *rest.entry(key).or_insert_with(|| {
            let (group, name) = match key {
                Rest::Private(c, wc) => ("other private", format!("{}{}", CLASSES[c as usize], if wc { ", write-combined" } else { "" })),
                Rest::Mapped(at) => ("mapped files", format!("{at:#x}")),
                Rest::Image(at) => ("images", format!("{at:#x}")),
                Rest::Made(i) => (MADE_GROUP, made_names.get(i as usize).cloned().unwrap_or_default()),
            };
            buckets.push(Bucket::new(group, name));
            (buckets.len() - 1) as u32
        })
    };
    // Unclaimed private bytes per region, for the largest.
    let mut loose: Vec<(usize, usize, u32, u64)> = Vec::new();
    let mut samples: Vec<usize> = Vec::new();
    let mut sample_of: Vec<(u32, u32, Kind)> = Vec::new();
    for r in &regions {
        let end = r.base + r.size;
        let key = match r.kind {
            Kind::Private => match made(r.alloc_base, &mut made_names) {
                Some(i) => Rest::Made(i),
                None => Rest::Private(class(r.size), r.protect & crate::memcalls::sys::PAGE_WRITECOMBINE != 0),
            },
            Kind::Mapped => Rest::Mapped(r.alloc_base),
            Kind::Image => Rest::Image(r.alloc_base),
        };
        let mut unclaimed = 0u64;
        table.split(r.base, end, |a, b, o| {
            let i = match o {
                Some(o) => o,
                None => {
                    if r.kind == Kind::Private && !matches!(key, Rest::Made(_)) {
                        unclaimed += (b - a) as u64;
                    }
                    rest_of(&mut buckets, key, &made_names)
                }
            };
            let bucket = &mut buckets[i as usize];
            bucket.committed[r.kind as usize] += (b - a) as u64;
            bucket.seen.get_or_insert((r.kind, r.protect));
        });
        if unclaimed > 0 {
            loose.push((r.base, r.size, r.protect, unclaimed));
        }
        let mut at = r.base;
        while at < end {
            let i = match table.owner_at(at) {
                Some(o) => o,
                None => rest_of(&mut buckets, key, &made_names),
            };
            samples.push(at);
            sample_of.push((i, step.min(end - at) as u32, r.kind));
            at += step;
        }
    }
    let present = resident(&samples);
    for (k, &(i, weight, kind)) in sample_of.iter().enumerate() {
        if present[k] {
            buckets[i as usize].resident[kind as usize] += u64::from(weight);
        }
    }

    // The physical pages behind the views, each once: a page is resident at
    // an offset if any view of it is.
    let views = crate::poolcensus::physical_views().unwrap_or_default();
    let offsets: Vec<usize> = (0..VIEW_PAGE).step_by(step.min(VIEW_PAGE)).collect();
    let mut pages: HashMap<(usize, usize), Vec<usize>> = HashMap::new();
    for &(at, len, section, first) in &views {
        for k in 0..len / VIEW_PAGE {
            pages.entry((section, first + k)).or_default().push(at + k * VIEW_PAGE);
        }
    }
    let mut ask: Vec<usize> = Vec::new();
    for vas in pages.values() {
        for &off in &offsets {
            ask.extend(vas.iter().map(|&va| va + off));
        }
    }
    let views_present = resident(&ask);
    let view_weight = step.min(VIEW_PAGE) as u64;
    // Per physical page: the pool of its lowest address, and its resident bytes.
    let mut by_pool: HashMap<usize, (u64, u64, u64)> = HashMap::new();
    let mut k = 0;
    let (mut physical, mut physical_resident, mut shown_twice) = (0u64, 0u64, 0u64);
    for vas in pages.values() {
        let mut bytes = 0u64;
        for _ in &offsets {
            bytes += u64::from(views_present[k..k + vas.len()].iter().any(|&p| p)) * view_weight;
            k += vas.len();
        }
        let low = vas.iter().copied().min().unwrap_or(0);
        let pool = pools.iter().find(|p| low >= p.0 && low - p.0 < p.1).map_or(0, |p| p.0);
        let e = by_pool.entry(pool).or_default();
        e.0 += VIEW_PAGE as u64;
        e.1 += bytes;
        e.2 += u64::from(vas.len() > 1) * VIEW_PAGE as u64;
        physical += VIEW_PAGE as u64;
        physical_resident += bytes;
        shown_twice += u64::from(vas.len() > 1) * VIEW_PAGE as u64;
    }
    let walked = began.elapsed();

    // Names of the ten largest mapped files and images.
    for group in ["mapped files", "images"] {
        let mut ids: Vec<usize> = (claimed..buckets.len()).filter(|&i| buckets[i].group == group).collect();
        ids.sort_by_key(|&i| std::cmp::Reverse(buckets[i].total().0));
        for &i in ids.iter().take(10) {
            if let Ok(at) = usize::from_str_radix(buckets[i].name.trim_start_matches("0x"), 16) {
                buckets[i].name = file_name(at);
            }
        }
        for &i in ids.iter().skip(10) {
            buckets[i].name = format!("other {group}");
        }
    }

    // Totals.
    let (private_usage, working_set) = process_counters();
    let mut totals = [[0u64; 3]; 2];
    for b in &buckets {
        for k in 0..3 {
            totals[0][k] += b.committed[k];
            totals[1][k] += b.resident[k];
        }
    }
    let label = crate::world_since().map_or_else(|| format!("#{n}"), |w| format!("#{n} ({} s into the world)", w.elapsed().as_secs()));
    tracing::info!(
        "ram census {label}: committed MB (resident): private {:.0} ({:.0}), mapped {:.0} ({:.0}), image {:.0} ({:.0}); process private usage {:.0} MB, working set {:.0} MB; \
         walk {} regions ({} asks), {} working-set samples (one 4 KiB page in {stride}) and {} for the views, {} ms on a lowest-priority thread",
        mb(totals[0][0]),
        mb(totals[1][0]),
        mb(totals[0][1]),
        mb(totals[1][1]),
        mb(totals[0][2]),
        mb(totals[1][2]),
        mb(private_usage),
        mb(working_set),
        regions.len(),
        asks,
        samples.len(),
        ask.len(),
        walked.as_millis(),
    );

    // One line per group, largest first, its owners largest first (equal
    // names merged: the files' "other").
    let mut groups: Vec<(&'static str, Vec<(String, [u64; 3], [u64; 3], Option<(Kind, u32)>)>)> = Vec::new();
    let mut index: HashMap<(&'static str, &str), (usize, usize)> = HashMap::new();
    for b in &buckets {
        let gi = match groups.iter().position(|g| g.0 == b.group) {
            Some(gi) => gi,
            None => {
                groups.push((b.group, Vec::new()));
                groups.len() - 1
            }
        };
        match index.get(&(b.group, b.name.as_str())) {
            Some(&(gi, oi)) => {
                let o = &mut groups[gi].1[oi];
                (0..3).for_each(|k| {
                    o.1[k] += b.committed[k];
                    o.2[k] += b.resident[k];
                });
            }
            None => {
                index.insert((b.group, b.name.as_str()), (gi, groups[gi].1.len()));
                groups[gi].1.push((b.name.clone(), b.committed, b.resident, b.seen));
            }
        }
    }
    let sum = |v: &[u64; 3]| v.iter().sum::<u64>();
    groups.sort_by_key(|g| std::cmp::Reverse(g.1.iter().map(|o| sum(&o.1)).sum::<u64>()));
    let mut named_private = 0u64;
    let mut named_resident = 0u64;
    let (mut by_maker, mut by_maker_resident) = (0u64, 0u64);
    for (group, mut owners) in groups {
        owners.retain(|o| sum(&o.1) > 0);
        owners.sort_by_key(|o| std::cmp::Reverse(sum(&o.1)));
        let committed: [u64; 3] = std::array::from_fn(|k| owners.iter().map(|o| o.1[k]).sum());
        let res: u64 = owners.iter().map(|o| sum(&o.2)).sum();
        if matches!(group, "game memory" | "Darner copies" | "D3D12 maps" | "the layer's heap") {
            named_private += committed[Kind::Private as usize];
            named_resident += res;
        }
        // darner.exe's reservations in all, beside its largest sites.
        let mut ours = String::new();
        if group == MADE_GROUP {
            by_maker += committed[Kind::Private as usize];
            by_maker_resident += res;
            let exe: Vec<_> = owners.iter().filter(|o| o.0.starts_with("darner.exe")).collect();
            ours = format!(
                "; darner.exe in all {:.0}/{:.0} at {} sites (return addresses: darner.exe offsets)",
                mb(exe.iter().map(|o| sum(&o.1)).sum()),
                mb(exe.iter().map(|o| sum(&o.2)).sum()),
                exe.len()
            );
        }
        let mut parts: Vec<String> = owners
            .iter()
            .take(NAMED)
            .map(|o| {
                let shows = match (group, o.3) {
                    ("game memory", Some((kind, protect))) => format!(" [{} {protect:#x}]", KINDS[kind as usize]),
                    _ => String::new(),
                };
                format!("{}{shows} {:.0}/{:.0}", o.0, mb(sum(&o.1)), mb(sum(&o.2)))
            })
            .collect();
        if owners.len() > NAMED {
            let more = &owners[NAMED..];
            parts.push(format!("{} more {:.0}/{:.0}", more.len(), mb(more.iter().map(|o| sum(&o.1)).sum()), mb(more.iter().map(|o| sum(&o.2)).sum())));
        }
        tracing::info!(
            "ram census {label}: {group}: {:.0} MB committed (private {:.0}, mapped {:.0}, image {:.0}), {:.0} MB resident; owners MB committed/resident: {}{ours}",
            mb(sum(&committed)),
            mb(committed[0]),
            mb(committed[1]),
            mb(committed[2]),
            mb(res),
            parts.join(", "),
        );
    }

    let mut per_pool: Vec<(usize, (u64, u64, u64))> = by_pool.into_iter().collect();
    per_pool.sort_by_key(|p| std::cmp::Reverse(p.1.0));
    let parts: Vec<String> = per_pool
        .iter()
        .take(6)
        .map(|&(base, (bytes, res, twice))| format!("{base:#x} {:.0}/{:.0} ({:.0} also shown elsewhere)", mb(bytes), mb(res), mb(twice)))
        .collect();
    tracing::info!(
        "ram census {label}: physical pages behind views, each once: {:.0} MB mapped, {:.0} MB resident, {:.0} MB shown at two or more addresses; sections live {:.0} MB; \
         by the pool of a page's lowest address, MB mapped/resident: {}",
        mb(physical),
        mb(physical_resident),
        mb(shown_twice),
        mb(crate::inplace::live_section_bytes()),
        parts.join(", "),
    );

    loose.sort_by_key(|l| std::cmp::Reverse(l.3));
    let biggest: Vec<String> = loose.iter().take(10).map(|&(base, size, protect, _)| format!("{base:#x} {:.1} MB {protect:#x}", mb(size as u64))).collect();
    let allocator = heap::figures().map_or_else(
        || "mimalloc's statistics not read (another layout than mimalloc-stats.h version 5)".to_string(),
        |f| {
            format!(
                "mimalloc's own count (mi_subproc_stats_get_exclusive): reserved {:.0} MB (peak {:.0}), committed {:.0} MB (peak {:.0}); mi_collect calls since the start {} (DARNER_HEAP_COLLECT_S)",
                mb(f.reserved),
                mb(f.reserved_peak),
                mb(f.committed),
                mb(f.committed_peak),
                heap::collects()
            )
        },
    );
    let d3d = crate::memhook::cpu_side_bytes().map_or_else(
        || "D3D12 heaps on the CPU side not known (DARNER_MEM_OWNERS=1 counts them)".to_string(),
        |[wc, wb, up]| format!("D3D12 live: write-combined (UPLOAD) {:.0} MB, write-back (READBACK) {:.0} MB, GPU_UPLOAD {:.0} MB", mb(wc), mb(wb), mb(up)),
    );
    let hook = if allocs::placed() {
        format!("allocation hook: {} reservations of 1 MiB or more recorded, {lost} overwritten, {} names", newest.len(), made_names.len())
    } else {
        "allocation hook not placed (the launcher places it with DARNER_RAM_CENSUS=1)".to_string()
    };
    tracing::info!(
        "ram census {label}: no address: {allocator}; its {} arenas {:.0} MB reserved (claimed as the layer's heap; blocks outside arenas are not); {} D3D12 mappings {:.0} MB; {hook}; {d3d}; \
         texture staging {:.0} MB (D3D12); 10 largest unclaimed private regions (base, size, protect): {}; copies' before-images skipped (locked) {skipped}; chunk registry {}",
        arenas.len(),
        mb(arenas.iter().map(|a| a.1 as u64).sum()),
        mappings.len(),
        mb(mappings.iter().map(|m| m.1 as u64).sum()),
        mb(crate::texture::live_staging_bytes()),
        biggest.join(", "),
        if chunked { "on" } else { "off or empty (DARNER_STREAMED_FINAL=1 fills it)" },
    );
    if heapprof::started() {
        let (mut sites, made_kib, blocks_full, sites_full) = heapprof::sites();
        let live_kib: i64 = sites.iter().map(|s| s.live_kib).sum();
        let live_blocks: i64 = sites.iter().map(|s| s.live_blocks).sum();
        let count = sites.len();
        sites.sort_by_key(|s| std::cmp::Reverse(s.live_kib));
        let top: Vec<String> = sites
            .iter()
            .take(24)
            .map(|s| {
                let frames: Vec<String> = s.frames.iter().filter(|&&f| f != 0).take(6).map(|&f| modules.place(f)).collect();
                format!("{:.1} ({}) {}", s.live_kib as f64 / 1024.0, s.live_blocks, frames.join(" < "))
            })
            .collect();
        tracing::info!(
            "ram census {label}: the layer's heap by allocation site (sampled: a block per 512 KiB allocated on a thread; MB live (blocks)): {}; \
             in all {:.0} MB live in {live_blocks} sampled blocks at {count} sites; allocated since the start {:.2} GB; blocks table full {blocks_full} times, sites table full {sites_full} times",
            top.join("; "),
            live_kib as f64 / 1024.0,
            made_kib as f64 / (1024.0 * 1024.0),
        );
    }
    tracing::info!(
        "ram census {label}: the OS's figures beside the walk's: PrivateUsage {:.0} MB against private committed by walk {:.0} MB; WorkingSetSize {:.0} MB against resident by sample {:.0} MB; \
         private working set (resident private pages by sample) {:.0} MB",
        mb(private_usage),
        mb(totals[0][Kind::Private as usize]),
        mb(working_set),
        mb(totals[1].iter().sum()),
        mb(totals[1][Kind::Private as usize]),
    );
    tracing::info!(
        "ram census {label}: explained: private usage {:.0} MB, of it named (game memory, copies, D3D12 maps, the layer's heap) {:.0} MB, by who reserved it {:.0} MB, unnamed {:.0} MB; \
         working set {:.0} MB, resident by sample {:.0} MB (views counted per address), of it named {:.0} MB, by who reserved it {:.0} MB",
        mb(private_usage),
        mb(named_private),
        mb(by_maker),
        mb(private_usage.saturating_sub(named_private + by_maker)),
        mb(working_set),
        mb(totals[1].iter().sum()),
        mb(named_resident),
        mb(by_maker_resident),
    );
}

static WALKING: AtomicBool = AtomicBool::new(false);
static LAST_MS: AtomicU64 = AtomicU64::new(0);
static WALKS: AtomicU64 = AtomicU64::new(0);

/// Called once a second with the other sweeps (`host::sweep`): every 30 s a
/// walk on a thread of its own, never two at once.
pub(crate) fn tick() {
    if !on() {
        return;
    }
    let now = crate::host::now_ms().max(1);
    let last = LAST_MS.load(Relaxed);
    if last != 0 && now.saturating_sub(last) < EVERY_S * 1000 {
        return;
    }
    if WALKING.compare_exchange(false, true, Relaxed, Relaxed).is_err() {
        return;
    }
    LAST_MS.store(now, Relaxed);
    let n = WALKS.fetch_add(1, Relaxed) + 1;
    let started = std::thread::Builder::new().name("darner-ram-census".into()).spawn(move || {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST};
        // SAFETY: this thread's own pseudo-handle.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST) };
        walk(n);
        WALKING.store(false, Relaxed);
    });
    if started.is_err() {
        WALKING.store(false, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(t: &Table, from: usize, to: usize) -> Vec<(usize, usize, Option<u32>)> {
        let mut v = Vec::new();
        t.split(from, to, |a, b, o| v.push((a, b, o)));
        v
    }

    /// The first claim owns what it covers; a later one only the rest;
    /// gaps belong to no one; each byte is counted once.
    #[test]
    fn ram_census_attribution_counts_overlaps_once() {
        // Owner 7 over [100, 200), owner 3 over [150, 300) (lower priority),
        // owner 7 again over [120, 130) (inside itself), owner 9 over [400, 500).
        let t = Table::build(&[(100, 200, 7), (150, 300, 3), (120, 130, 7), (400, 500, 9), (450, 450, 1)]);
        assert_eq!(t.spans, vec![(100, 200, 7), (200, 300, 3), (400, 500, 9)]);
        assert_eq!(t.owner_at(99), None);
        assert_eq!(t.owner_at(100), Some(7));
        assert_eq!(t.owner_at(199), Some(7));
        assert_eq!(t.owner_at(200), Some(3));
        assert_eq!(t.owner_at(300), None);
        assert_eq!(t.owner_at(499), Some(9));
        assert_eq!(t.owner_at(500), None);
        assert_eq!(parts(&t, 50, 450), vec![(50, 100, None), (100, 200, Some(7)), (200, 300, Some(3)), (300, 400, None), (400, 450, Some(9))]);
        // Bytes per owner over everything: each counted once.
        let mut by: HashMap<Option<u32>, usize> = HashMap::new();
        t.split(0, 1000, |a, b, o| *by.entry(o).or_default() += b - a);
        assert_eq!(by[&Some(7)], 100);
        assert_eq!(by[&Some(3)], 100);
        assert_eq!(by[&Some(9)], 100);
        assert_eq!(by[&None], 700);
    }

    /// A higher claim inside a lower one cuts it in two; adjacent spans of
    /// one owner join.
    #[test]
    fn ram_census_attribution_nests_and_joins() {
        let t = Table::build(&[(10, 20, 1), (0, 100, 2), (20, 30, 2)]);
        assert_eq!(t.spans, vec![(0, 10, 2), (10, 20, 1), (20, 100, 2)]);
        let t = Table::build(&[(0, 10, 4), (10, 20, 4)]);
        assert_eq!(t.spans, vec![(0, 20, 4)]);
    }
}
