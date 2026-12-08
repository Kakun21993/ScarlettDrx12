//! Opt-in first-touch audit of completed streaming destinations. A page
//! counts as untouched only while its guest views were continuously armed.
//! Opening it for a host kernel copy can hide a concurrent guest access;
//! those pages count as unobserved even when no guest fault was seen.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH,
    EXCEPTION_POINTERS,
};
use windows_sys::Win32::System::Memory::{
    GetWriteWatch, MEM_COMMIT, MEM_PRIVATE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_NOACCESS,
    PAGE_READWRITE, VirtualProtect, VirtualQuery,
};

pub const PAGE: usize = 64 << 10;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Other,
    Buffer,
    Texture,
}

#[derive(Clone, Copy)]
pub struct Stream<'a> {
    pub file: &'a str,
    pub codec: &'static str,
    pub destination: &'static str,
    pub kind: Kind,
}

type Physical = (usize, u64);

#[derive(Clone)]
struct Page {
    started: Instant,
    bytes: std::ops::Range<usize>,
    source: usize,
    physical: Option<Physical>,
    aliased: bool,
    lazy: bool,
    kind: Kind,
    guard: u32,
    installed: bool,
    watch: bool,
    gap: bool,
    read: bool,
    write: bool,
    darner: bool,
    dirty: bool,
}

#[derive(Default)]
struct Totals {
    bytes: u64,
    clean: u64,
    read: u64,
    write: u64,
    darner_only_observed: u64,
    unobserved: u64,
    no_view: u64,
    multiple_views: u64,
    unarmed: u64,
    dirty: u64,
    unmapped: u64,
    lifetimes_ms: Vec<u64>,
}

#[derive(Default)]
struct Audit {
    pages: BTreeMap<usize, Page>,
    kernel: Vec<(usize, usize)>,
    physical: HashMap<Physical, Vec<usize>>,
    images: BTreeMap<usize, (usize, String)>,
    sources: Vec<(String, &'static str, &'static str)>,
    source_ids: HashMap<(String, &'static str, &'static str), usize>,
    read_sites: HashMap<(usize, usize), u64>,
    closed: BTreeMap<(usize, u8), Totals>,
}

static AUDIT: OnceLock<Mutex<Audit>> = OnceLock::new();

pub fn on() -> bool {
    cfg!(feature = "diagnostics") && crate::asked_for!("DARNER_TOUCH_AUDIT")
}

fn audit() -> std::sync::MutexGuard<'static, Audit> {
    AUDIT
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub fn image(base: usize, len: usize, name: &str) {
    if on() {
        audit()
            .images
            .insert(base, (base.saturating_add(len), name.into()));
    }
}

pub fn forget_image(base: usize) {
    if on() {
        audit().images.remove(&base);
    }
}

fn query(at: usize) -> Option<MEMORY_BASIC_INFORMATION> {
    let mut m = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: the OS writes only its fixed-size result.
    (unsafe { VirtualQuery(at as *const _, &mut m, size_of_val(&m)) } != 0).then_some(m)
}

fn protect(at: usize, len: usize, protection: u32) -> bool {
    let mut old = 0;
    // SAFETY: changes OS protection only. Callers hold the audit lock and
    // check that the granule is committed with the expected protection.
    unsafe { VirtualProtect(at as *const _, len, protection, &mut old) != 0 }
}

fn region_end(m: &MEMORY_BASIC_INFORMATION) -> usize {
    (m.BaseAddress as usize).saturating_add(m.RegionSize)
}

fn protected(at: usize, protection: u32) -> bool {
    query(at).is_some_and(|m| {
        m.State == MEM_COMMIT && m.Protect == protection && region_end(&m) >= at + PAGE
    })
}

fn release(at: usize, page: &mut Page) -> bool {
    if page.guard == 0 {
        return true;
    }
    if protected(at, page.guard) {
        if protect(at, PAGE, PAGE_READWRITE) {
            page.guard = 0;
            return true;
        }
        return false;
    }

    // Another protection change can split the 64 KiB granule into OS
    // pages. Release only portions still carrying our prior protection.
    page.gap = true;
    let end = at + PAGE;
    let mut next = at;
    while next < end {
        let Some(m) = query(next) else { return false };
        let stop = region_end(&m).min(end);
        if stop <= next {
            return false;
        }
        if m.State == MEM_COMMIT
            && m.Protect == page.guard
            && !protect(next, stop - next, PAGE_READWRITE)
        {
            return false;
        }
        next = stop;
    }
    page.guard = 0;
    true
}

fn start() -> bool {
    static STARTED: OnceLock<bool> = OnceLock::new();
    *STARTED.get_or_init(|| {
        let _ = crate::readwatch::ours();
        // SAFETY: the handler only handles known, enrolled pages.
        if unsafe { AddVectoredExceptionHandler(1, Some(fault)) }.is_null() {
            tracing::warn!("touch audit: could not install handler");
            return false;
        }
        let _ = std::thread::Builder::new()
            .name("darner-touch-audit".into())
            .spawn(|| {
                let mut tick = 0;
                loop {
                    std::thread::sleep(Duration::from_secs(5));
                    tick += 1;
                    poll();
                    if tick % 6 == 0 {
                        report("periodic");
                    }
                }
            });
        true
    })
}

impl Audit {
    fn source(&mut self, stream: Stream<'_>) -> usize {
        let key = (stream.file.to_owned(), stream.codec, stream.destination);
        if let Some(&id) = self.source_ids.get(&key) {
            return id;
        }
        let id = self.sources.len();
        self.sources.push(key.clone());
        self.source_ids.insert(key, id);
        id
    }

    fn close(&mut self, at: usize, unmapped: bool) {
        let Some(page) = self.pages.get_mut(&at) else {
            return;
        };
        let page = if let Some(key) = page.physical {
            let views = &self.physical[&key];
            let mut released = true;
            for base in views {
                let page = self.pages.get_mut(base).expect("registered stream view");
                if !release(*base, page) {
                    page.gap = true;
                    released = false;
                }
            }
            if !released {
                return;
            }
            let page = self.physical_page(views);
            for base in self
                .physical
                .remove(&key)
                .expect("registered physical stream page")
            {
                self.pages.remove(&base);
            }
            page
        } else {
            if !release(at, page) {
                page.gap = true;
                return;
            }
            self.pages
                .remove(&at)
                .expect("registered address stream page")
        };
        self.closed
            .entry((page.source, page.kind as u8))
            .or_default()
            .note(&page, unmapped);
    }

    fn physical_page(&self, views: &[usize]) -> Page {
        let mut page = self.pages[&views[0]].clone();
        page.aliased = views.len() > 1;
        for at in &views[1..] {
            let alias = &self.pages[at];
            if alias.kind as u8 > page.kind as u8 {
                page.kind = alias.kind;
            }
            page.installed &= alias.installed;
            page.gap |= alias.gap;
            page.read |= alias.read;
            page.write |= alias.write;
            page.darner |= alias.darner;
            page.dirty |= alias.dirty;
        }
        page
    }

    fn record_page(
        &mut self,
        base: usize,
        bytes: std::ops::Range<usize>,
        stream: Stream<'_>,
        physical: Option<Physical>,
        eligible: bool,
        watch: bool,
        lazy: bool,
    ) {
        let source = self.source(stream);
        let armed = eligible
            && !lazy
            && !self
                .kernel
                .iter()
                .any(|&(first, end)| first < base + PAGE && end > base)
            && protected(base, PAGE_READWRITE)
            && protect(base, PAGE, PAGE_NOACCESS);
        let installed = armed
            || lazy
                && query(base)
                    .is_some_and(|m| m.State == MEM_RESERVE && region_end(&m) >= base + PAGE);
        self.pages.insert(
            base,
            Page {
                started: Instant::now(),
                bytes,
                source,
                physical,
                aliased: false,
                lazy,
                kind: stream.kind,
                guard: if armed { PAGE_NOACCESS } else { 0 },
                installed,
                watch,
                gap: !installed,
                read: false,
                write: false,
                darner: false,
                dirty: false,
            },
        );
    }
}

impl Totals {
    fn note(&mut self, p: &Page, unmapped: bool) {
        let bytes = p.bytes.len() as u64;
        self.bytes += bytes;
        if p.aliased {
            self.multiple_views += bytes;
        }
        if p.read {
            self.read += bytes;
        }
        if p.write {
            self.write += bytes;
        }
        if p.darner && !p.read && !p.write {
            self.darner_only_observed += bytes;
        }
        if p.dirty {
            self.dirty += bytes;
        }
        if (p.gap || p.dirty) && !p.read && !p.write {
            self.unobserved += bytes;
            if !p.installed {
                self.unarmed += bytes;
            }
        } else if !p.read && !p.write && !p.dirty {
            self.clean += bytes;
        }
        if unmapped {
            self.unmapped += bytes;
            self.lifetimes_ms
                .push(p.started.elapsed().as_millis() as u64);
        }
    }
}

pub fn unobserved(bytes: usize, stream: Stream<'_>) {
    if !on() || bytes == 0 {
        return;
    }
    start();
    let mut a = audit();
    let id = a.source(stream);
    let totals = a.closed.entry((id, stream.kind as u8)).or_default();
    totals.bytes += bytes as u64;
    totals.unobserved += bytes as u64;
    totals.no_view += bytes as u64;
}

/// Direct addresses can be shared with unrelated data. Only fully
/// streamed granules can be guarded.
pub fn landed(at: usize, len: usize, stream: Stream<'_>) {
    if !on() || len == 0 {
        return;
    }
    let Some(end) = at.checked_add(len) else {
        return;
    };
    let first = at / PAGE * PAGE;
    close_range(at, len, false);
    let installed = start();
    for base in (first..end).step_by(PAGE) {
        let bytes = at.max(base)..end.min(base + PAGE);
        // Use the ordinary journaled write-watch reset so the renderer can
        // still see the landing write.
        let eligible = bytes.len() == PAGE;
        let watch = eligible
            && query(base).is_some_and(|m| m.Type == MEM_PRIVATE && m.State == MEM_COMMIT)
            && crate::watch::audit_reset(base);
        let mut a = audit();
        if a.pages.contains_key(&base) {
            let source = a.source(stream);
            let totals = a.closed.entry((source, stream.kind as u8)).or_default();
            totals.bytes += bytes.len() as u64;
            totals.unobserved += bytes.len() as u64;
            totals.unarmed += bytes.len() as u64;
            continue;
        }
        a.record_page(
            base,
            bytes,
            stream,
            None,
            installed && eligible,
            watch,
            false,
        );
    }
}

/// Count a physical destination once. Its CPU aliases each need a guard;
/// an unarmed alias prevents classifying the destination as untouched.
pub fn landed_physical(
    key: Physical,
    aliases: &[(usize, bool)],
    range: std::ops::Range<usize>,
    stream: Stream<'_>,
) {
    let mut views = aliases.to_vec();
    views.sort_unstable();
    views.dedup();
    if views.is_empty() {
        unobserved(range.len(), stream);
        return;
    }
    let eligible = start();
    let mut a = audit();
    for &(base, _) in &views {
        if let Some(page) = a.pages.get_mut(&base) {
            page.gap = true;
        }
        a.close(base, false);
    }
    if a.physical.contains_key(&key) || views.iter().any(|(base, _)| a.pages.contains_key(base)) {
        let source = a.source(stream);
        let totals = a.closed.entry((source, stream.kind as u8)).or_default();
        totals.bytes += range.len() as u64;
        totals.unobserved += range.len() as u64;
        totals.unarmed += range.len() as u64;
        return;
    }
    for &(base, lazy) in &views {
        a.record_page(
            base,
            (base + range.start)..(base + range.end),
            stream,
            Some(key),
            eligible,
            false,
            lazy,
        );
    }
    a.physical
        .insert(key, views.into_iter().map(|(base, _)| base).collect());
}

fn range(at: usize, len: usize) -> std::ops::Range<usize> {
    (at / PAGE * PAGE)..at.saturating_add(len)
}

pub(crate) fn use_range(at: usize, len: usize, kind: Kind) {
    if !on() || len == 0 || AUDIT.get().is_none() {
        return;
    }
    for (_, page) in audit().pages.range_mut(range(at, len)) {
        if page.bytes.start < at.saturating_add(len)
            && page.bytes.end > at
            && (page.kind == Kind::Other || kind == Kind::Texture)
        {
            page.kind = kind;
        }
    }
}

/// Reading the section through Darner's own view does not expose a lazy
/// guest view or interrupt its observation.
pub(crate) fn darner_read(at: usize, len: usize) {
    if !on() || len == 0 || AUDIT.get().is_none() {
        return;
    }
    for page in audit().pages.range_mut(range(at, len)).map(|(_, p)| p) {
        page.darner |= page.bytes.start < at.saturating_add(len) && page.bytes.end > at;
    }
}

pub(crate) fn materialized(at: usize, len: usize) {
    if !on() || len == 0 || AUDIT.get().is_none() {
        return;
    }
    for page in audit().pages.range_mut(range(at, len)).map(|(_, p)| p) {
        if page.lazy {
            page.gap = true;
        }
    }
}

/// The existing mapping handler processed this fault successfully. The
/// guest could not access the reserved placeholder before that handler.
pub(crate) fn soft_fault(address: usize, rip: usize, write: bool) {
    if !on() || AUDIT.get().is_none() {
        return;
    }
    let mut a = audit();
    let at = address / PAGE * PAGE;
    if a.pages.get(&at).is_some_and(|p| p.lazy) {
        a.note_fault(at, address, rip, write);
    }
}

/// The kernel won't call our fault handler for a host copy. Once lifted,
/// continuous observation is lost. Count Darner reads separately.
pub(crate) fn open_range(at: usize, len: usize, darner_read: bool) {
    if !on() || len == 0 || AUDIT.get().is_none() {
        return;
    }
    audit().open_range(at, len, darner_read);
}

impl Audit {
    fn open_range(&mut self, at: usize, len: usize, darner_read: bool) {
        for (&base, page) in self.pages.range_mut(range(at, len)) {
            let _ = release(base, page);
            page.gap = true;
            page.darner |=
                darner_read && page.bytes.start < at.saturating_add(len) && page.bytes.end > at;
        }
    }
}

/// Holds the audited region open for a synchronous kernel copy, even
/// when another DirectStorage request completes on the same granule.
pub(crate) struct KernelAccess(Option<(usize, usize)>);

pub(crate) fn kernel_access(at: usize, len: usize, darner_read: bool) -> KernelAccess {
    if !on() || len == 0 {
        return KernelAccess(None);
    }
    let span = (at, at.saturating_add(len));
    let mut a = audit();
    a.kernel.push(span);
    a.open_range(at, len, darner_read);
    KernelAccess(Some(span))
}

impl Drop for KernelAccess {
    fn drop(&mut self) {
        if let Some(span) = self.0 {
            let mut a = audit();
            if let Some(index) = a.kernel.iter().position(|&held| held == span) {
                a.kernel.swap_remove(index);
            }
        }
    }
}

pub(crate) fn remap(at: usize, len: usize) {
    close_range(at, len, true);
}

fn close_range(at: usize, len: usize, unmapped: bool) {
    if !on() || len == 0 || AUDIT.get().is_none() {
        return;
    }
    let mut a = audit();
    let pages: Vec<_> = a.pages.range(range(at, len)).map(|(&at, _)| at).collect();
    for at in pages {
        a.close(at, unmapped);
    }
}

pub fn physical_overwrite(key: Physical) {
    if !on() || AUDIT.get().is_none() {
        return;
    }
    let mut a = audit();
    if let Some(&at) = a.physical.get(&key).and_then(|views| views.first()) {
        if let Some(page) = a.pages.get_mut(&at) {
            page.gap = true;
        }
        a.close(at, false);
    }
}

pub(crate) fn view(at: usize, len: usize, section: usize, offset: u64) {
    if !on() || len == 0 || AUDIT.get().is_none() {
        return;
    }
    let mut a = audit();
    for off in (0..len).step_by(PAGE) {
        if let Some(views) = a.physical.get(&(section, offset + off as u64))
            && !views.contains(&(at + off))
        {
            let old = views[0];
            if let Some(page) = a.pages.get_mut(&old) {
                page.gap = true;
            }
            a.close(old, true);
        }
    }
}

unsafe extern "system" fn fault(info: *mut EXCEPTION_POINTERS) -> i32 {
    // SAFETY: system exception dispatch supplies the live record.
    let record = unsafe { &*(*info).ExceptionRecord };
    if record.ExceptionCode != EXCEPTION_ACCESS_VIOLATION
        || record.NumberParameters < 2
        || record.ExceptionInformation[0] > 1
    {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let address = record.ExceptionInformation[1];
    let at = address / PAGE * PAGE;
    let write = record.ExceptionInformation[0] == 1;
    let rip = record.ExceptionAddress as usize;
    let mut a = audit();
    let Some(page) = a.pages.get_mut(&at) else {
        return EXCEPTION_CONTINUE_SEARCH;
    };
    if !page.installed || page.lazy {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    if page.guard != 0 && !release(at, page) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    if !query(address).is_some_and(|m| m.State == MEM_COMMIT && m.Protect == PAGE_READWRITE) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    a.note_fault(at, address, rip, write);
    EXCEPTION_CONTINUE_EXECUTION
}

impl Audit {
    fn note_fault(&mut self, at: usize, address: usize, rip: usize, write: bool) {
        let guest = self
            .images
            .range(..=rip)
            .next_back()
            .and_then(|(&base, (end, _))| (rip < *end).then_some(base));
        let Some(page) = self.pages.get_mut(&at) else {
            return;
        };
        if !page.bytes.contains(&address) {
            page.gap = true;
        } else if let Some(base) = guest {
            page.write |= write;
            page.read |= !write;
            if !write {
                *self.read_sites.entry((base, rip - base)).or_default() += 1;
            }
        } else {
            page.gap = true;
            let (from, to) = crate::readwatch::ours();
            page.darner |= !write && (from..to).contains(&rip);
        }
    }
}

fn poll() {
    let candidates: Vec<_> = audit()
        .pages
        .iter()
        .filter_map(|(&at, p)| {
            (p.guard != 0 || p.watch && !p.dirty).then_some((
                at,
                p.started,
                p.guard,
                p.watch && !p.dirty,
            ))
        })
        .collect();
    for (at, started, guard, watch) in candidates {
        let lost = guard != 0 && !protected(at, guard);
        let dirty = if watch {
            let mut found = [std::ptr::null_mut(); PAGE / 4096];
            let mut count = found.len();
            let mut granularity = 0;
            // SAFETY: the address is queried by the OS, which writes at
            // most count entries. No reset here.
            (unsafe {
                GetWriteWatch(
                    0,
                    at as *const _,
                    PAGE,
                    found.as_mut_ptr(),
                    &mut count,
                    &mut granularity,
                )
            } == 0)
                && count != 0
        } else {
            false
        };
        if (lost || dirty)
            && let Some(p) = audit().pages.get_mut(&at)
            && p.started == started
        {
            p.dirty |= dirty;
            if lost && p.guard == guard {
                let _ = release(at, p);
            }
        }
    }
}

pub fn report(reason: &'static str) {
    if !on() || AUDIT.get().is_none() {
        return;
    }
    poll();
    let a = audit();
    let mut by_kind: [Totals; 3] = Default::default();
    let mut by_source: BTreeMap<_, Totals> = BTreeMap::new();
    let add = |to: &mut Totals, t: &Totals| {
        to.bytes += t.bytes;
        to.clean += t.clean;
        to.read += t.read;
        to.write += t.write;
        to.darner_only_observed += t.darner_only_observed;
        to.unobserved += t.unobserved;
        to.no_view += t.no_view;
        to.multiple_views += t.multiple_views;
        to.unarmed += t.unarmed;
        to.dirty += t.dirty;
        to.unmapped += t.unmapped;
        to.lifetimes_ms.extend(&t.lifetimes_ms);
    };
    for (&(source, kind), totals) in &a.closed {
        add(&mut by_kind[kind as usize], totals);
        add(by_source.entry((source, kind)).or_default(), totals);
    }
    let physical = a.physical.values().map(|views| a.physical_page(views));
    for p in a
        .pages
        .values()
        .filter(|p| p.physical.is_none())
        .cloned()
        .chain(physical)
    {
        by_kind[p.kind as usize].note(&p, false);
        by_source
            .entry((p.source, p.kind as u8))
            .or_default()
            .note(&p, false);
    }
    let mb = |x: u64| x as f64 / (1 << 20) as f64;
    let names = ["other", "buffer", "texture"];
    for (kind, t) in by_kind.iter_mut().enumerate() {
        t.lifetimes_ms.sort_unstable();
        let median_ms = t.lifetimes_ms.get(t.lifetimes_ms.len() / 2).copied();
        tracing::info!(
            reason,
            kind = names[kind],
            streamed_mb = mb(t.bytes),
            proven_untouched_mb = mb(t.clean),
            game_read_mb = mb(t.read),
            game_write_mb = mb(t.write),
            darner_only_observed_mb = mb(t.darner_only_observed),
            post_landing_dirty_mb = mb(t.dirty),
            unobserved_mb = mb(t.unobserved),
            no_view_mb = mb(t.no_view),
            multiple_views_mb = mb(t.multiple_views),
            unarmed_mb = mb(t.unarmed),
            unmapped_mb = mb(t.unmapped),
            ?median_ms,
            "touch audit"
        );
    }
    let mut top: Vec<_> = a.read_sites.iter().collect();
    top.sort_unstable_by_key(|(site, n)| (std::cmp::Reverse(**n), **site));
    for (&(base, rva), &count) in top.into_iter().take(10) {
        let image = a
            .images
            .get(&base)
            .map_or("unloaded-title-image", |(_, name)| name);
        tracing::info!(reason, site=%format_args!("{image}+{rva:#x}"), count, "touch audit game read RIP");
    }
    if reason == "exit" {
        for ((source, kind), t) in by_source {
            let (file, codec, destination) = &a.sources[source];
            tracing::info!(
                file,
                codec,
                destination,
                kind = names[kind as usize],
                streamed_mb = mb(t.bytes),
                proven_untouched_mb = mb(t.clean),
                unobserved_mb = mb(t.unobserved),
                no_view_mb = mb(t.no_view),
                multiple_views_mb = mb(t.multiple_views),
                unarmed_mb = mb(t.unarmed),
                unmapped_mb = mb(t.unmapped),
                game_read_mb = mb(t.read),
                game_write_mb = mb(t.write),
                "touch audit source"
            );
        }
    }
}
